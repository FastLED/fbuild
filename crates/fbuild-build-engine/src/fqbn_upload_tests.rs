//! Tests for [`crate::fqbn_upload`] (FastLED/fbuild#1298, follow-up 4g).
//!
//! Every `platform.txt` / `boards.txt` excerpt below is a real line from
//! `arduino:avr@1.8.6`, reduced only by dropping the recipes this step does not
//! read. The uploader binary is an empty file: nothing here flashes anything,
//! the plan is the answer. The one executed path is the missing-image refusal,
//! which must be provable with no toolchain installed.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use super::{UploadRequest, plan_upload};
use crate::fqbn::{Fqbn, ResolvedFqbn, resolve};

/// A temporary Arduino data dir holding one AVR package and its uploader.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new(boards_txt: &str, platform_txt: &str) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let fixture = Self { dir };
        fixture.package(boards_txt, platform_txt);
        fixture.tool("avrdude", "6.3.0-arduino17", "bin/avrdude");
        fixture.tool("avrdude", "6.3.0-arduino17", "etc/avrdude.conf");
        fixture.core_file("wiring.c", "int fbuild_fixture_wiring;\n");
        fixture.variant_file("standard/pins_arduino.h", "#pragma once\n");
        fixture
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn package_root(&self) -> NormalizedPath {
        NormalizedPath::new(self.path())
            .join("packages")
            .join("arduino")
            .join("hardware")
            .join("avr")
            .join("1.8.6")
    }

    fn package(&self, boards_txt: &str, platform_txt: &str) {
        let root = self.package_root();
        fs::create_dir_all(root.as_path()).expect("package dir");
        fs::write(root.join("boards.txt").as_path(), boards_txt).expect("boards.txt");
        fs::write(root.join("platform.txt").as_path(), platform_txt).expect("platform.txt");
    }

    fn core_file(&self, relative: &str, contents: &str) {
        let path = self
            .package_root()
            .join("cores")
            .join("arduino")
            .join(relative);
        if let Some(parent) = path.as_path().parent() {
            fs::create_dir_all(parent).expect("core subdir");
        }
        fs::write(path.as_path(), contents).expect("core file");
    }

    fn variant_file(&self, relative: &str, contents: &str) {
        let path = self.package_root().join("variants").join(relative);
        if let Some(parent) = path.as_path().parent() {
            fs::create_dir_all(parent).expect("variant dir");
        }
        fs::write(path.as_path(), contents).expect("variant file");
    }

    fn tool(&self, name: &str, version: &str, binary: &str) {
        let root = NormalizedPath::new(self.path())
            .join("packages")
            .join("arduino")
            .join("tools")
            .join(name)
            .join(version);
        let path = root.join(binary);
        if let Some(parent) = path.as_path().parent() {
            fs::create_dir_all(parent).expect("tool dir");
        }
        fs::write(path.as_path(), "").expect("tool file");
    }

    /// A build directory holding the image `--objcopy` wrote.
    fn build_dir(&self) -> NormalizedPath {
        let dir = NormalizedPath::new(self.path()).join("build");
        fs::create_dir_all(dir.as_path()).expect("build dir");
        fs::write(dir.join("Blink.hex").as_path(), ":00000001FF\n").expect("hex");
        fs::write(dir.join("Blink.elf").as_path(), "ELF\n").expect("elf");
        dir
    }

    fn resolved(&self) -> ResolvedFqbn {
        resolve(
            self.path(),
            &Fqbn::parse("arduino:avr:uno").expect("parse"),
            None,
        )
        .expect("resolve")
    }
}

const BOARDS: &str = "\
uno.name=Arduino Uno
uno.build.mcu=atmega328p
uno.build.f_cpu=16000000L
uno.build.board=AVR_UNO
uno.build.core=arduino
uno.build.variant=standard
uno.upload.tool=avrdude
uno.upload.tool.default=avrdude
uno.upload.tool.network=arduino_ota
uno.upload.protocol=arduino
uno.upload.speed=115200
";

/// The `tools.avrdude.*` block of `arduino:avr@1.8.6`, verbatim.
const AVR_PLATFORM: &str = "\
name=Arduino AVR Boards
version=1.8.6
tools.avrdude.path={runtime.tools.avrdude.path}
tools.avrdude.cmd.path={path}/bin/avrdude
tools.avrdude.config.path={path}/etc/avrdude.conf
tools.avrdude.upload.params.verbose=-v
tools.avrdude.upload.params.quiet=-q -q
tools.avrdude.upload.verify=
tools.avrdude.upload.params.noverify=-V
tools.avrdude.upload.pattern=\"{cmd.path}\" \"-C{config.path}\" {upload.verbose} \
{upload.verify} -p{build.mcu} -c{upload.protocol} \"-P{serial.port}\" \
-b{upload.speed} -D \"-Uflash:w:{build.path}/{build.project_name}.hex:i\"
tools.arduino_ota.cmd={runtime.tools.avrdude.path}/bin/ota
tools.arduino_ota.upload.pattern=\"{cmd}\" --address {serial.port} \
-sketch \"{build.path}/{build.project_name}.hex\"
";

fn request<'a>(
    image: &'a Path,
    port: &'a str,
    props: &'a HashMap<String, String>,
) -> UploadRequest<'a> {
    UploadRequest {
        image,
        port,
        protocol: None,
        verbose: false,
        caller_props: props,
    }
}

fn no_props() -> HashMap<String, String> {
    HashMap::new()
}

#[test]
fn the_real_avr_upload_command_is_planned_verbatim() {
    let fixture = Fixture::new(BOARDS, AVR_PLATFORM);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let props = no_props();
    let plan = plan_upload(
        fixture.path(),
        &fixture.resolved(),
        &request(image.as_path(), "/dev/ttyACM0", &props),
    )
    .expect("plan");
    assert_eq!(plan.tool, "avrdude");
    assert_eq!(plan.key, "tools.avrdude.upload.pattern");
    assert_eq!(plan.port, "/dev/ttyACM0");
    let argv: Vec<&str> = plan.recipe.argv.iter().map(String::as_str).collect();
    // `{cmd.path}` and `{config.path}` are *scoped* references: they name
    // `tools.avrdude.`'s own `cmd.path` / `config.path`, which in turn name
    // `{path}` = `{runtime.tools.avrdude.path}`.
    assert!(argv[0].ends_with("/bin/avrdude"), "argv[0] = {}", argv[0]);
    assert!(
        argv[1].starts_with("-C") && argv[1].ends_with("/etc/avrdude.conf"),
        "argv[1] = {}",
        argv[1]
    );
    assert_eq!(&argv[2..4], ["-q", "-q"], "quiet is the default level");
    assert!(argv.contains(&"-patmega328p"), "mcu: {argv:?}");
    assert!(argv.contains(&"-carduino"), "protocol: {argv:?}");
    assert!(argv.contains(&"-P/dev/ttyACM0"), "port: {argv:?}");
    assert!(argv.contains(&"-b115200"), "speed: {argv:?}");
    assert!(
        argv.iter()
            .any(|arg| arg == &format!("-Uflash:w:{}/Blink.hex:i", build.display_slash())),
        "flash target: {argv:?}"
    );
    assert!(
        !argv.contains(&"-V"),
        "an empty upload.verify adds nothing: {argv:?}"
    );
}

#[test]
fn verbose_selects_the_declared_verbose_level() {
    let fixture = Fixture::new(BOARDS, AVR_PLATFORM);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let props = no_props();
    let mut request = request(image.as_path(), "/dev/ttyACM0", &props);
    request.verbose = true;
    let plan = plan_upload(fixture.path(), &fixture.resolved(), &request).expect("plan");
    assert!(
        plan.recipe.argv.contains(&"-v".to_string()),
        "{:?}",
        plan.recipe.argv
    );
    assert!(
        !plan.recipe.argv.contains(&"-q".to_string()),
        "verbose replaces quiet, it does not add to it: {:?}",
        plan.recipe.argv
    );
}

#[test]
fn a_protocol_selects_its_own_uploader() {
    let fixture = Fixture::new(BOARDS, AVR_PLATFORM);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let props = no_props();
    let mut request = request(image.as_path(), "192.168.1.50", &props);
    request.protocol = Some("network");
    let plan = plan_upload(fixture.path(), &fixture.resolved(), &request).expect("plan");
    assert_eq!(plan.tool, "arduino_ota");
    assert_eq!(plan.key, "tools.arduino_ota.upload.pattern");
    // `{cmd}` is scoped too, and it is not a `.path`: it resolves to
    // `tools.arduino_ota.cmd`.
    assert!(
        plan.recipe.argv[0].ends_with("/bin/ota"),
        "{:?}",
        plan.recipe.argv
    );
    assert!(plan.recipe.argv.contains(&"--address".to_string()));
    assert!(plan.recipe.argv.contains(&"192.168.1.50".to_string()));
}

#[test]
fn an_unknown_protocol_falls_back_to_the_default_tool() {
    // Arduino's builder treats `upload.tool.default` as the protocol-less
    // fallback, and the Uno declares it beside its serial uploader.
    let fixture = Fixture::new(BOARDS, AVR_PLATFORM);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let props = no_props();
    let mut request = request(image.as_path(), "/dev/ttyACM0", &props);
    request.protocol = Some("serial_that_is_not_declared");
    let plan = plan_upload(fixture.path(), &fixture.resolved(), &request).expect("plan");
    assert_eq!(plan.tool, "avrdude");
}

#[test]
fn a_board_with_no_uploader_is_refused_with_the_keys_it_could_declare() {
    let boards = BOARDS.replace("uno.upload.tool", "uno.not_an_upload_tool");
    let fixture = Fixture::new(&boards, AVR_PLATFORM);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let props = no_props();
    let error = plan_upload(
        fixture.path(),
        &fixture.resolved(),
        &request(image.as_path(), "/dev/ttyACM0", &props),
    )
    .expect_err("no uploader");
    let message = error.to_string();
    assert!(message.contains("upload.tool.default"), "{message}");
    assert!(message.contains("upload.tool"), "{message}");
}

#[test]
fn a_missing_upload_pattern_lists_the_ones_the_package_declares() {
    let boards = BOARDS
        .replace("uno.upload.tool=avrdude", "uno.upload.tool=ghost")
        .replace(
            "uno.upload.tool.default=avrdude",
            "uno.upload.tool.default=ghost",
        );
    let fixture = Fixture::new(&boards, AVR_PLATFORM);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let props = no_props();
    let error = plan_upload(
        fixture.path(),
        &fixture.resolved(),
        &request(image.as_path(), "/dev/ttyACM0", &props),
    )
    .expect_err("missing pattern");
    let message = error.to_string();
    assert!(message.contains("tools.ghost.upload.pattern"), "{message}");
    assert!(
        message.contains("tools.avrdude.upload.pattern"),
        "{message}"
    );
}

#[test]
fn an_empty_pattern_is_refused_by_name() {
    // A package may declare `tools.<tool>.upload.pattern=` with no value; the
    // planner must say so instead of expanding an empty command.
    let platform: String = AVR_PLATFORM
        .lines()
        .map(|line| {
            if line.starts_with("tools.avrdude.upload.pattern=") {
                "tools.avrdude.upload.pattern="
            } else {
                line
            }
        })
        .collect::<Vec<&str>>()
        .join("\n");
    let fixture = Fixture::new(BOARDS, &platform);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let props = no_props();
    let error = plan_upload(
        fixture.path(),
        &fixture.resolved(),
        &request(image.as_path(), "/dev/ttyACM0", &props),
    )
    .expect_err("empty pattern");
    let message = error.to_string();
    assert!(
        message.contains("tools.avrdude.upload.pattern"),
        "{message}"
    );
    assert!(message.contains("declared empty"), "{message}");
}

#[test]
fn an_unresolvable_scoped_reference_is_refused_with_its_namespace() {
    let platform = AVR_PLATFORM.replace("{path}/bin/avrdude", "{missing.path}/bin/avrdude");
    let fixture = Fixture::new(BOARDS, &platform);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let props = no_props();
    let error = plan_upload(
        fixture.path(),
        &fixture.resolved(),
        &request(image.as_path(), "/dev/ttyACM0", &props),
    )
    .expect_err("unresolvable");
    let message = error.to_string();
    assert!(message.contains("{missing.path}"), "{message}");
    assert!(message.contains("tools.avrdude."), "{message}");
}

#[test]
fn an_elf_is_not_flashed() {
    let fixture = Fixture::new(BOARDS, AVR_PLATFORM);
    let build = fixture.build_dir();
    let elf = build.join("Blink.elf");
    let props = no_props();
    let error = plan_upload(
        fixture.path(),
        &fixture.resolved(),
        &request(elf.as_path(), "/dev/ttyACM0", &props),
    )
    .expect_err("elf");
    assert!(error.to_string().contains("is an ELF"), "{error}");
}

#[test]
fn a_missing_image_is_refused_before_the_port_is_read() {
    let fixture = Fixture::new(BOARDS, AVR_PLATFORM);
    let build = fixture.build_dir();
    let absent = build.join("Absent.hex");
    let props = no_props();
    let error = plan_upload(
        fixture.path(),
        &fixture.resolved(),
        &request(absent.as_path(), "/dev/ttyACM0", &props),
    )
    .expect_err("missing image");
    assert!(error.to_string().contains("--objcopy"), "{error}");
}

#[test]
fn an_empty_port_is_refused_rather_than_invented() {
    let fixture = Fixture::new(BOARDS, AVR_PLATFORM);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let props = no_props();
    let error = plan_upload(
        fixture.path(),
        &fixture.resolved(),
        &request(image.as_path(), "  ", &props),
    )
    .expect_err("empty port");
    assert!(error.to_string().contains("--port"), "{error}");
}

#[test]
fn the_port_file_is_the_last_component() {
    let platform = AVR_PLATFORM.replace("\"-P{serial.port}\"", "\"-P{serial.port.file}\"");
    let fixture = Fixture::new(BOARDS, &platform);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let props = no_props();
    let plan = plan_upload(
        fixture.path(),
        &fixture.resolved(),
        &request(image.as_path(), "/dev/ttyACM0", &props),
    )
    .expect("plan");
    assert!(
        plan.recipe.argv.contains(&"-PttyACM0".to_string()),
        "{:?}",
        plan.recipe.argv
    );
}

#[test]
fn a_caller_property_that_shadows_the_builder_is_refused() {
    let fixture = Fixture::new(BOARDS, AVR_PLATFORM);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let mut props = HashMap::new();
    props.insert("serial.port".to_string(), "/dev/ttyUSB0".to_string());
    let error = plan_upload(
        fixture.path(),
        &fixture.resolved(),
        &request(image.as_path(), "/dev/ttyACM0", &props),
    )
    .expect_err("collision");
    assert!(error.to_string().contains("serial.port"), "{error}");
}

#[test]
fn a_command_that_names_another_image_is_refused() {
    // The image path sits inside a larger token, so the check is containment —
    // but containment must not degrade into "any argument will do": a package
    // whose recipe flashes a different file is refused by name.
    let platform = AVR_PLATFORM.replace(
        "-Uflash:w:{build.path}/{build.project_name}.hex:i",
        "-Uflash:w:{build.path}/Other.hex:i",
    );
    let fixture = Fixture::new(BOARDS, &platform);
    let build = fixture.build_dir();
    let image = build.join("Blink.hex");
    let props = no_props();
    let error = plan_upload(
        fixture.path(),
        &fixture.resolved(),
        &request(image.as_path(), "/dev/ttyACM0", &props),
    )
    .expect_err("names another image");
    let message = error.to_string();
    assert!(message.contains("does not name"), "{message}");
    assert!(message.contains("Blink.hex"), "{message}");
}
