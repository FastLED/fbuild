//! Tests for [`crate::fqbn_libraries`] (FastLED/fbuild#1298, follow-up 4h).
//!
//! The trees are the real shapes: `arduino:avr@1.8.6` ships `Wire` and
//! `SoftwareSerial` as 1.0-format libraries (sources at the root, a `utility/`
//! directory, sources under `examples/` that the builder must not compile), and
//! a user library in the sketchbook arrives in the 1.5 format (`library.properties`
//! plus `src/`). Nothing here spawns a compiler: discovery is data.

use std::fs;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use tempfile::TempDir;

use super::{DiscoveryRequest, plan, plan_for_sketch, sketch_files};
use crate::fqbn::{Fqbn, resolve};

/// A temporary tree with a writable root.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: TempDir::new().expect("temp dir"),
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn root(&self) -> NormalizedPath {
        NormalizedPath::new(self.path())
    }

    /// Write `relative` under the fixture root, creating parents.
    fn file(&self, relative: &str, contents: &str) -> NormalizedPath {
        let path = self.root().join(relative);
        if let Some(parent) = path.as_path().parent() {
            fs::create_dir_all(parent).expect("parent dir");
        }
        fs::write(path.as_path(), contents).expect("fixture file");
        path
    }

    /// A 1.5-format library: `library.properties` with the declared headers,
    /// sources below `src/`.
    fn library_15(&self, root: &str, name: &str, includes: &[&str]) -> NormalizedPath {
        let dir = self.root().join(root).join(name);
        let properties = format!(
            "name={name}\nversion=1.0.0\nincludes={}\n",
            includes.join(",")
        );
        self.file(&format!("{root}/{name}/library.properties"), &properties);
        dir
    }

    fn resolved(&self) -> crate::fqbn::ResolvedFqbn {
        resolve(
            self.data_dir().as_path(),
            &Fqbn::parse("arduino:avr:uno").expect("parse"),
            None,
        )
        .expect("resolve")
    }

    fn data_dir(&self) -> NormalizedPath {
        self.root().join("data")
    }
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
";

/// A resolved FQBN whose package has a core and a variant.
fn package_fixture() -> Fixture {
    let fixture = Fixture::new();
    let package = fixture
        .root()
        .join("data")
        .join("packages")
        .join("arduino")
        .join("hardware")
        .join("avr")
        .join("1.8.6");
    fs::create_dir_all(package.as_path()).expect("package dir");
    fs::write(package.join("boards.txt").as_path(), AVR_BOARDS).expect("boards.txt");
    fs::write(package.join("platform.txt").as_path(), AVR_PLATFORM).expect("platform.txt");
    fixture.file(
        "data/packages/arduino/hardware/avr/1.8.6/cores/arduino/Arduino.h",
        "#pragma once\n",
    );
    fixture.file(
        "data/packages/arduino/hardware/avr/1.8.6/cores/arduino/wiring.c",
        "int wiring;\n",
    );
    fixture.file(
        "data/packages/arduino/hardware/avr/1.8.6/variants/standard/pins_arduino.h",
        "#pragma once\n",
    );
    fixture
}

fn core_dirs(fixture: &Fixture) -> Vec<NormalizedPath> {
    let package = fixture
        .root()
        .join("data")
        .join("packages")
        .join("arduino")
        .join("hardware")
        .join("avr")
        .join("1.8.6");
    vec![
        package.join("cores").join("arduino"),
        package.join("variants").join("standard"),
    ]
}

fn names(selection: &super::LibrarySelection) -> Vec<String> {
    selection
        .libraries
        .iter()
        .map(|library| library.name.clone())
        .collect()
}

fn relative(paths: Vec<NormalizedPath>, base: &NormalizedPath) -> Vec<String> {
    let mut out: Vec<String> = paths
        .iter()
        .map(|path| {
            path.relative_to(base)
                .map(|relative| relative.display_slash())
                .unwrap_or_else(|| path.display_slash())
        })
        .collect();
    out.sort();
    out
}

#[test]
fn a_declared_header_selects_a_1_5_library_and_its_src_sources() {
    let fixture = Fixture::new();
    let root = fixture.root().join("libraries");
    fixture.library_15("libraries", "FastLED", &["FastLED.h"]);
    fixture.file(
        "libraries/FastLED/src/FastLED.h",
        "#include \"platforms/avr/clockless.h\"\n",
    );
    fixture.file("libraries/FastLED/src/FastLED.cpp", "int fastled;\n");
    fixture.file(
        "libraries/FastLED/src/platforms/avr/clockless.cpp",
        "int clockless;\n",
    );
    fixture.file(
        "libraries/FastLED/src/platforms/avr/clockless.h",
        "#pragma once\n",
    );
    let sketch = fixture.file("sketch/Blink/Blink.ino", "#include <FastLED.h>\n");

    let selection = plan(&DiscoveryRequest {
        roots: std::slice::from_ref(&root),
        entry_files: std::slice::from_ref(&sketch),
        core_dirs: &[],
    })
    .expect("discovery");

    assert_eq!(names(&selection), ["FastLED"]);
    let library = &selection.libraries[0];
    assert_eq!(library.include_dirs, [root.join("FastLED").join("src")]);
    assert_eq!(
        relative(library.sources.clone(), &root.join("FastLED")),
        ["src/FastLED.cpp", "src/platforms/avr/clockless.cpp"]
    );
    assert!(!library.is_header_only());
    assert!(
        selection.unresolved.is_empty(),
        "{:?}",
        selection.unresolved
    );
}

#[test]
fn a_namesake_header_selects_a_1_0_library_skipping_examples_and_adding_utility() {
    let fixture = Fixture::new();
    let root = fixture.root().join("libraries");
    fixture.file(
        "libraries/SoftwareSerial/SoftwareSerial.h",
        "#pragma once\n",
    );
    fixture.file(
        "libraries/SoftwareSerial/SoftwareSerial.cpp",
        "int serial;\n",
    );
    fixture.file("libraries/SoftwareSerial/utility/twi.c", "int twi;\n");
    fixture.file(
        "libraries/SoftwareSerial/examples/loopback/loopback.ino",
        "void setup() {}\n",
    );
    fixture.file(
        "libraries/SoftwareSerial/examples/loopback/extra.cpp",
        "int extra;\n",
    );
    let sketch = fixture.file("sketch/Blink/Blink.ino", "#include <SoftwareSerial.h>\n");

    let selection = plan(&DiscoveryRequest {
        roots: std::slice::from_ref(&root),
        entry_files: std::slice::from_ref(&sketch),
        core_dirs: &[],
    })
    .expect("discovery");

    assert_eq!(names(&selection), ["SoftwareSerial"]);
    let library = &selection.libraries[0];
    // Root first, then `utility/`: `pins_arduino.h`-style private headers live
    // there and the library sources include them by bare name.
    assert_eq!(
        library.include_dirs,
        [
            root.join("SoftwareSerial"),
            root.join("SoftwareSerial").join("utility")
        ]
    );
    assert_eq!(
        relative(library.sources.clone(), &root.join("SoftwareSerial")),
        ["SoftwareSerial.cpp", "utility/twi.c"]
    );
}

#[test]
fn core_headers_are_not_library_headers_and_unknown_headers_are_reported() {
    let fixture = package_fixture();
    let root = fixture.root().join("libraries");
    let sketch = fixture.file(
        "sketch/Blink/Blink.ino",
        "#include <Arduino.h>\n#include \"pins_arduino.h\"\n#include <stdint.h>\n#include <NotInstalled.h>\n",
    );

    let selection = plan(&DiscoveryRequest {
        roots: std::slice::from_ref(&root),
        entry_files: std::slice::from_ref(&sketch),
        core_dirs: &core_dirs(&fixture),
    })
    .expect("discovery");

    assert!(selection.libraries.is_empty());
    // Only the headers nothing provides: the core's own and the toolchain's
    // are the compiler's business, not a library's.
    assert_eq!(
        selection.unresolved,
        ["NotInstalled.h".to_string(), "stdint.h".to_string()]
    );
}

#[test]
fn a_library_header_selecting_another_library_selects_both() {
    let fixture = Fixture::new();
    let root = fixture.root().join("libraries");
    fixture.library_15("libraries", "Outer", &["Outer.h"]);
    fixture.file("libraries/Outer/src/Outer.h", "#include <Inner.h>\n");
    fixture.library_15("libraries", "Inner", &["Inner.h"]);
    fixture.file("libraries/Inner/src/Inner.h", "#pragma once\n");
    fixture.file("libraries/Inner/src/Inner.cpp", "int inner;\n");
    let sketch = fixture.file("sketch/Blink/Blink.ino", "#include <Outer.h>\n");

    let selection = plan(&DiscoveryRequest {
        roots: std::slice::from_ref(&root),
        entry_files: std::slice::from_ref(&sketch),
        core_dirs: &[],
    })
    .expect("discovery");

    assert_eq!(names(&selection), ["Inner", "Outer"]);
    assert!(
        selection.unresolved.is_empty(),
        "{:?}",
        selection.unresolved
    );
}

#[test]
fn two_libraries_in_one_root_claiming_a_header_are_refused_by_name() {
    let fixture = Fixture::new();
    let root = fixture.root().join("libraries");
    fixture.library_15("libraries", "First", &["Shared.h"]);
    fixture.file("libraries/First/src/Shared.h", "#pragma once\n");
    fixture.library_15("libraries", "Second", &["Shared.h"]);
    fixture.file("libraries/Second/src/Shared.h", "#pragma once\n");
    let sketch = fixture.file("sketch/Blink/Blink.ino", "#include <Shared.h>\n");

    let error = plan(&DiscoveryRequest {
        roots: std::slice::from_ref(&root),
        entry_files: std::slice::from_ref(&sketch),
        core_dirs: &[],
    })
    .expect_err("ambiguous");

    let message = error.to_string();
    assert!(message.contains("Shared.h"), "{message}");
    assert!(message.contains("First"), "{message}");
    assert!(message.contains("Second"), "{message}");
}

#[test]
fn an_earlier_root_shadows_a_later_one_like_arduinos_include_order() {
    let fixture = Fixture::new();
    let bundled = fixture.root().join("bundled");
    let user = fixture.root().join("user");
    fixture.library_15("bundled", "Wire", &["Wire.h"]);
    fixture.file("bundled/Wire/src/Wire.h", "#pragma once\n");
    fixture.file("bundled/Wire/src/Wire.cpp", "int bundled_wire;\n");
    fixture.library_15("user", "Wire", &["Wire.h"]);
    fixture.file("user/Wire/src/Wire.h", "#pragma once\n");
    fixture.file("user/Wire/src/Wire.cpp", "int user_wire;\n");
    let sketch = fixture.file("sketch/Blink/Blink.ino", "#include <Wire.h>\n");

    let selection = plan(&DiscoveryRequest {
        roots: &[bundled.clone(), user],
        entry_files: std::slice::from_ref(&sketch),
        core_dirs: &[],
    })
    .expect("discovery");

    assert_eq!(names(&selection), ["Wire"]);
    assert_eq!(selection.libraries[0].root, bundled.join("Wire"));
}

#[test]
fn a_header_only_library_has_no_sources() {
    let fixture = Fixture::new();
    let root = fixture.root().join("libraries");
    fixture.library_15("libraries", "OnlyHeaders", &["OnlyHeaders.h"]);
    fixture.file("libraries/OnlyHeaders/src/OnlyHeaders.h", "#pragma once\n");
    let sketch = fixture.file("sketch/Blink/Blink.ino", "#include <OnlyHeaders.h>\n");

    let selection = plan(&DiscoveryRequest {
        roots: std::slice::from_ref(&root),
        entry_files: std::slice::from_ref(&sketch),
        core_dirs: &[],
    })
    .expect("discovery");

    assert!(selection.libraries[0].is_header_only());
    assert!(selection.sources().is_empty());
}

#[test]
fn include_parsing_reads_angle_and_quoted_forms_and_ignores_the_rest() {
    let fixture = Fixture::new();
    let file = fixture.file(
        "sketch/x.h",
        "#  include <Spaced.h>\n#include \"Quoted.h\" // trailing\n//#include <Commented.h>\n#include <>\n#include </absolute.h>\n#include_next <Next.h>\n",
    );
    assert_eq!(
        super::includes_of(file.as_path()),
        ["Spaced.h".to_string(), "Quoted.h".to_string()]
    );
}

#[test]
fn plan_for_sketch_searches_the_package_then_the_data_dir_then_extra_roots() {
    let fixture = package_fixture();
    // Bundled with the package (the real `arduino:avr@1.8.6` layout).
    fixture.file(
        "data/packages/arduino/hardware/avr/1.8.6/libraries/Wire/src/Wire.h",
        "#pragma once\n",
    );
    fixture.file(
        "data/packages/arduino/hardware/avr/1.8.6/libraries/Wire/src/Wire.cpp",
        "int wire;\n",
    );
    // Installed into the sketchbook.
    fixture.library_15("data/libraries", "Solar", &["Solar.h"]);
    fixture.file("data/libraries/Solar/src/Solar.h", "#pragma once\n");
    fixture.file("data/libraries/Solar/src/Solar.cpp", "int solar;\n");
    // Supplied by the caller.
    fixture.library_15("extra", "Extra", &["Extra.h"]);
    fixture.file("extra/Extra/src/Extra.cpp", "int extra;\n");
    let sketch = fixture.file(
        "sketch/Blink/Blink.ino",
        "#include <Wire.h>\n#include <Solar.h>\n#include <Extra.h>\n",
    );

    let selection = plan_for_sketch(
        fixture.data_dir().as_path(),
        &fixture.resolved(),
        sketch.as_path(),
        &[fixture.root().join("extra")],
    )
    .expect("discovery");

    assert_eq!(names(&selection), ["Extra", "Solar", "Wire"]);
    assert_eq!(selection.sources().len(), 3);
}

#[test]
fn plan_for_sketch_refuses_a_missing_sketch_and_a_missing_extra_root() {
    let fixture = package_fixture();
    let resolved = fixture.resolved();
    let missing = fixture.root().join("sketch/Blink/Blink.ino");
    let error = plan_for_sketch(
        fixture.data_dir().as_path(),
        &resolved,
        missing.as_path(),
        &[],
    )
    .expect_err("missing sketch");
    assert!(error.to_string().contains("does not exist"), "{error}");

    let sketch = fixture.file("sketch/Blink/Blink.ino", "#include <Arduino.h>\n");
    let error = plan_for_sketch(
        fixture.data_dir().as_path(),
        &resolved,
        sketch.as_path(),
        &[fixture.root().join("absent")],
    )
    .expect_err("missing root");
    assert!(error.to_string().contains("does not exist"), "{error}");
}

#[test]
fn sketch_files_include_tabs_headers_and_src_but_not_the_data_directory() {
    let fixture = Fixture::new();
    fixture.file("sketch/Blink/Blink.ino", "void setup() {}\n");
    fixture.file("sketch/Blink/helper.h", "#pragma once\n");
    fixture.file("sketch/Blink/src/impl.cpp", "int impl;\n");
    fixture.file("sketch/Blink/data/index.html", "<html></html>\n");
    fixture.file("sketch/Blink/notes.txt", "notes\n");
    let dir = fixture.root().join("sketch").join("Blink");

    let files = sketch_files(&dir).expect("sketch files");
    let mut names: Vec<String> = files
        .iter()
        .map(|path| {
            path.relative_to(&dir)
                .map(|relative| relative.display_slash())
                .unwrap_or_default()
        })
        .collect();
    names.sort();
    assert_eq!(names, ["Blink.ino", "helper.h", "src/impl.cpp"]);
}

#[test]
fn a_library_header_naming_an_unreachable_platform_header_is_not_reported() {
    let fixture = Fixture::new();
    let root = fixture.root().join("libraries");
    fixture.library_15("libraries", "Portable", &["Portable.h"]);
    // The shape a real vendor library has: one header naming every platform's
    // headers behind `#ifdef`, none of which is installed for this board.
    fixture.file(
        "libraries/Portable/src/Portable.h",
        "#ifdef ESP32\n#include <esp_system.h>\n#elif defined(ARDUINO_ARCH_AVR)\n#include <avr/pgmspace.h>\n#endif\n",
    );
    let sketch = fixture.file("sketch/Blink/Blink.ino", "#include <Portable.h>\n");

    let selection = plan(&DiscoveryRequest {
        roots: std::slice::from_ref(&root),
        entry_files: std::slice::from_ref(&sketch),
        core_dirs: &[],
    })
    .expect("discovery");

    assert_eq!(names(&selection), ["Portable"]);
    assert!(
        selection.unresolved.is_empty(),
        "a library's guarded platform includes are the preprocessor's business: {:?}",
        selection.unresolved
    );
}
