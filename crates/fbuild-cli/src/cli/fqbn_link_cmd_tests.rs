//! Tests for [`super`] (`fbuild fqbn --archive` / `--link`, FastLED/fbuild#1298
//! follow-up 4c).
//!
//! Every case builds a real package tree under a temporary Arduino data dir and
//! drives [`super::plan_and_run`] — the same function the binary's
//! `run_steps` calls — then renders through [`super::steps_text`] /
//! [`super::steps_json`]. Nothing here runs `ar` or a linker.

use std::fs;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use super::{BuildCli, plan_and_run, steps_json, steps_text};
use crate::cli::fqbn_cmd::FqbnQuery;

const BOARDS: &str = "\
uno.name=Arduino Uno
uno.build.mcu=atmega328p
uno.build.f_cpu=16000000L
uno.build.board=AVR_UNO
uno.build.core=arduino
uno.build.variant=standard
uno.build.ldscript=linker_script.ld
uno.upload.tool=avrdude
uno.upload.tool.default=avrdude
uno.upload.protocol=arduino
";

/// The `arduino:avr@1.8.6` recipe lines this cell consumes, verbatim.
const PLATFORM: &str = "\
name=Arduino AVR Boards
version=1.8.6
compiler.path={runtime.tools.avr-gcc.path}/bin/
compiler.ar.cmd=avr-ar
compiler.ar.flags=rcs
compiler.ar.extra_flags=
compiler.c.elf.cmd=avr-gcc
compiler.c.elf.flags=-Os
compiler.c.elf.extra_flags=
compiler.c.elf.libs=-lm
compiler.ldflags=
build.extra_flags=
compiler.objcopy.cmd=avr-objcopy
compiler.objcopy.eep.flags=-O ihex -j .eeprom
compiler.objcopy.eep.extra_flags=
compiler.elf2hex.cmd=avr-objcopy
compiler.elf2hex.flags=-O ihex -R .eeprom
compiler.elf2hex.extra_flags=
recipe.ar.pattern=\"{compiler.path}{compiler.ar.cmd}\" {compiler.ar.flags} {compiler.ar.extra_flags} \"{archive_file_path}\" \"{object_file}\"
recipe.c.combine.pattern=\"{compiler.path}{compiler.c.elf.cmd}\" {compiler.c.elf.flags} -mmcu={build.mcu} -DF_CPU={build.f_cpu} -DARDUINO={runtime.ide.version} -DARDUINO_ARCH_{build.arch} {compiler.c.elf.extra_flags} {build.extra_flags} {compiler.ldflags} -o \"{build.path}/{build.project_name}.elf\" {object_files} \"{archive_file_path}\" \"-L{build.path}\" -lm {compiler.c.elf.libs}
recipe.objcopy.eep.pattern=\"{compiler.path}{compiler.objcopy.cmd}\" {compiler.objcopy.eep.flags} {compiler.objcopy.eep.extra_flags} \"{build.path}/{build.project_name}.elf\" \"{build.path}/{build.project_name}.eep\"
recipe.objcopy.hex.pattern=\"{compiler.path}{compiler.elf2hex.cmd}\" {compiler.elf2hex.flags} {compiler.elf2hex.extra_flags} \"{build.path}/{build.project_name}.elf\" \"{build.path}/{build.project_name}.hex\"
tools.avrdude.path={runtime.tools.avrdude.path}
tools.avrdude.cmd.path={path}/bin/avrdude
tools.avrdude.upload.params.verbose=-v
tools.avrdude.upload.params.quiet=-q -q
tools.avrdude.upload.verify=
tools.avrdude.upload.pattern=\"{cmd.path}\" {upload.verbose} {upload.verify} -p{build.mcu} -c{upload.protocol} \"-P{serial.port}\" \"-Uflash:w:{build.path}/{build.project_name}.hex:i\"
";

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            dir: TempDir::new().expect("temp dir"),
        };
        fixture.package();
        fixture.tool("avr-gcc");
        fixture.tool("avr-ar");
        fixture.named_tool("avrdude", "6.3.0-arduino17", "bin/avrdude");
        fixture.core_file("wiring.c");
        fixture.variant_file("standard/pins_arduino.h");
        let build = fixture.build_dir();
        fs::write(build.join("Blink.elf").as_path(), "ELF\n").expect("elf");
        fs::write(build.join("wiring.c.o").as_path(), "OBJECT\n").expect("object");
        fs::write(build.join("Blink.cpp.o").as_path(), "OBJECT\n").expect("object");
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

    fn package(&self) {
        let root = self.package_root();
        fs::create_dir_all(root.as_path()).expect("package dir");
        fs::write(root.join("boards.txt").as_path(), BOARDS).expect("boards.txt");
        fs::write(root.join("platform.txt").as_path(), PLATFORM).expect("platform.txt");
    }

    fn core_file(&self, name: &str) {
        let path = self.package_root().join("cores").join("arduino").join(name);
        fs::create_dir_all(path.as_path().parent().expect("parent")).expect("core dir");
        fs::write(path.as_path(), "int fbuild_fixture_core;\n").expect("core source");
    }

    fn variant_file(&self, relative: &str) {
        let path = self.package_root().join("variants").join(relative);
        fs::create_dir_all(path.as_path().parent().expect("parent")).expect("variant dir");
        fs::write(path.as_path(), "#pragma once\n").expect("variant header");
    }

    fn tool(&self, binary: &str) {
        let bin = NormalizedPath::new(self.path())
            .join("packages")
            .join("arduino")
            .join("tools")
            .join("avr-gcc")
            .join("7.3.0-atmel3.6.1-arduino7")
            .join("bin");
        fs::create_dir_all(bin.as_path()).expect("tool bin dir");
        fs::write(bin.join(binary).as_path(), "#!/bin/sh\n").expect("tool binary");
    }

    fn named_tool(&self, name: &str, version: &str, binary: &str) {
        let root = NormalizedPath::new(self.path())
            .join("packages")
            .join("arduino")
            .join("tools")
            .join(name)
            .join(version);
        let path = root.join(binary);
        fs::create_dir_all(path.as_path().parent().expect("parent")).expect("tool dir");
        fs::write(path.as_path(), "#!/bin/sh\n").expect("tool binary");
    }

    fn hex(&self) -> String {
        let build = self.build_dir();
        fs::write(build.join("Blink.hex").as_path(), ":00000001FF\n").expect("hex");
        build.join("Blink.hex").display_slash()
    }

    fn build_dir(&self) -> NormalizedPath {
        let dir = NormalizedPath::new(self.path()).join("build");
        fs::create_dir_all(dir.as_path()).expect("build dir");
        dir
    }

    fn query(&self, json: bool) -> FqbnQuery<'_> {
        let data_dir = Box::leak(self.path().to_string_lossy().into_owned().into_boxed_str());
        let props: &'static [String] =
            Box::leak(vec!["runtime.ide.version=10607".to_string()].into_boxed_slice());
        FqbnQuery {
            raw: "arduino:avr:uno",
            version: None,
            data_dir: Some(data_dir),
            json,
            recipe: None,
            props,
            sketch: None,
            library_roots: &[],
        }
    }

    fn objects(&self) -> Vec<String> {
        let build = self.build_dir();
        vec![
            build.join("wiring.c.o").display_slash(),
            build.join("Blink.cpp.o").display_slash(),
        ]
    }

    fn archive(&self) -> String {
        self.build_dir().join("core.a").display_slash()
    }

    fn elf(&self) -> String {
        self.build_dir().join("Blink.elf").display_slash()
    }
}

#[test]
fn the_archive_report_names_one_command_per_object() {
    let fixture = Fixture::new();
    let query = fixture.query(false);
    let objects = fixture.objects();
    let archive = fixture.archive();
    let steps = plan_and_run(
        &query,
        &BuildCli {
            objects: &objects,
            archive: Some(archive.as_str()),
            link: None,
            core_archive: None,
            objcopy: None,
            upload: None,
            port: None,
            protocol: None,
            upload_verbose: false,
            run: false,
        },
    );
    let text = steps_text(query.raw, &steps);
    assert!(text.contains(&format!("archive_file={archive}")), "{text}");
    assert!(text.contains("archive_recipe=recipe.ar.pattern"), "{text}");
    assert!(text.contains("archive_objects=2"), "{text}");
    assert!(
        text.contains(&format!("archive_object.0={}", objects[0])),
        "{text}"
    );
    assert!(
        text.contains(&format!("archive_object.1={}", objects[1])),
        "{text}"
    );
    assert!(text.contains("archive_command.0="), "{text}");
    assert!(text.contains("archive_command.1="), "{text}");
    // A plan is data: no exit code is reported until something ran.
    assert!(!text.contains("archive_exit="), "{text}");
    assert!(!text.contains("link_output="), "{text}");
}

#[test]
fn the_link_step_names_the_core_archive_it_consumes() {
    let fixture = Fixture::new();
    let query = fixture.query(false);
    let objects = fixture.objects();
    let archive = fixture.archive();
    let elf = fixture.elf();
    let steps = plan_and_run(
        &query,
        &BuildCli {
            objects: &objects,
            archive: None,
            link: Some(elf.as_str()),
            core_archive: Some(archive.as_str()),
            objcopy: None,
            upload: None,
            port: None,
            protocol: None,
            upload_verbose: false,
            run: false,
        },
    );
    let text = steps_text(query.raw, &steps);
    assert!(!text.contains("archive_file="), "{text}");
    assert!(text.contains(&format!("link_output={elf}")), "{text}");
    assert!(text.contains(&format!("link_archive={archive}")), "{text}");
    assert!(
        text.contains("link_recipe=recipe.c.combine.pattern"),
        "{text}"
    );
    assert!(text.contains("link_objects=2"), "{text}");
    // The command names the requested elf and the archive.
    let command = text
        .lines()
        .find_map(|line| line.strip_prefix("link_command="))
        .expect("link command");
    assert!(command.contains(&elf), "{command}");
    assert!(command.contains(&archive), "{command}");
    assert!(steps.is_ok());
}

#[test]
fn a_plan_failure_is_reported_in_band_with_the_identity() {
    let fixture = Fixture::new();
    let query = fixture.query(false);
    let absent = fixture.build_dir().join("Nope.c.o").display_slash();
    let objects = vec![absent.clone()];
    let archive = fixture.archive();
    let steps = plan_and_run(
        &query,
        &BuildCli {
            objects: &objects,
            archive: Some(archive.as_str()),
            link: None,
            core_archive: None,
            objcopy: None,
            upload: None,
            port: None,
            protocol: None,
            upload_verbose: false,
            run: false,
        },
    );
    let text = steps_text(query.raw, &steps);
    assert!(text.contains("fqbn=arduino:avr:uno"), "{text}");
    assert!(text.contains("archive_link_error="), "{text}");
    assert!(text.contains("Nope.c.o"), "{text}");
    assert!(steps.is_err());
}

#[test]
fn the_json_report_carries_both_steps() {
    let fixture = Fixture::new();
    let query = fixture.query(true);
    let objects = fixture.objects();
    let archive = fixture.archive();
    let elf = fixture.elf();
    let archive_only = plan_and_run(
        &query,
        &BuildCli {
            objects: &objects,
            archive: Some(archive.as_str()),
            link: None,
            core_archive: None,
            objcopy: None,
            upload: None,
            port: None,
            protocol: None,
            upload_verbose: false,
            run: false,
        },
    );
    let document: serde_json::Value =
        serde_json::from_str(&steps_json(query.raw, &archive_only)).expect("json");
    assert_eq!(document["fqbn"], "arduino:avr:uno");
    assert_eq!(document["archive"]["recipe"], "recipe.ar.pattern");
    assert_eq!(document["archive"]["objects"].as_array().unwrap().len(), 2);
    assert!(document["link"].is_null());
    assert!(document["archive_link_error"].is_null());

    let link_only = plan_and_run(
        &query,
        &BuildCli {
            objects: &objects,
            archive: None,
            link: Some(elf.as_str()),
            core_archive: Some(archive.as_str()),
            objcopy: None,
            upload: None,
            port: None,
            protocol: None,
            upload_verbose: false,
            run: false,
        },
    );
    let document: serde_json::Value =
        serde_json::from_str(&steps_json(query.raw, &link_only)).expect("json");
    assert_eq!(document["link"]["recipe"], "recipe.c.combine.pattern");
    assert_eq!(document["link"]["output"], elf);
    assert_eq!(document["link"]["archive"], archive);
    assert!(document["archive"].is_null());
}

/// The `mbed`-shaped package: a pre-link hook composes
/// `{build.path}/{build.ldscript}` from the variant copy, and the link uses it.
const MBED_STYLE_PLATFORM: &str = "\
name=Arduino mbed-enabled Boards
version=2.9.3
compiler.path={runtime.tools.avr-gcc.path}/bin/
compiler.ar.cmd=avr-ar
compiler.ar.flags=rcs
compiler.ar.extra_flags=
compiler.c.elf.cmd=avr-gcc
compiler.c.elf.flags=-Wl,--gc-sections
compiler.c.elf.extra_flags=
compiler.c.elf.libs=
compiler.ldflags=
build.extra_flags=
recipe.ar.pattern=\"{compiler.path}{compiler.ar.cmd}\" {compiler.ar.flags} {compiler.ar.extra_flags} \"{archive_file_path}\" \"{object_file}\"
recipe.hooks.linking.prelink.1.pattern=\"{compiler.path}{compiler.c.elf.cmd}\" -E -P -x c \"{build.variant.path}/{build.ldscript}\" -o \"{build.path}/{build.ldscript}\"
recipe.c.combine.pattern=\"{compiler.path}{compiler.c.elf.cmd}\" {compiler.c.elf.flags} \"-T{build.path}/{build.ldscript}\" -o \"{build.path}/{build.project_name}.elf\" {object_files} \"{archive_file_path}\" -L{build.path} {compiler.c.elf.libs}
";

#[test]
fn the_link_report_names_the_prelink_hooks_in_order() {
    let fixture = Fixture::new();
    fixture.variant_file("standard/linker_script.ld");
    let root = fixture.package_root();
    fs::write(root.join("platform.txt").as_path(), MBED_STYLE_PLATFORM).expect("platform.txt");
    let objects = fixture.objects();
    let archive = fixture.archive();
    let elf = fixture.elf();

    let query = fixture.query(false);
    let steps = plan_and_run(
        &query,
        &BuildCli {
            objects: &objects,
            archive: None,
            link: Some(elf.as_str()),
            core_archive: Some(archive.as_str()),
            objcopy: None,
            upload: None,
            port: None,
            protocol: None,
            upload_verbose: false,
            run: false,
        },
    );
    let text = steps_text(query.raw, &steps);
    assert!(text.contains("link_hooks=1"), "{text}");
    let hook = text
        .lines()
        .find_map(|line| line.strip_prefix("link_hook.0="))
        .unwrap_or_else(|| panic!("no hook line in {text}"));
    assert!(hook.contains("-E -P"), "{hook}");
    // A plan is data: nothing ran, so no hook count is reported.
    assert!(!text.contains("link_hooks_run="), "{text}");

    let query = fixture.query(true);
    let steps = plan_and_run(
        &query,
        &BuildCli {
            objects: &objects,
            archive: None,
            link: Some(elf.as_str()),
            core_archive: Some(archive.as_str()),
            objcopy: None,
            upload: None,
            port: None,
            protocol: None,
            upload_verbose: false,
            run: false,
        },
    );
    let document = steps_json(query.raw, &steps);
    let parsed: serde_json::Value = serde_json::from_str(&document).expect("json");
    let hooks = parsed["link"]["hooks"].as_array().expect("hooks array");
    assert_eq!(hooks.len(), 1, "{document}");
    assert!(
        hooks[0].as_str().expect("hook").contains("-E -P"),
        "{document}"
    );
}

#[test]
fn the_objcopy_report_names_each_image_the_package_writes() {
    let fixture = Fixture::new();
    let query = fixture.query(false);
    let elf = fixture.elf();
    let steps = plan_and_run(
        &query,
        &BuildCli {
            objects: &[],
            archive: None,
            link: None,
            core_archive: None,
            objcopy: Some(elf.as_str()),
            upload: None,
            port: None,
            protocol: None,
            upload_verbose: false,
            run: false,
        },
    );
    let text = steps_text(query.raw, &steps);
    let build = fixture.build_dir();
    assert!(text.contains(&format!("objcopy_elf={elf}")), "{text}");
    assert!(text.contains("objcopy_images=2"), "{text}");
    assert!(
        text.contains(&format!(
            "objcopy_image.0={}",
            build.join("Blink.eep").display_slash()
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "objcopy_image.1={}",
            build.join("Blink.hex").display_slash()
        )),
        "{text}"
    );
    assert!(
        text.contains("objcopy_recipe.0=recipe.objcopy.eep.pattern"),
        "{text}"
    );
    assert!(
        text.contains("objcopy_recipe.1=recipe.objcopy.hex.pattern"),
        "{text}"
    );
    assert!(text.contains("objcopy_command.1="), "{text}");
    // A plan is data: no exit code until something ran.
    assert!(!text.contains("objcopy_exit="), "{text}");
}

#[test]
fn the_json_report_carries_the_objcopy_images() {
    let fixture = Fixture::new();
    let query = fixture.query(true);
    let elf = fixture.elf();
    let steps = plan_and_run(
        &query,
        &BuildCli {
            objects: &[],
            archive: None,
            link: None,
            core_archive: None,
            objcopy: Some(elf.as_str()),
            upload: None,
            port: None,
            protocol: None,
            upload_verbose: false,
            run: false,
        },
    );
    let json = steps_json(query.raw, &steps);
    assert!(json.contains("\"objcopy\""), "{json}");
    assert!(json.contains("Blink.hex"), "{json}");
    assert!(json.contains("recipe.objcopy.hex.pattern"), "{json}");
}

#[test]
fn one_invocation_may_link_and_objcopy_the_image_it_wrote() {
    let fixture = Fixture::new();
    let query = fixture.query(false);
    let objects = fixture.objects();
    let elf = fixture.elf();
    let archive = fixture.archive();
    let steps = plan_and_run(
        &query,
        &BuildCli {
            objects: &objects,
            archive: None,
            link: Some(elf.as_str()),
            core_archive: Some(archive.as_str()),
            objcopy: Some(elf.as_str()),
            upload: None,
            port: None,
            protocol: None,
            upload_verbose: false,
            run: false,
        },
    );
    let text = steps_text(query.raw, &steps);
    assert!(text.contains("link_output="), "{text}");
    assert!(text.contains("objcopy_images=2"), "{text}");
}

#[test]
fn the_upload_report_names_the_tool_and_the_command() {
    let fixture = Fixture::new();
    let hex = fixture.hex();
    let query = fixture.query(false);
    let objects: Vec<String> = Vec::new();
    let steps = plan_and_run(
        &query,
        &BuildCli {
            objects: &objects,
            archive: None,
            link: None,
            core_archive: None,
            objcopy: None,
            upload: Some(hex.as_str()),
            port: Some("/dev/ttyACM0"),
            protocol: None,
            upload_verbose: false,
            run: false,
        },
    )
    .expect("plan");
    let text = steps_text(query.raw, &Ok(steps));
    assert!(text.contains("upload_tool=avrdude\n"), "{text}");
    assert!(
        text.contains("upload_recipe=tools.avrdude.upload.pattern\n"),
        "{text}"
    );
    assert!(text.contains("upload_port=/dev/ttyACM0\n"), "{text}");
    assert!(text.contains(&format!("upload_image={hex}\n")), "{text}");
    assert!(text.contains("-Uflash:w:"), "{text}");
    assert!(text.contains("-P/dev/ttyACM0"), "{text}");
    assert!(text.contains("-patmega328p"), "{text}");
}

#[test]
fn the_upload_json_carries_the_argv_and_no_outcome_without_run() {
    let fixture = Fixture::new();
    let hex = fixture.hex();
    let query = fixture.query(true);
    let objects: Vec<String> = Vec::new();
    let steps = plan_and_run(
        &query,
        &BuildCli {
            objects: &objects,
            archive: None,
            link: None,
            core_archive: None,
            objcopy: None,
            upload: Some(hex.as_str()),
            port: Some("/dev/ttyACM0"),
            protocol: None,
            upload_verbose: true,
            run: false,
        },
    )
    .expect("plan");
    let text = steps_json(query.raw, &Ok(steps));
    let document: serde_json::Value = serde_json::from_str(&text).expect("json");
    let upload = &document["upload"];
    assert_eq!(upload["tool"], "avrdude");
    assert_eq!(upload["port"], "/dev/ttyACM0");
    assert!(upload["outcome"].is_null(), "no --run, no outcome: {text}");
    let argv = upload["argv"].as_array().expect("argv");
    assert!(argv.iter().any(|arg| arg == "-v"), "verbose level: {text}");
}
