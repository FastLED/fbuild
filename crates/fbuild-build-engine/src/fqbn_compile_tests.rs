//! Tests for [`crate::fqbn_compile`] (FastLED/fbuild#1298 follow-up 4b).
//!
//! The `boards.txt` / `platform.txt` excerpts are the real Arduino AVR core
//! 1.8.6 lines, and the core tree mirrors the real one (`wiring.c`, `main.cpp`,
//! a subdirectory, headers that are not sources). Nothing here spawns a
//! compiler: the plan is data, and the one spawn test only proves the failure
//! path through the subprocess funnel.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use super::{RECIPE_CPP, UnitRequest, compile, core_sources, plan_unit, recipe_key_for_source};
use crate::fqbn::{Fqbn, resolve};

/// A temporary Arduino data dir holding the AVR core and its toolchain.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("temp dir");
        let fixture = Self { dir };
        fixture.package("avr", "1.8.6", AVR_BOARDS, AVR_PLATFORM);
        fixture.tool("avr-gcc", "7.3.0-atmel3.6.1-arduino7", "avr-gcc");
        fixture.core_file("wiring.c", "int fbuild_fixture_wiring;\n");
        fixture.core_file("main.cpp", "int main() { return 0; }\n");
        fixture.core_file("api/Print.cpp", "int fbuild_fixture_print;\n");
        fixture.core_file("api/Print.h", "#pragma once\n");
        fixture.core_file("Arduino.h", "#pragma once\n");
        fixture.core_file("avr/interrupt.S", "/* fixture */\n");
        fixture.variant_file("standard/pins_arduino.h", "#pragma once\n");
        fixture
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn package(&self, architecture: &str, version: &str, boards_txt: &str, platform_txt: &str) {
        let root = self.package_root(architecture, version);
        fs::create_dir_all(root.as_path()).expect("package dir");
        fs::write(root.join("boards.txt").as_path(), boards_txt).expect("boards.txt");
        fs::write(root.join("platform.txt").as_path(), platform_txt).expect("platform.txt");
    }

    fn package_root(&self, architecture: &str, version: &str) -> NormalizedPath {
        NormalizedPath::new(self.path())
            .join("packages")
            .join("arduino")
            .join("hardware")
            .join(architecture)
            .join(version)
    }

    fn core_file(&self, relative: &str, contents: &str) {
        let path = self
            .package_root("avr", "1.8.6")
            .join("cores")
            .join("arduino")
            .join(relative);
        if let Some(parent) = path.as_path().parent() {
            fs::create_dir_all(parent).expect("core subdir");
        }
        fs::write(path.as_path(), contents).expect("core file");
    }

    fn variant_file(&self, relative: &str, contents: &str) {
        let path = self
            .package_root("avr", "1.8.6")
            .join("variants")
            .join(relative);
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

    /// A sketch directory beside the data dir, holding one `.cpp`.
    fn sketch_dir(&self) -> NormalizedPath {
        let dir = NormalizedPath::new(self.path()).join("sketch");
        fs::create_dir_all(dir.as_path()).expect("sketch dir");
        fs::write(dir.join("Blink.cpp").as_path(), "int blink;\n").expect("sketch source");
        dir
    }

    fn resolved(&self) -> crate::fqbn::ResolvedFqbn {
        self.resolve_board("uno")
    }

    fn resolve_board(&self, board: &str) -> crate::fqbn::ResolvedFqbn {
        resolve(
            self.path(),
            &Fqbn::parse(&format!("arduino:avr:{board}")).expect("parse"),
            None,
        )
        .expect("resolve")
    }
}

/// `arduino:avr@1.8.6` `boards.txt`: the `uno` record verbatim, plus a second
/// board with no `build.core` for the refusal test.
const AVR_BOARDS: &str = "\
uno.name=Arduino Uno
uno.build.mcu=atmega328p
uno.build.f_cpu=16000000L
uno.build.board=AVR_UNO
uno.build.core=arduino
uno.build.variant=standard
coreless.name=Board Without A Core
coreless.build.mcu=atmega328p
coreless.build.f_cpu=16000000L
coreless.build.board=AVR_CORELESS
coreless.build.variant=standard
brokenvariant.name=Board With A Missing Variant
brokenvariant.build.mcu=atmega328p
brokenvariant.build.f_cpu=16000000L
brokenvariant.build.board=AVR_BROKEN
brokenvariant.build.core=arduino
brokenvariant.build.variant=missing
";

/// `arduino:avr@1.8.6` `platform.txt`, the lines this cell needs, verbatim.
const AVR_PLATFORM: &str = "\
name=Arduino AVR Boards
version=1.8.6
compiler.path={runtime.tools.avr-gcc.path}/bin/
compiler.c.cmd=avr-gcc
compiler.c.flags=-c -g -Os {compiler.warning_flags} -std=gnu11 -ffunction-sections -fdata-sections
compiler.cpp.cmd=avr-g++
compiler.cpp.flags=-c -g -Os {compiler.warning_flags} -std=gnu++11 -fpermissive
compiler.c.extra_flags=
compiler.cpp.extra_flags=
compiler.S.flags=-c -g -x assembler-with-cpp
compiler.warning_flags=-w
build.extra_flags=
recipe.c.o.pattern=\"{compiler.path}{compiler.c.cmd}\" {compiler.c.flags} -mmcu={build.mcu} -DF_CPU={build.f_cpu} -DARDUINO={runtime.ide.version} -DARDUINO_{build.board} -DARDUINO_ARCH_{build.arch} {compiler.c.extra_flags} {build.extra_flags} {includes} \"{source_file}\" -o \"{object_file}\"
recipe.cpp.o.pattern=\"{compiler.path}{compiler.cpp.cmd}\" {compiler.cpp.flags} -mmcu={build.mcu} -DF_CPU={build.f_cpu} -DARDUINO={runtime.ide.version} -DARDUINO_{build.board} -DARDUINO_ARCH_{build.arch} {compiler.cpp.extra_flags} {build.extra_flags} {includes} \"{source_file}\" -o \"{object_file}\"
recipe.S.o.pattern=\"{compiler.path}{compiler.c.cmd}\" {compiler.S.flags} -mmcu={build.mcu} -DF_CPU={build.f_cpu} -DARDUINO={runtime.ide.version} -DARDUINO_ARCH_{build.arch} {includes} \"{source_file}\" -o \"{object_file}\"
";

/// The one property no package can define: the Arduino IDE's version.
fn caller_props() -> HashMap<String, String> {
    let mut props = HashMap::new();
    props.insert("runtime.ide.version".to_string(), "10607".to_string());
    props
}

#[test]
fn maps_each_language_to_its_own_recipe() {
    for (name, expected) in [
        ("wiring.c", "recipe.c.o.pattern"),
        ("main.cpp", "recipe.cpp.o.pattern"),
        ("a.cc", "recipe.cpp.o.pattern"),
        ("a.cxx", "recipe.cpp.o.pattern"),
        ("interrupt.S", "recipe.S.o.pattern"),
    ] {
        assert_eq!(
            recipe_key_for_source(Path::new(name)).expect(name),
            expected,
            "{name}"
        );
    }
}

#[test]
fn refuses_a_sketch_by_naming_the_preprocessing_stage() {
    let error = recipe_key_for_source(Path::new("Blink.ino"))
        .expect_err("a sketch is not a translation unit")
        .to_string();
    assert!(error.contains("preprocessed"), "{error}");
    assert!(error.contains("Arduino.h"), "{error}");
}

#[test]
fn refuses_an_unknown_extension_listing_the_known_ones() {
    let error = recipe_key_for_source(Path::new("Blink.h"))
        .expect_err("a header is not a unit")
        .to_string();
    for extension in [".c", ".cpp", ".S"] {
        assert!(error.contains(extension), "{error}");
    }
    assert!(error.contains("Blink.h"), "{error}");
}

#[test]
fn core_sources_are_recursive_and_sorted() {
    let fixture = Fixture::new();
    let sources: Vec<String> = core_sources(&fixture.resolved())
        .expect("core sources")
        .iter()
        .map(NormalizedPath::display_slash)
        .collect();
    assert_eq!(sources.len(), 4, "{sources:?}");
    // Headers are not sources, and the subdirectory is walked, not skipped.
    assert!(
        sources.iter().all(|path| !path.ends_with(".h")),
        "{sources:?}"
    );
    assert!(
        sources.iter().any(|path| path.ends_with("api/Print.cpp")),
        "{sources:?}"
    );
    assert!(
        sources.iter().any(|path| path.ends_with("avr/interrupt.S")),
        "{sources:?}"
    );
    let mut sorted = sources.clone();
    sorted.sort();
    assert_eq!(sources, sorted, "the list must be deterministic");
}

#[test]
fn the_variant_folder_sources_join_the_core_but_not_its_subdirectories() {
    let fixture = Fixture::new();
    fixture.variant_file("standard/variant.cpp", "int fbuild_fixture_variant;\n");
    fixture.variant_file(
        "standard/nested/ignored.cpp",
        "int fbuild_fixture_ignored;\n",
    );
    let sources: Vec<String> = core_sources(&fixture.resolved())
        .expect("core sources")
        .iter()
        .map(NormalizedPath::display_slash)
        .collect();
    // `variant.cpp` is where a real variant defines its pin tables; without it
    // the archive links clean and the ELF fails on `g_APinDescription`.
    assert!(
        sources
            .iter()
            .any(|path| path.ends_with("variants/standard/variant.cpp")),
        "{sources:?}"
    );
    // Arduino does not descend into a variant's subdirectories, so neither do we.
    assert!(
        !sources
            .iter()
            .any(|path| path.contains("nested/ignored.cpp")),
        "{sources:?}"
    );
    assert_eq!(sources.len(), 5, "{sources:?}");
}

#[test]
fn an_empty_core_library_is_refused() {
    let fixture = Fixture::new();
    let core = fixture
        .package_root("avr", "1.8.6")
        .join("cores")
        .join("arduino");
    fs::remove_dir_all(core.as_path()).expect("remove core");
    fs::create_dir_all(core.as_path()).expect("recreate empty core");
    let error = core_sources(&fixture.resolved())
        .expect_err("no sources")
        .to_string();
    assert!(error.contains("holds no"), "{error}");
}

#[test]
fn a_board_without_build_core_is_refused() {
    let fixture = Fixture::new();
    let error = core_sources(&fixture.resolve_board("coreless"))
        .expect_err("no build.core")
        .to_string();
    assert!(error.contains("build.core"), "{error}");
    assert!(error.contains("coreless"), "{error}");
}

#[test]
fn a_declared_but_missing_variant_is_refused() {
    let fixture = Fixture::new();
    let sketch = fixture.sketch_dir();
    let source = sketch.join("Blink.cpp");
    let object = sketch.join("build/Blink.cpp.o");
    let error = plan_unit(
        fixture.path(),
        &fixture.resolve_board("brokenvariant"),
        &UnitRequest {
            source: source.as_path(),
            object: object.as_path(),
            extra_includes: &[],
            caller_props: &caller_props(),
        },
    )
    .expect_err("variant missing")
    .to_string();
    assert!(error.contains("variants"), "{error}");
    assert!(error.contains("missing"), "{error}");
}

#[test]
fn derives_the_builder_properties_a_recipe_names() {
    let fixture = Fixture::new();
    let sketch = fixture.sketch_dir();
    let source = sketch.join("Blink.cpp");
    let object = NormalizedPath::new(fixture.path())
        .join("build")
        .join("Blink.cpp.o");
    let unit = plan_unit(
        fixture.path(),
        &fixture.resolved(),
        &UnitRequest {
            source: source.as_path(),
            object: object.as_path(),
            extra_includes: &[],
            caller_props: &caller_props(),
        },
    )
    .expect("plan");

    assert_eq!(unit.recipe.key, "recipe.cpp.o.pattern");
    let argv = &unit.recipe.argv;
    // The compiler comes from the package's own toolchain, not the host.
    assert!(
        argv[0].ends_with("tools/avr-gcc/7.3.0-atmel3.6.1-arduino7/bin/avr-g++")
            || argv[0].ends_with("tools\\avr-gcc\\7.3.0-atmel3.6.1-arduino7\\bin\\avr-g++"),
        "{argv:?}"
    );
    // Builder-derived defines, derived from the FQBN and the package tree.
    assert!(argv.contains(&"-DARDUINO_ARCH_AVR".to_string()), "{argv:?}");
    assert!(argv.contains(&"-DARDUINO=10607".to_string()), "{argv:?}");
    // Include order: the core, then the board's variant, then the sketch.
    assert_eq!(unit.include_dirs.len(), 3, "{:?}", unit.include_dirs);
    assert!(
        unit.include_dirs[0]
            .display_slash()
            .ends_with("cores/arduino")
    );
    assert!(
        unit.include_dirs[1]
            .display_slash()
            .ends_with("variants/standard")
    );
    assert_eq!(unit.include_dirs[2].display_slash(), sketch.display_slash());
    for dir in &unit.include_dirs {
        let flag = format!("-I{}", dir.display_slash());
        assert!(argv.contains(&flag), "{flag} missing from {argv:?}");
    }
    // `build.path` is the object's directory, and the file pair is last.
    assert!(argv.contains(&object.display_slash()));
    assert!(
        argv.windows(3).any(|window| window
            == [
                source.display_slash().as_str(),
                "-o",
                object.display_slash().as_str()
            ]),
        "{argv:?}"
    );
}

#[test]
fn an_include_directory_with_a_space_survives_as_one_argument() {
    let fixture = Fixture::new();
    let sketch = fixture.sketch_dir();
    let spaced = sketch.join("a library");
    fs::create_dir_all(spaced.as_path()).expect("spaced dir");
    let object = sketch.join("build/Blink.cpp.o");
    let unit = plan_unit(
        fixture.path(),
        &fixture.resolved(),
        &UnitRequest {
            source: sketch.join("Blink.cpp").as_path(),
            object: object.as_path(),
            extra_includes: std::slice::from_ref(&spaced),
            caller_props: &caller_props(),
        },
    )
    .expect("plan");
    let flag = format!("-I{}", spaced.display_slash());
    assert!(
        unit.recipe.argv.contains(&flag),
        "{} missing from {:?}",
        flag,
        unit.recipe.argv
    );
    assert!(
        !unit.recipe.argv.iter().any(|arg| arg.contains('"')),
        "{:?}",
        unit.recipe.argv
    );
}

#[test]
fn a_caller_property_cannot_shadow_a_derived_one() {
    let fixture = Fixture::new();
    let sketch = fixture.sketch_dir();
    let mut props = caller_props();
    props.insert("build.arch".to_string(), "SAMD".to_string());
    let error = plan_unit(
        fixture.path(),
        &fixture.resolved(),
        &UnitRequest {
            source: sketch.join("Blink.cpp").as_path(),
            object: sketch.join("build/Blink.cpp.o").as_path(),
            extra_includes: &[],
            caller_props: &props,
        },
    )
    .expect_err("collision")
    .to_string();
    assert!(error.contains("build.arch"), "{error}");
    assert!(error.contains("derived"), "{error}");
}

#[test]
fn a_missing_source_or_include_directory_is_refused_by_name() {
    let fixture = Fixture::new();
    let sketch = fixture.sketch_dir();
    let missing = plan_unit(
        fixture.path(),
        &fixture.resolved(),
        &UnitRequest {
            source: sketch.join("Nope.cpp").as_path(),
            object: sketch.join("build/Nope.cpp.o").as_path(),
            extra_includes: &[],
            caller_props: &caller_props(),
        },
    )
    .expect_err("missing source")
    .to_string();
    assert!(missing.contains("Nope.cpp"), "{missing}");

    let absent = NormalizedPath::from("/no/such/include");
    let error = plan_unit(
        fixture.path(),
        &fixture.resolved(),
        &UnitRequest {
            source: sketch.join("Blink.cpp").as_path(),
            object: sketch.join("build/Blink.cpp.o").as_path(),
            extra_includes: &[absent],
            caller_props: &caller_props(),
        },
    )
    .expect_err("missing include dir")
    .to_string();
    assert!(error.contains("include directory"), "{error}");
}

#[test]
fn a_recipe_property_nothing_defines_is_still_refused() {
    let fixture = Fixture::new();
    let sketch = fixture.sketch_dir();
    // `runtime.ide.version` is the caller's; without it the recipe must fail
    // naming the reference rather than substituting an empty `-DARDUINO=`.
    let error = plan_unit(
        fixture.path(),
        &fixture.resolved(),
        &UnitRequest {
            source: sketch.join("Blink.cpp").as_path(),
            object: sketch.join("build/Blink.cpp.o").as_path(),
            extra_includes: &[],
            caller_props: &HashMap::new(),
        },
    )
    .expect_err("unset reference")
    .to_string();
    assert!(error.contains("runtime.ide.version"), "{error}");
}

#[test]
fn compiling_an_unspawnable_command_reports_the_program() {
    let fixture = Fixture::new();
    let sketch = fixture.sketch_dir();
    let unit = plan_unit(
        fixture.path(),
        &fixture.resolved(),
        &UnitRequest {
            source: sketch.join("Blink.cpp").as_path(),
            object: sketch.join("build/Blink.cpp.o").as_path(),
            extra_includes: &[],
            caller_props: &caller_props(),
        },
    )
    .expect("plan");
    // The fixture's "compiler" is a zero-byte file: it cannot be executed on
    // any platform, so this proves the spawn path and its error, not a build.
    assert!(compile(&unit).is_err(), "a zero-byte compiler must not run");
}

/// A sketch directory holding the given `.ino` tabs, beside the data dir.
fn sketch_with_tabs(fixture: &Fixture, tabs: &[(&str, &str)]) -> NormalizedPath {
    let dir = NormalizedPath::new(fixture.path()).join("ino-sketch");
    fs::create_dir_all(dir.as_path()).expect("sketch dir");
    for (name, contents) in tabs {
        fs::write(dir.join(name).as_path(), contents).expect("sketch tab");
    }
    dir
}

#[test]
fn plans_a_sketch_by_preprocessing_it_into_one_translation_unit() {
    let fixture = Fixture::new();
    let sketch = sketch_with_tabs(
        &fixture,
        &[(
            "Blink.ino",
            "void setup() { helper(); }\nvoid loop() {}\nvoid helper() {}\n",
        )],
    );
    let object = NormalizedPath::new(fixture.path())
        .join("build")
        .join("Blink.ino.o");
    let unit = plan_unit(
        fixture.path(),
        &fixture.resolved(),
        &UnitRequest {
            source: sketch.join("Blink.ino").as_path(),
            object: object.as_path(),
            extra_includes: &[],
            caller_props: &caller_props(),
        },
    )
    .expect("a sketch is planned through its preprocessing stage");

    // The compile reads Arduino's generated unit, not the raw sketch.
    assert_eq!(unit.recipe.key, RECIPE_CPP, "{}", unit.recipe.key);
    assert_eq!(
        unit.source
            .as_path()
            .file_name()
            .expect("file name")
            .to_string_lossy(),
        "Blink.ino.cpp"
    );
    assert!(
        unit.source
            .display_slash()
            .ends_with("build/sketch/Blink.ino.cpp"),
        "{}",
        unit.source.display_slash()
    );

    let generated = fs::read_to_string(unit.source.as_path()).expect("generated unit");
    assert!(
        generated.starts_with("#include <Arduino.h>\n"),
        "the core's Arduino.h is the first line: {generated:?}"
    );
    // `helper` is defined after `setup` calls it: only a prototype makes the
    // sketch a valid translation unit, exactly like the Arduino builder.
    assert!(
        generated.contains("void helper();"),
        "prototype block missing: {generated:?}"
    );
    // The sketch's own entry points are not prototyped: the core declares
    // `setup`/`loop` in its own main.cpp, and a prototype here would collide.
    assert!(
        !generated.contains("void setup();"),
        "an Arduino entry point must not be prototyped: {generated:?}"
    );
    assert!(
        generated.contains("#line 1 \""),
        "tab line mapping missing: {generated:?}"
    );

    // `source_file` is the generated unit and `object_file` the caller's path.
    let argv = &unit.recipe.argv;
    assert!(
        argv.windows(3).any(|window| window
            == [
                unit.source.display_slash().as_str(),
                "-o",
                object.display_slash().as_str()
            ]),
        "{argv:?}"
    );
}

#[test]
fn a_sketch_keeps_its_own_directory_on_the_include_path() {
    let fixture = Fixture::new();
    let sketch = sketch_with_tabs(
        &fixture,
        &[("Blink.ino", "void setup() {}\nvoid loop() {}\n")],
    );
    // A quoted include in a tab must resolve next to that tab, not next to the
    // generated file under `build/sketch`.
    fs::write(sketch.join("pins.h").as_path(), "#pragma once\n").expect("sketch header");
    let object = NormalizedPath::new(fixture.path())
        .join("build")
        .join("Blink.ino.o");
    let unit = plan_unit(
        fixture.path(),
        &fixture.resolved(),
        &UnitRequest {
            source: sketch.join("Blink.ino").as_path(),
            object: object.as_path(),
            extra_includes: &[],
            caller_props: &caller_props(),
        },
    )
    .expect("plan");

    let dirs: Vec<String> = unit
        .include_dirs
        .iter()
        .map(NormalizedPath::display_slash)
        .collect();
    assert!(
        dirs.iter().any(|dir| dir == &sketch.display_slash()),
        "{dirs:?}"
    );
    assert!(
        dirs.iter().any(|dir| dir.ends_with("build/sketch")),
        "the generated unit's own directory is an include root: {dirs:?}"
    );
    for dir in &unit.include_dirs {
        let flag = format!("-I{}", dir.display_slash());
        assert!(unit.recipe.argv.contains(&flag), "{flag} missing");
    }
}

#[test]
fn every_tab_is_concatenated_under_its_own_line_map() {
    let fixture = Fixture::new();
    let sketch = sketch_with_tabs(
        &fixture,
        &[
            ("Blink.ino", "void setup() {}\nvoid loop() {}\n"),
            ("Zeta.ino", "int zeta_helper() { return 1; }\n"),
        ],
    );
    let object = NormalizedPath::new(fixture.path())
        .join("build")
        .join("Blink.ino.o");
    let unit = plan_unit(
        fixture.path(),
        &fixture.resolved(),
        &UnitRequest {
            source: sketch.join("Blink.ino").as_path(),
            object: object.as_path(),
            extra_includes: &[],
            caller_props: &caller_props(),
        },
    )
    .expect("plan");

    let generated = fs::read_to_string(unit.source.as_path()).expect("generated unit");
    let primary = generated
        .find("#line 1 \"ino-sketch/Blink.ino\"")
        .expect("primary tab line map");
    let secondary = generated
        .find("#line 1 \"ino-sketch/Zeta.ino\"")
        .expect("secondary tab line map");
    assert!(
        primary < secondary,
        "primary tab comes first: {generated:?}"
    );
    assert!(
        generated.matches("#line 1 \"").count() >= 2,
        "each tab carries its own line map: {generated:?}"
    );
    // A function from any tab is prototyped, so cross-tab calls link.
    assert!(
        generated.contains("int zeta_helper();"),
        "cross-tab prototype missing: {generated:?}"
    );
}

#[test]
fn a_sketch_with_its_own_main_cpp_is_refused_rather_than_double_compiled() {
    let fixture = Fixture::new();
    let sketch = sketch_with_tabs(
        &fixture,
        &[("Blink.ino", "void setup() {}\nvoid loop() {}\n")],
    );
    fs::write(
        sketch.join("main.cpp").as_path(),
        "#include \"Blink.ino\"\n",
    )
    .expect("main.cpp");
    let object = NormalizedPath::new(fixture.path())
        .join("build")
        .join("Blink.ino.o");
    let error = plan_unit(
        fixture.path(),
        &fixture.resolved(),
        &UnitRequest {
            source: sketch.join("Blink.ino").as_path(),
            object: object.as_path(),
            extra_includes: &[],
            caller_props: &caller_props(),
        },
    )
    .expect_err("no generated unit beside a main.cpp")
    .to_string();
    assert!(error.contains("main.cpp"), "{error}");
    assert!(error.contains("Blink.ino"), "{error}");
}
