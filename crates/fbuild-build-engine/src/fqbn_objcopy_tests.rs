//! Tests for [`crate::fqbn_objcopy`] (FastLED/fbuild#1298, follow-up 4f).
//!
//! The `platform.txt` excerpts are the real `arduino:avr@1.8.6` and
//! `Seeeduino:mbed@2.9.3` lines this stage has to survive: two AVR images, an
//! empty `eep` recipe and a `.zip` that packages an earlier `.hex`. Nothing
//! here converts anything except the two failure paths, which must be provable
//! without a toolchain installed.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use super::{ObjcopyRequest, objcopy, plan_objcopy};
use crate::fqbn::{Fqbn, ResolvedFqbn, resolve};

/// A temporary Arduino data dir holding one AVR package and its toolchain.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new(platform_txt: &str) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let fixture = Self { dir };
        fixture.package(platform_txt);
        fixture.tool("avr-gcc", "7.3.0-atmel3.6.1-arduino7", "avr-gcc");
        fixture.tool("avr-gcc", "7.3.0-atmel3.6.1-arduino7", "avr-objcopy");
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

    fn package(&self, platform_txt: &str) {
        let root = self.package_root();
        fs::create_dir_all(root.as_path()).expect("package dir");
        fs::write(root.join("boards.txt").as_path(), BOARDS).expect("boards.txt");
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
        let bin = NormalizedPath::new(self.path())
            .join("packages")
            .join("arduino")
            .join("tools")
            .join(name)
            .join(version)
            .join("bin");
        fs::create_dir_all(bin.as_path()).expect("tool bin dir");
        fs::write(bin.join(binary).as_path(), "").expect("tool binary");
    }

    /// A build directory holding the image the link half wrote.
    fn build_dir(&self) -> NormalizedPath {
        let dir = NormalizedPath::new(self.path()).join("build dir");
        fs::create_dir_all(dir.as_path()).expect("build dir");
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

fn request<'a>(elf: &'a Path, props: &'a HashMap<String, String>) -> ObjcopyRequest<'a> {
    ObjcopyRequest {
        elf,
        caller_props: props,
    }
}

const BOARDS: &str = "\
uno.name=Arduino Uno
uno.build.mcu=atmega328p
uno.build.f_cpu=16000000L
uno.build.board=AVR_UNO
uno.build.core=arduino
uno.build.variant=standard
";

/// `arduino:avr@1.8.6` `platform.txt`: the two objcopy recipes, verbatim.
const AVR_PLATFORM: &str = "\
name=Arduino AVR Boards
version=1.8.6
compiler.path={runtime.tools.avr-gcc.path}/bin/
compiler.objcopy.cmd=avr-objcopy
compiler.objcopy.eep.flags=-O ihex -j .eeprom --set-section-flags=.eeprom=alloc,load
compiler.objcopy.eep.extra_flags=
compiler.elf2hex.cmd=avr-objcopy
compiler.elf2hex.flags=-O ihex -R .eeprom
compiler.elf2hex.extra_flags=
recipe.objcopy.eep.pattern=\"{compiler.path}{compiler.objcopy.cmd}\" {compiler.objcopy.eep.flags} {compiler.objcopy.eep.extra_flags} \"{build.path}/{build.project_name}.elf\" \"{build.path}/{build.project_name}.eep\"
recipe.objcopy.hex.pattern=\"{compiler.path}{compiler.elf2hex.cmd}\" {compiler.elf2hex.flags} {compiler.elf2hex.extra_flags} \"{build.path}/{build.project_name}.elf\" \"{build.path}/{build.project_name}.hex\"
";

/// The `Seeeduino:mbed@2.9.3` shape: an empty `eep` recipe, and a `zip` step
/// that packages the `.hex` an earlier step produced rather than the ELF.
const MBED_PLATFORM: &str = "\
name=Seeed Boards
version=2.9.3
compiler.path={runtime.tools.avr-gcc.path}/bin/
compiler.elf2hex.cmd=avr-objcopy
compiler.elf2hex.bin.flags=-O binary
compiler.elf2hex.hex.flags=-O ihex
compiler.elf2hex.extra_flags=
recipe.objcopy.eep.pattern=
recipe.objcopy.bin.pattern=\"{compiler.path}{compiler.elf2hex.cmd}\" {compiler.elf2hex.bin.flags} {compiler.elf2hex.extra_flags} \"{build.path}/{build.project_name}.elf\" \"{build.path}/{build.project_name}.bin\"
recipe.objcopy.hex.pattern=\"{compiler.path}{compiler.elf2hex.cmd}\" {compiler.elf2hex.hex.flags} {compiler.elf2hex.extra_flags} \"{build.path}/{build.project_name}.hex\"
recipe.objcopy.zip.pattern=zip -j \"{build.path}/{build.project_name}.zip\" \"{build.path}/{build.project_name}.hex\"
";

#[test]
fn plans_every_declared_image_in_name_order() {
    let fixture = Fixture::new(AVR_PLATFORM);
    let build = fixture.build_dir();
    let elf = build.join("Blink.elf");
    let plan = plan_objcopy(
        fixture.path(),
        &fixture.resolved(),
        &request(elf.as_path(), &HashMap::new()),
    )
    .expect("plan");

    let paths: Vec<String> = plan
        .images
        .iter()
        .map(|image| image.path.display_slash())
        .collect();
    assert_eq!(
        paths,
        vec![
            build.join("Blink.eep").display_slash(),
            build.join("Blink.hex").display_slash(),
        ]
    );
    assert_eq!(
        plan.images
            .iter()
            .map(|image| image.recipe.key.clone())
            .collect::<Vec<String>>(),
        vec![
            "recipe.objcopy.eep.pattern".to_string(),
            "recipe.objcopy.hex.pattern".to_string(),
        ]
    );
    // Every command reads the linked ELF and writes the image derived for it.
    for image in &plan.images {
        assert!(
            image.recipe.argv.contains(&elf.display_slash()),
            "{:?}",
            image.recipe.argv
        );
        assert!(
            image.recipe.argv.contains(&image.path.display_slash()),
            "{:?}",
            image.recipe.argv
        );
    }
    assert_eq!(
        plan.label(),
        "objcopy 2 image(s) from Blink.elf".to_string()
    );
}

#[test]
fn skips_an_empty_recipe_and_runs_a_consumer_after_its_input() {
    let fixture = Fixture::new(MBED_PLATFORM);
    let build = fixture.build_dir();
    let elf = build.join("Blink.elf");
    let plan = plan_objcopy(
        fixture.path(),
        &fixture.resolved(),
        &request(elf.as_path(), &HashMap::new()),
    )
    .expect("plan");

    let keys: Vec<String> = plan
        .images
        .iter()
        .map(|image| image.recipe.key.clone())
        .collect();
    // `eep` is declared with no value: Arduino skips it, and so does the plan.
    assert_eq!(
        keys,
        vec![
            "recipe.objcopy.bin.pattern".to_string(),
            "recipe.objcopy.hex.pattern".to_string(),
            "recipe.objcopy.zip.pattern".to_string(),
        ]
    );
    let zip = plan.images.last().expect("zip image");
    let hex = build.join("Blink.hex");
    assert!(
        zip.recipe.argv.contains(&hex.display_slash()),
        "the zip step must consume the hex an earlier step wrote: {:?}",
        zip.recipe.argv
    );
}

#[test]
fn refuses_a_recipe_that_does_not_name_its_derived_image() {
    let platform = "\
name=Broken Boards
version=1.0.0
compiler.path={runtime.tools.avr-gcc.path}/bin/
compiler.elf2hex.cmd=avr-objcopy
recipe.objcopy.hex.pattern=\"{compiler.path}{compiler.elf2hex.cmd}\" -O ihex \"{build.path}/{build.project_name}.elf\" \"{build.path}/firmware.hex\"
";
    let fixture = Fixture::new(platform);
    let build = fixture.build_dir();
    let elf = build.join("Blink.elf");
    let error = plan_objcopy(
        fixture.path(),
        &fixture.resolved(),
        &request(elf.as_path(), &HashMap::new()),
    )
    .expect_err("command writes elsewhere");
    let message = error.to_string();
    assert!(message.contains("recipe.objcopy.hex.pattern"), "{message}");
    assert!(message.contains("Blink.hex"), "{message}");
}

#[test]
fn refuses_a_package_with_no_objcopy_recipe() {
    let platform = "\
name=No Images Boards
version=1.0.0
compiler.path={runtime.tools.avr-gcc.path}/bin/
recipe.c.o.pattern=\"{compiler.path}avr-gcc\" -c \"{source_file}\" -o \"{object_file}\"
recipe.objcopy.eep.pattern=
";
    let fixture = Fixture::new(platform);
    let build = fixture.build_dir();
    let elf = build.join("Blink.elf");
    let error = plan_objcopy(
        fixture.path(),
        &fixture.resolved(),
        &request(elf.as_path(), &HashMap::new()),
    )
    .expect_err("no image recipe");
    let message = error.to_string();
    assert!(message.contains("declares no non-empty"), "{message}");
    assert!(message.contains("recipe.c.o.pattern"), "{message}");
}

#[test]
fn refuses_an_input_that_is_not_the_linked_elf() {
    let fixture = Fixture::new(AVR_PLATFORM);
    let build = fixture.build_dir();
    fs::write(build.join("Blink.bin").as_path(), "BIN\n").expect("bin");
    let error = plan_objcopy(
        fixture.path(),
        &fixture.resolved(),
        &request(build.join("Blink.bin").as_path(), &HashMap::new()),
    )
    .expect_err("not an elf");
    let message = error.to_string();
    assert!(message.contains("linked `<name>.elf`"), "{message}");
    assert!(message.contains("Blink.bin"), "{message}");
}

#[test]
fn objcopy_refuses_a_missing_elf_and_names_the_link_step() {
    let fixture = Fixture::new(AVR_PLATFORM);
    let build = fixture.build_dir();
    let elf = build.join("Blink.elf");
    let plan = plan_objcopy(
        fixture.path(),
        &fixture.resolved(),
        &request(elf.as_path(), &HashMap::new()),
    )
    .expect("plan");
    fs::remove_file(elf.as_path()).expect("remove elf");
    let error = objcopy(&plan).expect_err("no elf");
    let message = error.to_string();
    assert!(message.contains("--link"), "{message}");
    assert!(message.contains("Blink.elf"), "{message}");
}

#[test]
fn names_the_step_whose_tool_cannot_run() {
    let platform = "\
name=Missing Tool Boards
version=1.0.0
compiler.path=
compiler.elf2hex.cmd=fbuild-no-such-objcopy-tool
recipe.objcopy.hex.pattern=\"{compiler.path}{compiler.elf2hex.cmd}\" \"{build.path}/{build.project_name}.elf\" \"{build.path}/{build.project_name}.hex\"
";
    let fixture = Fixture::new(platform);
    let build = fixture.build_dir();
    let elf = build.join("Blink.elf");
    let plan = plan_objcopy(
        fixture.path(),
        &fixture.resolved(),
        &request(elf.as_path(), &HashMap::new()),
    )
    .expect("plan");
    let error = objcopy(&plan).expect_err("tool missing");
    let message = error.to_string();
    assert!(message.contains("recipe.objcopy.hex.pattern"), "{message}");
    assert!(message.contains("could not run"), "{message}");
}
