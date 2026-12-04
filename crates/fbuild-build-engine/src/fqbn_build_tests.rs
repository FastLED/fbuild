//! Tests for [`crate::fqbn_build`] (FastLED/fbuild#1298 follow-up 5).
//!
//! The package excerpt is the real Arduino AVR core 1.8.6 (`boards.txt`,
//! `platform.txt`, the core tree, the variant folder); the library and the
//! sketch are small fixtures in the shapes the resolver already reads. Nothing
//! here spawns a compiler: a plan is data, which is the point of splitting
//! [`crate::fqbn_build::plan_build`] from `build`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use super::{BuildRequest, HookStage, plan_build};
use crate::fqbn::{Fqbn, resolve};

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new(platform_extra: &str) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let fixture = Self { dir };
        fixture.package(&format!("{AVR_PLATFORM}{platform_extra}"));
        fixture.tool("avr-gcc", "7.3.0-atmel3.6.1-arduino7", "avr-gcc");
        fixture.core_file("wiring.c", "int fbuild_fixture_wiring;\n");
        fixture.core_file("main.cpp", "int main() { return 0; }\n");
        fixture.core_file("api/Print.cpp", "int fbuild_fixture_print;\n");
        fixture.core_file("api/Print.h", "#pragma once\n");
        fixture.core_file("Arduino.h", "#pragma once\n");
        fixture.core_file("avr/interrupt.S", "/* fixture */\n");
        fixture.variant_file("standard/pins_arduino.h", "#pragma once\n");
        fixture.variant_file("standard/variant.cpp", "int fbuild_fixture_variant;\n");
        fixture
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn package(&self, platform_txt: &str) {
        let root = self.package_root();
        fs::create_dir_all(root.as_path()).expect("package dir");
        fs::write(root.join("boards.txt").as_path(), AVR_BOARDS).expect("boards.txt");
        fs::write(root.join("platform.txt").as_path(), platform_txt).expect("platform.txt");
    }

    fn write_platform(&self, platform_txt: &str) {
        fs::write(
            self.package_root().join("platform.txt").as_path(),
            platform_txt,
        )
        .expect("platform.txt");
    }

    fn package_root(&self) -> NormalizedPath {
        NormalizedPath::new(self.path())
            .join("packages")
            .join("arduino")
            .join("hardware")
            .join("avr")
            .join("1.8.6")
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

    /// A 1.5-format library in the data dir, holding two sources and a header.
    fn library(&self, name: &str) -> NormalizedPath {
        let root = NormalizedPath::new(self.path())
            .join("libraries")
            .join(name);
        fs::create_dir_all(root.join("src").as_path()).expect("library dir");
        fs::write(
            root.join("library.properties").as_path(),
            format!("name={name}\nversion=1.0.0\nincludes={name}.h\n"),
        )
        .expect("library.properties");
        fs::write(
            root.join("src").join(format!("{name}.h")).as_path(),
            "#pragma once\n",
        )
        .expect("library header");
        fs::write(
            root.join("src").join(format!("{name}.cpp")).as_path(),
            "int fbuild_fixture_library;\n",
        )
        .expect("library source");
        fs::write(
            root.join("src").join("utility.cpp").as_path(),
            "int helper;\n",
        )
        .expect("library helper");
        root
    }

    /// `<sketch>/Blink.ino` beside a `src/` helper, plus an optional header.
    fn sketch(&self, name: &str, includes: &str, with_src: bool) -> NormalizedPath {
        let dir = NormalizedPath::new(self.path()).join(name);
        fs::create_dir_all(dir.join("src").as_path()).expect("sketch dir");
        fs::write(
            dir.join(format!("{name}.ino")).as_path(),
            format!("{includes}\nvoid setup() {{}}\nvoid loop() {{}}\n"),
        )
        .expect("sketch tab");
        if with_src {
            fs::write(
                dir.join("src").join("helper.cpp").as_path(),
                "int helper_fn;\n",
            )
            .expect("sketch source");
        }
        dir.join(format!("{name}.ino"))
    }

    fn build_dir(&self) -> NormalizedPath {
        NormalizedPath::new(self.path()).join("build")
    }

    fn resolved(&self) -> crate::fqbn::ResolvedFqbn {
        resolve(
            self.path(),
            &Fqbn::parse("arduino:avr:uno").expect("parse"),
            None,
        )
        .expect("resolve")
    }

    fn plan(&self, sketch: &NormalizedPath) -> super::BuildPlan {
        let build_dir = self.build_dir();
        plan_build(
            self.path(),
            &self.resolved(),
            &BuildRequest {
                sketch: sketch.as_path(),
                build_dir: build_dir.as_path(),
                library_roots: &[],
                caller_props: &caller_props(),
            },
        )
        .expect("plan")
    }
}

fn caller_props() -> HashMap<String, String> {
    let mut props = HashMap::new();
    props.insert("runtime.ide.version".to_string(), "10607".to_string());
    props
}

const AVR_BOARDS: &str = "\
uno.name=Arduino Uno
uno.build.mcu=atmega328p
uno.build.f_cpu=16000000L
uno.build.board=AVR_UNO
uno.build.core=arduino
uno.build.variant=standard
";

const AVR_PLATFORM: &str = "\
name=Arduino AVR Boards
version=1.8.6
compiler.path={runtime.tools.avr-gcc.path}/bin/
compiler.c.cmd=avr-gcc
compiler.c.flags=-c -g -Os {compiler.warning_flags} -std=gnu11
compiler.cpp.cmd=avr-g++
compiler.cpp.flags=-c -g -Os {compiler.warning_flags} -std=gnu++11
compiler.S.flags=-c -g -x assembler-with-cpp
compiler.ar.cmd=avr-ar
compiler.ar.flags=rcs
compiler.ar.extra_flags=
compiler.c.elf.cmd=avr-gcc
compiler.c.elf.flags=-Os
compiler.c.elf.extra_flags=
compiler.objcopy.cmd=avr-objcopy
compiler.objcopy.eep.flags=-O ihex -j .eeprom --set-section-flags=.eeprom=alloc,load
compiler.objcopy.eep.extra_flags=
compiler.elf2hex.cmd=avr-objcopy
compiler.elf2hex.flags=-O ihex -R .eeprom
compiler.elf2hex.extra_flags=
compiler.warning_flags=-w
compiler.ldflags=
compiler.libraries.ldflags=
build.extra_flags=
archive_file=core.a
archive_file_path={build.path}/{archive_file}
recipe.c.o.pattern=\"{compiler.path}{compiler.c.cmd}\" {compiler.c.flags} -mmcu={build.mcu} -DF_CPU={build.f_cpu} -DARDUINO={runtime.ide.version} -DARDUINO_{build.board} -DARDUINO_ARCH_{build.arch} {includes} \"{source_file}\" -o \"{object_file}\"
recipe.cpp.o.pattern=\"{compiler.path}{compiler.cpp.cmd}\" {compiler.cpp.flags} -mmcu={build.mcu} -DF_CPU={build.f_cpu} -DARDUINO={runtime.ide.version} -DARDUINO_{build.board} -DARDUINO_ARCH_{build.arch} {includes} \"{source_file}\" -o \"{object_file}\"
recipe.S.o.pattern=\"{compiler.path}{compiler.c.cmd}\" {compiler.S.flags} -mmcu={build.mcu} -DF_CPU={build.f_cpu} -DARDUINO={runtime.ide.version} {includes} \"{source_file}\" -o \"{object_file}\"
recipe.ar.pattern=\"{compiler.path}{compiler.ar.cmd}\" {compiler.ar.flags} {compiler.ar.extra_flags} \"{archive_file_path}\" \"{object_file}\"
recipe.c.combine.pattern=\"{compiler.path}{compiler.c.elf.cmd}\" {compiler.c.elf.flags} -mmcu={build.mcu} {compiler.c.elf.extra_flags} {compiler.ldflags} -o \"{build.path}/{build.project_name}.elf\" {object_files} {compiler.libraries.ldflags} \"{build.path}/{archive_file}\" \"-L{build.path}\" -lm
recipe.objcopy.eep.pattern=\"{compiler.path}{compiler.objcopy.cmd}\" {compiler.objcopy.eep.flags} {compiler.objcopy.eep.extra_flags} \"{build.path}/{build.project_name}.elf\" \"{build.path}/{build.project_name}.eep\"
recipe.objcopy.hex.pattern=\"{compiler.path}{compiler.elf2hex.cmd}\" {compiler.elf2hex.flags} {compiler.elf2hex.extra_flags} \"{build.path}/{build.project_name}.elf\" \"{build.path}/{build.project_name}.hex\"
";

fn plan_error(
    fixture: &Fixture,
    sketch: &NormalizedPath,
    library_roots: &[NormalizedPath],
) -> String {
    let build_dir = fixture.build_dir();
    plan_build(
        fixture.path(),
        &fixture.resolved(),
        &BuildRequest {
            sketch: sketch.as_path(),
            build_dir: build_dir.as_path(),
            library_roots,
            caller_props: &caller_props(),
        },
    )
    .expect_err("planning must refuse this")
    .to_string()
}

fn names(units: &[crate::fqbn_compile::CompileUnit]) -> Vec<String> {
    units
        .iter()
        .map(|unit| unit.object.display_slash())
        .collect()
}

#[test]
fn plans_the_whole_chain_for_an_uno_sketch() {
    let fixture = Fixture::new("");
    fixture.library("Wire");
    let sketch = fixture.sketch("Blink", "#include <Wire.h>", true);
    let plan = fixture.plan(&sketch);
    let build = fixture.build_dir().display_slash();

    // The core: every source plus the variant's own file, under core/.
    assert_eq!(plan.core_units.len(), 5, "{:?}", names(&plan.core_units));
    let core_objects = names(&plan.core_units);
    for object in &core_objects {
        assert!(object.starts_with(&build), "{object}");
        assert!(object.contains("/core/"), "{object}");
    }
    assert!(
        core_objects
            .iter()
            .any(|object| object.ends_with(&format!("{build}/core/variant/variant.cpp.o"))),
        "{core_objects:?}"
    );
    assert!(
        core_objects
            .iter()
            .any(|object| object.ends_with("core/api/Print.cpp.o")),
        "the core's subdirectory keeps its shape"
    );

    // The archive is rebuilt from exactly those objects.
    assert_eq!(
        plan.core_archive.archive.display_slash(),
        format!("{build}/core.a")
    );
    assert_eq!(plan.core_archive.invocations.len(), 5);

    // The library was selected from the sketch's include, and compiled.
    assert_eq!(plan.libraries, vec!["Wire".to_string()]);
    assert_eq!(
        plan.library_units.len(),
        2,
        "{:?}",
        names(&plan.library_units)
    );
    assert_eq!(plan.unresolved, Vec::<String>::new());

    // The generated tab and the sketch's own `src/` source.
    assert_eq!(
        plan.sketch_units.len(),
        2,
        "{:?}",
        names(&plan.sketch_units)
    );
    assert!(
        plan.sketch_units.iter().any(|unit| unit
            .object
            .display_slash()
            .ends_with("sketch/Blink.ino.cpp.o")),
        "{:?}",
        names(&plan.sketch_units)
    );

    // The link consumes the sketch and library objects and the archive.
    assert_eq!(
        plan.link.output.display_slash(),
        format!("{build}/Blink.elf")
    );
    assert_eq!(plan.link.objects.len(), 4);
    assert_eq!(
        plan.link
            .archive
            .as_ref()
            .map(NormalizedPath::display_slash),
        Some(format!("{build}/core.a"))
    );
    assert_eq!(plan.project_name, "Blink");

    // The images, in the package's name order (`eep` before `hex`).
    let images: Vec<String> = plan
        .objcopy
        .images
        .iter()
        .map(|image| image.path.display_slash())
        .collect();
    assert_eq!(
        images,
        vec![format!("{build}/Blink.eep"), format!("{build}/Blink.hex")]
    );
    assert!(plan.hooks.is_empty(), "the AVR core declares no hooks");
}

#[test]
fn the_sketch_unit_carries_the_core_and_library_include_dirs() {
    let fixture = Fixture::new("");
    fixture.library("Wire");
    let sketch = fixture.sketch("Blink", "#include <Wire.h>", false);
    let plan = fixture.plan(&sketch);
    let unit = plan
        .sketch_units
        .first()
        .expect("the generated tab is a unit");
    let dirs: Vec<String> = unit
        .include_dirs
        .iter()
        .map(NormalizedPath::display_slash)
        .collect();
    assert!(
        dirs.iter().any(|dir| dir.ends_with("cores/arduino")),
        "{dirs:?}"
    );
    assert!(
        dirs.iter().any(|dir| dir.ends_with("variants/standard")),
        "{dirs:?}"
    );
    assert!(
        dirs.iter().any(|dir| dir.ends_with("libraries/Wire/src")),
        "the selected library's include dir must reach the compiler: {dirs:?}"
    );

    // A library unit compiles against the core as well.
    let library_unit = plan.library_units.first().expect("library unit");
    let library_dirs: Vec<String> = library_unit
        .include_dirs
        .iter()
        .map(NormalizedPath::display_slash)
        .collect();
    assert!(
        library_dirs
            .iter()
            .any(|dir| dir.ends_with("cores/arduino")),
        "{library_dirs:?}"
    );
}

#[test]
fn every_unit_sees_the_build_root_as_build_path() {
    // Neither real AVR compile recipe names `build.path`, so the fixture puts
    // it in the C++ recipe: the point is that a unit living in `core/` or
    // `sketch/` still expands `{build.path}` to the one build root.
    let fixture = Fixture::new("");
    let platform = AVR_PLATFORM.replace(
        "recipe.cpp.o.pattern=\"{compiler.path}{compiler.cpp.cmd}\"",
        "recipe.cpp.o.pattern=\"{compiler.path}{compiler.cpp.cmd}\" -B\"{build.path}\"",
    );
    fixture.write_platform(&platform);
    fixture.library("Wire");
    let sketch = fixture.sketch("Blink", "#include <Wire.h>", false);
    let plan = fixture.plan(&sketch);
    let expected = format!("-B{}", fixture.build_dir().display_slash());
    let generated = plan
        .sketch_units
        .first()
        .expect("the generated tab is a unit");
    assert!(
        generated.recipe.argv.iter().any(|arg| arg == &expected),
        "sketch unit: {:?}",
        generated.recipe.argv
    );
    let core = plan
        .core_units
        .iter()
        .find(|unit| unit.object.display_slash().ends_with("main.cpp.o"))
        .expect("a C++ core unit");
    assert!(
        core.recipe.argv.iter().any(|arg| arg == &expected),
        "core unit: {:?}",
        core.recipe.argv
    );
    let library = plan.library_units.first().expect("library unit");
    assert!(
        library.recipe.argv.iter().any(|arg| arg == &expected),
        "library unit: {:?}",
        library.recipe.argv
    );
}

#[test]
fn hooks_run_in_stage_order_and_numeric_order() {
    let fixture = Fixture::new(
        "recipe.hooks.prebuild.10.pattern=echo ten\n\
         recipe.hooks.prebuild.2.pattern=echo two\n\
         recipe.hooks.sketch.prebuild.1.pattern=echo sketch\n\
         recipe.hooks.linking.postlink.1.pattern=echo postlink\n\
         recipe.hooks.postbuild.1.pattern=echo postbuild\n",
    );
    let sketch = fixture.sketch("Blink", "", false);
    let plan = fixture.plan(&sketch);
    let stages: Vec<(HookStage, String)> = plan
        .hooks
        .iter()
        .map(|hook| (hook.stage, hook.recipe.command.clone()))
        .collect();
    assert_eq!(
        stages,
        vec![
            (HookStage::Prebuild, "echo two".to_string()),
            (HookStage::Prebuild, "echo ten".to_string()),
            (HookStage::SketchPrebuild, "echo sketch".to_string()),
            (HookStage::LinkingPostlink, "echo postlink".to_string()),
            (HookStage::Postbuild, "echo postbuild".to_string()),
        ],
        "a numeric suffix is an order, not a string"
    );
}

#[test]
fn refuses_a_hook_stage_it_does_not_run_by_key() {
    let fixture = Fixture::new("recipe.hooks.core.prebuild.1.pattern=echo core\n");
    let sketch = fixture.sketch("Blink", "", false);
    let error = plan_error(&fixture, &sketch, &[]);
    assert!(
        error.contains("recipe.hooks.core.prebuild.1.pattern"),
        "{error}"
    );
    assert!(error.contains("core.prebuild"), "{error}");
    assert!(
        error.contains("sketch.prebuild"),
        "name what it does run: {error}"
    );
}

#[test]
fn refuses_a_sketch_that_is_not_named_after_its_folder() {
    let fixture = Fixture::new("");
    let dir = NormalizedPath::new(fixture.path()).join("Blink");
    fs::create_dir_all(dir.as_path()).expect("sketch dir");
    let other = dir.join("Other.ino");
    fs::write(other.as_path(), "void setup() {}\nvoid loop() {}\n").expect("sketch tab");
    let error = plan_error(&fixture, &other, &[]);
    assert!(error.contains("Other.ino"), "{error}");
    assert!(error.contains("Blink"), "the folder is named too: {error}");
}

#[test]
fn an_unprovided_header_is_reported_not_refused() {
    let fixture = Fixture::new("");
    let sketch = fixture.sketch("Blink", "#include <NotInstalledHere.h>", false);
    let plan = fixture.plan(&sketch);
    assert_eq!(plan.unresolved, vec!["NotInstalledHere.h".to_string()]);
}

#[test]
fn a_sketch_without_its_own_sources_has_one_unit() {
    let fixture = Fixture::new("");
    let sketch = fixture.sketch("Blink", "", false);
    let plan = fixture.plan(&sketch);
    assert_eq!(
        plan.sketch_units.len(),
        1,
        "{:?}",
        names(&plan.sketch_units)
    );
}

#[test]
fn an_explicit_library_root_is_used() {
    let fixture = Fixture::new("");
    let sketch = fixture.sketch("Blink", "#include <Mine.h>", false);
    let root = NormalizedPath::new(fixture.path()).join("extra-libs");
    let library = root.join("Mine");
    fs::create_dir_all(library.join("src").as_path()).expect("library dir");
    fs::write(
        library.join("src").join("Mine.h").as_path(),
        "#pragma once\n",
    )
    .expect("header");
    let build_dir = fixture.build_dir();
    let plan = plan_build(
        fixture.path(),
        &fixture.resolved(),
        &BuildRequest {
            sketch: sketch.as_path(),
            build_dir: build_dir.as_path(),
            library_roots: std::slice::from_ref(&root),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");
    assert_eq!(plan.libraries, vec!["Mine".to_string()]);
    assert_eq!(plan.unresolved, Vec::<String>::new());
}

#[test]
fn a_missing_sketch_is_refused_with_its_path() {
    let fixture = Fixture::new("");
    let missing = NormalizedPath::new(fixture.path()).join("Ghost/Ghost.ino");
    let error = plan_error(&fixture, &missing, &[]);
    assert!(error.contains("Ghost/Ghost.ino"), "{error}");
}
