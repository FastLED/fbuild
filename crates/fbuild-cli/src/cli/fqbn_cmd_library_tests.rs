//! Tests for `fbuild fqbn --sketch` library discovery (FastLED/fbuild#1298,
//! follow-up 4h).
//!
//! These drive the same real entry points as `fqbn_cmd_tests`: a package tree
//! under a temporary Arduino data dir, a sketchbook `libraries/` beside it, and
//! the text/JSON/compile reports the command prints.

use std::fs;

use fbuild_core::path::NormalizedPath;

use super::tests::{DEMO_PLATFORM_CPP, Fixture, MENU_BOARDS, compile_fixture};
use super::{CompileQuery, FqbnQuery, prepare, resolve_and_render};

/// A sketchbook `libraries/` under the fixture's Arduino data dir, holding one
/// 1.5-format library (`library.properties` + `src/`), as a real install does.
fn wire_library(fixture: &Fixture) -> NormalizedPath {
    let root = fixture.root().join("libraries").join("Wire");
    let src = root.join("src");
    fs::create_dir_all(src.as_path()).expect("library src dir");
    fs::write(
        root.join("library.properties").as_path(),
        "name=Wire\nversion=1.0.0\nincludes=Wire.h\n",
    )
    .expect("library.properties");
    fs::write(src.join("Wire.h").as_path(), "#include <utility/twi.h>\n").expect("Wire.h");
    fs::write(src.join("Wire.cpp").as_path(), "int wire;\n").expect("Wire.cpp");
    fs::create_dir_all(src.join("utility").as_path()).expect("utility dir");
    fs::write(src.join("utility/twi.h").as_path(), "#pragma once\n").expect("twi.h");
    root
}

#[test]
fn library_discovery_names_the_selected_libraries_and_their_sources() {
    let fixture = Fixture::new();
    fixture.package_full(MENU_BOARDS, DEMO_PLATFORM_CPP, "1.2.3");
    let wire = wire_library(&fixture);
    let (_core, sketch) = compile_fixture(&fixture);
    fs::create_dir_all(sketch.join("build").as_path()).expect("build dir");
    let source = sketch.join("Blink.ino");
    fs::write(
        source.as_path(),
        "#include <Wire.h>\nvoid setup() {}\nvoid loop() {}\n",
    )
    .expect("sketch");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let sketch_text = source.display_slash();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: Some(sketch_text.as_str()),
        library_roots: &[],
    };

    let prepared = prepare(&query, None).expect("prepared");
    assert_eq!(prepared.exit, 0, "{}", prepared.text);
    let text = prepared.text;
    assert!(text.contains("library_count=1"), "{text}");
    assert!(text.contains("library.0=Wire"), "{text}");
    assert!(
        text.contains(&format!("library_root.0={}", wire.display_slash())),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "library_source.0.0={}",
            wire.join("src").join("Wire.cpp").display_slash()
        )),
        "{text}"
    );
    // `Wire.h` includes `utility/twi.h`, which is a header of the same library,
    // so it is not a second library and not unresolved.
    assert!(text.contains("unresolved_header_count=0"), "{text}");
}

#[test]
fn library_discovery_is_reported_in_json() {
    let fixture = Fixture::new();
    fixture.package_full(MENU_BOARDS, DEMO_PLATFORM_CPP, "1.2.3");
    let wire = wire_library(&fixture);
    let (_core, sketch) = compile_fixture(&fixture);
    let source = sketch.join("Blink.ino");
    fs::write(
        source.as_path(),
        "#include <Wire.h>\n#include <NotInstalled.h>\nvoid setup() {}\nvoid loop() {}\n",
    )
    .expect("sketch");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let sketch_text = source.display_slash();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: true,
        recipe: None,
        props: &[],
        sketch: Some(sketch_text.as_str()),
        library_roots: &[],
    };

    let text = resolve_and_render(&query).expect("resolution");
    let document: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(document["library_error"].as_str(), None);
    let libraries = document["libraries"]["libraries"]
        .as_array()
        .expect("libraries array");
    assert_eq!(libraries.len(), 1);
    assert_eq!(libraries[0]["name"].as_str(), Some("Wire"));
    assert_eq!(
        libraries[0]["root"].as_str(),
        Some(wire.display_slash().as_str())
    );
    assert_eq!(
        document["libraries"]["unresolved_headers"][0].as_str(),
        Some("NotInstalled.h")
    );
}

#[test]
fn a_sketch_compile_gains_the_discovered_library_include_directories() {
    let fixture = Fixture::new();
    fixture.package_full(MENU_BOARDS, DEMO_PLATFORM_CPP, "1.2.3");
    fixture.gcc_tool("7-2017q4");
    let wire = wire_library(&fixture);
    let (core, sketch) = compile_fixture(&fixture);
    fs::write(core.join("Arduino.h").as_path(), "#pragma once\n").expect("Arduino.h");
    let source = sketch.join("Blink.ino");
    fs::write(
        source.as_path(),
        "#include <Wire.h>\nvoid setup() {}\nvoid loop() {}\n",
    )
    .expect("sketch");
    let object = sketch.join("build").join("Blink.ino.o");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let sketch_text = source.display_slash();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: Some(sketch_text.as_str()),
        library_roots: &[],
    };
    let source_text = source.display_slash();
    let object_text = object.display_slash();
    let plan = CompileQuery {
        source: &source_text,
        object: &object_text,
        includes: &[],
        run: false,
    };

    let prepared = prepare(&query, Some(&plan)).expect("prepared");
    assert_eq!(prepared.exit, 0, "{}", prepared.text);
    let library_src = wire.join("src").display_slash();
    assert!(
        prepared
            .text
            .lines()
            .any(|line| line.starts_with("compile_include.") && line.ends_with(&library_src)),
        "the sketch unit compiles with the library's include directory: {}",
        prepared.text
    );
}

#[test]
fn a_missing_sketch_is_reported_in_band_and_fails_the_request() {
    let fixture = Fixture::new();
    fixture.package_full(MENU_BOARDS, DEMO_PLATFORM_CPP, "1.2.3");
    let data_dir = fixture.path().to_string_lossy().to_string();
    let missing = fixture
        .root()
        .join("sketch")
        .join("Blink")
        .join("Blink.ino");
    let missing_text = missing.display_slash();
    let query = FqbnQuery {
        raw: "Demo:dummy:demo",
        version: Some("1.2.3"),
        data_dir: Some(data_dir.as_str()),
        json: false,
        recipe: None,
        props: &[],
        sketch: Some(missing_text.as_str()),
        library_roots: &[],
    };

    let prepared = prepare(&query, None).expect("a refusal is in-band");
    assert_eq!(prepared.exit, 1, "{}", prepared.text);
    assert!(
        prepared.text.contains("library_error="),
        "{}",
        prepared.text
    );
    // The resolution is still the answer to the query.
    assert!(
        prepared.text.contains("fqbn=Demo:dummy:demo"),
        "{}",
        prepared.text
    );
}
