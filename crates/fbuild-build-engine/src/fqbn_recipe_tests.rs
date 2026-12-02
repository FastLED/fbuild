//! Tests for [`crate::fqbn_recipe`] (FastLED/fbuild#1298).
//!
//! The `platform.txt` / `boards.txt` excerpts are the real Arduino AVR core
//! 1.8.6 lines (`arduino:avr`, installed from
//! `https://downloads.arduino.cc/packages/package_index.json`), not a
//! simplified stand-in: the recipe shape that has to expand is exactly the one
//! the package ships, including the nested `{compiler.warning_flags}` reference
//! and the builder-supplied `{runtime.ide.version}` / `{build.arch}`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use super::{RECIPE_PREFIX, expand_recipe, recipe_keys, split_command};
use crate::fqbn::{Fqbn, resolve};

/// A temporary Arduino data dir holding the AVR core and its two tools.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("temp dir");
        let fixture = Self { dir };
        fixture.package("arduino", "avr", "1.8.6", AVR_BOARDS, AVR_PLATFORM);
        fixture.tool("arduino", "avr-gcc", "7.3.0-atmel3.6.1-arduino7", "avr-gcc");
        fixture.tool("arduino", "avrdude", "6.3.0-arduino17", "avrdude");
        fixture
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn package(
        &self,
        vendor: &str,
        architecture: &str,
        version: &str,
        boards_txt: &str,
        platform_txt: &str,
    ) {
        let root = NormalizedPath::new(self.path())
            .join("packages")
            .join(vendor)
            .join("hardware")
            .join(architecture)
            .join(version);
        fs::create_dir_all(root.as_path()).expect("package dir");
        fs::write(root.join("boards.txt").as_path(), boards_txt).expect("boards.txt");
        fs::write(root.join("platform.txt").as_path(), platform_txt).expect("platform.txt");
    }

    /// An installed tool with one executable, at the canonical
    /// `<data>/packages/<packager>/tools/<name>/<version>` layout.
    fn tool(&self, packager: &str, name: &str, version: &str, binary: &str) {
        let bin = NormalizedPath::new(self.path())
            .join("packages")
            .join(packager)
            .join("tools")
            .join(name)
            .join(version)
            .join("bin");
        fs::create_dir_all(bin.as_path()).expect("tool bin dir");
        fs::write(bin.join(binary).as_path(), "").expect("tool binary");
    }

    fn resolved(&self) -> crate::fqbn::ResolvedFqbn {
        resolve(
            self.path(),
            &Fqbn::parse("arduino:avr:uno").expect("parse"),
            None,
        )
        .expect("resolve")
    }
}

/// `arduino:avr@1.8.6` `boards.txt`, `uno` record, verbatim properties.
const AVR_BOARDS: &str = "\
uno.name=Arduino Uno
uno.upload.tool=avrdude
uno.upload.protocol=arduino
uno.upload.maximum_size=32256
uno.upload.maximum_data_size=2048
uno.upload.speed=115200
uno.build.mcu=atmega328p
uno.build.f_cpu=16000000L
uno.build.board=AVR_UNO
uno.build.core=arduino
uno.build.variant=standard
";

/// `arduino:avr@1.8.6` `platform.txt`, the lines this cell needs, verbatim.
const AVR_PLATFORM: &str = "\
name=Arduino AVR Boards
version=1.8.6
compiler.path={runtime.tools.avr-gcc.path}/bin/
compiler.c.cmd=avr-gcc
compiler.c.flags=-c -g -Os {compiler.warning_flags} -std=gnu11 -ffunction-sections -fdata-sections -MMD -flto -fno-fat-lto-objects
compiler.c.extra_flags=
compiler.warning_flags=-w
build.extra_flags=
compiler.elf2hex.cmd=avr-objcopy
compiler.elf2hex.flags=-O ihex -R .eeprom
compiler.elf2hex.extra_flags=
recipe.c.o.pattern=\"{compiler.path}{compiler.c.cmd}\" {compiler.c.flags} -mmcu={build.mcu} -DF_CPU={build.f_cpu} -DARDUINO={runtime.ide.version} -DARDUINO_{build.board} -DARDUINO_ARCH_{build.arch} {compiler.c.extra_flags} {build.extra_flags} {includes} \"{source_file}\" -o \"{object_file}\"
recipe.objcopy.hex.pattern=\"{compiler.path}{compiler.elf2hex.cmd}\" {compiler.elf2hex.flags} {compiler.elf2hex.extra_flags} \"{build.path}/{build.project_name}.elf\" \"{build.path}/{build.project_name}.hex\"
";

/// The values only a build knows, spelled the way the Arduino builder passes
/// them. `build.arch` and `runtime.ide.version` are derived by Arduino; fbuild
/// demands them from the caller instead of inventing them.
fn builder_props() -> HashMap<String, String> {
    let mut props = HashMap::new();
    props.insert("build.arch".to_string(), "AVR".to_string());
    props.insert("runtime.ide.version".to_string(), "10607".to_string());
    props.insert(
        "includes".to_string(),
        "-I/home/niteris/AppData/Local/Arduino/libraries/FastLED/src".to_string(),
    );
    props.insert("source_file".to_string(), "/w/Blink.c".to_string());
    props.insert("object_file".to_string(), "/w/build/Blink.c.o".to_string());
    props.insert("build.path".to_string(), "/w/build".to_string());
    props.insert("build.project_name".to_string(), "Blink.ino".to_string());
    props
}

#[test]
fn expands_the_arduino_avr_compile_recipe_into_argv() {
    let fixture = Fixture::new();
    let recipe = expand_recipe(
        fixture.path(),
        &fixture.resolved(),
        "recipe.c.o.pattern",
        &builder_props(),
    )
    .expect("expand");

    let tool = NormalizedPath::new(fixture.path())
        .join("packages")
        .join("arduino")
        .join("tools")
        .join("avr-gcc")
        .join("7.3.0-atmel3.6.1-arduino7")
        .join("bin")
        .join("avr-gcc");
    assert_eq!(recipe.program(), Some(tool.display_slash().as_str()));
    assert_eq!(recipe.tools.len(), 1, "one tool: {:?}", recipe.tools);
    assert_eq!(
        recipe.tools[0].label(),
        "arduino:avr-gcc@7.3.0-atmel3.6.1-arduino7"
    );

    // The nested `{compiler.warning_flags}` reference had to expand too.
    assert!(recipe.argv.contains(&"-w".to_string()), "{:?}", recipe.argv);
    assert!(recipe.argv.contains(&"-mmcu=atmega328p".to_string()));
    assert!(recipe.argv.contains(&"-DF_CPU=16000000L".to_string()));
    assert!(recipe.argv.contains(&"-DARDUINO_ARCH_AVR".to_string()));
    assert!(recipe.argv.contains(&"-DARDUINO_AVR_UNO".to_string()));
    assert!(recipe.argv.contains(&"-DARDUINO=10607".to_string()));
    // Quoting is the only grouping: an empty `{compiler.c.extra_flags}` must
    // contribute no argument at all, and the trailing pair is source/object.
    assert!(
        !recipe.argv.iter().any(|arg| arg.is_empty()),
        "{:?}",
        recipe.argv
    );
    assert!(
        recipe
            .argv
            .contains(&"-I/home/niteris/AppData/Local/Arduino/libraries/FastLED/src".to_string())
    );
    assert_eq!(
        recipe.argv[recipe.argv.len() - 3..].to_vec(),
        vec![
            "/w/Blink.c".to_string(),
            "-o".to_string(),
            "/w/build/Blink.c.o".to_string()
        ]
    );
    // Nothing quoted leaked its quotes into the argument.
    assert!(
        !recipe.argv.iter().any(|arg| arg.contains('"')),
        "{:?}",
        recipe.argv
    );
}

#[test]
fn expands_a_recipe_whose_values_are_builder_paths() {
    let fixture = Fixture::new();
    let recipe = expand_recipe(
        fixture.path(),
        &fixture.resolved(),
        "recipe.objcopy.hex.pattern",
        &builder_props(),
    )
    .expect("expand");
    assert!(
        recipe
            .program()
            .is_some_and(|program| program.ends_with("avr-objcopy"))
    );
    assert_eq!(
        recipe.argv[recipe.argv.len() - 2..].to_vec(),
        vec![
            "/w/build/Blink.ino.elf".to_string(),
            "/w/build/Blink.ino.hex".to_string()
        ]
    );
    assert!(recipe.argv.contains(&"-O".to_string()));
    assert!(recipe.argv.contains(&"ihex".to_string()));
}

#[test]
fn names_the_reference_no_file_defines() {
    let fixture = Fixture::new();
    let mut props = builder_props();
    props.remove("build.arch");
    let error = expand_recipe(
        fixture.path(),
        &fixture.resolved(),
        "recipe.c.o.pattern",
        &props,
    )
    .expect_err("unset reference");
    let message = error.to_string();
    assert!(message.contains("build.arch"), "message: {message}");
    assert!(message.contains("recipe.c.o.pattern"), "message: {message}");
    assert!(
        message.contains("does not substitute"),
        "message: {message}"
    );
}

#[test]
fn refuses_a_builder_property_that_shadows_the_package() {
    let fixture = Fixture::new();
    let mut props = builder_props();
    props.insert("build.mcu".to_string(), "atmega168".to_string());
    let error = expand_recipe(
        fixture.path(),
        &fixture.resolved(),
        "recipe.c.o.pattern",
        &props,
    )
    .expect_err("collision");
    let message = error.to_string();
    assert!(
        message.contains("build.mcu=atmega168"),
        "message: {message}"
    );
    assert!(message.contains("boards.txt"), "message: {message}");
}

#[test]
fn names_the_declared_recipes_when_the_key_is_not_one() {
    let fixture = Fixture::new();
    let error = expand_recipe(
        fixture.path(),
        &fixture.resolved(),
        "compile",
        &builder_props(),
    )
    .expect_err("not a recipe");
    let message = error.to_string();
    assert!(message.contains("not a build recipe"), "message: {message}");
    assert!(message.contains("recipe.c.o.pattern"), "message: {message}");

    let error = expand_recipe(
        fixture.path(),
        &fixture.resolved(),
        "recipe.cpp.o.pattern",
        &builder_props(),
    )
    .expect_err("declared nowhere");
    let message = error.to_string();
    assert!(
        message.contains("declares no `recipe.cpp.o.pattern`"),
        "message: {message}"
    );
    assert!(message.contains("recipe.c.o.pattern"), "message: {message}");
}

#[test]
fn lists_recipe_keys_sorted() {
    let fixture = Fixture::new();
    let keys = recipe_keys(&fixture.resolved());
    assert_eq!(
        keys,
        vec![
            "recipe.c.o.pattern".to_string(),
            "recipe.objcopy.hex.pattern".to_string()
        ]
    );
    assert!(keys.iter().all(|key| key.starts_with(RECIPE_PREFIX)));
}

#[test]
fn keeps_a_windows_path_backslash_literal() {
    // Arduino quotes only with `"`; a backslash is an ordinary character, or
    // every `-IC:\Arduino\libraries` argument would be mangled.
    let argv = split_command(r#"-IC:\Arduino\libraries "C:\A B\x.c""#).expect("split");
    assert_eq!(
        argv,
        vec![
            r"-IC:\Arduino\libraries".to_string(),
            r"C:\A B\x.c".to_string()
        ]
    );
}

#[test]
fn keeps_an_empty_quoted_argument_and_refuses_an_unterminated_quote() {
    assert_eq!(
        split_command(r#"gcc "" x"#).expect("split"),
        vec!["gcc".to_string(), String::new(), "x".to_string()]
    );
    let error = split_command(r#"gcc "unclosed"#).expect_err("unterminated");
    assert!(error.contains("never closed"), "error: {error}");
}
