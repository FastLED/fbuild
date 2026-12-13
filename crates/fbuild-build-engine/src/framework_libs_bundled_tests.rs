//! Tests for the bundled-library selection used by cores whose `libraries/`
//! ships with the framework (`atmelavr`/`atmelmegaavr`, FastLED/fbuild#2358).
//!
//! Kept in their own sibling module so `framework_libs_tests.rs` stays under
//! the workspace 1000-LOC limit.

use super::*;

/// Build an AVR-shaped bundled library: `library.properties` plus the
/// `src/` layout the Arduino AVR core actually ships.
fn avr_library(root: &Path, name: &str, sources: &[&str]) -> FrameworkLibrary {
    let dir = root.join("libraries").join(name);
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        dir.join("library.properties"),
        format!("name={name}\nversion=1.0\narchitectures=avr\n"),
    )
    .unwrap();
    std::fs::write(src.join(format!("{name}.h")), "").unwrap();
    let source_files = sources
        .iter()
        .map(|relative| {
            let path = src.join(relative);
            std::fs::write(&path, format!("// {name} source {relative}\n")).unwrap();
            path
        })
        .collect::<Vec<_>>();
    FrameworkLibrary {
        name: name.to_string(),
        dir: dir.clone(),
        include_dirs: vec![src.clone()],
        source_files,
    }
}

#[test]
fn bundled_selection_adds_the_reached_library_and_its_sources() {
    // #2358: a sketch that includes <Wire.h> must get Wire's include dir and
    // sources, and must not pull in the unreached HID library.
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("project");
    let src_dir = project_dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(src_dir.join("main.cpp"), "#include <Wire.h>\n").unwrap();

    let framework = tmp.path().join("framework");
    let wire = avr_library(&framework, "Wire", &["Wire.cpp"]);
    let hid = avr_library(&framework, "HID", &["HID.cpp"]);
    let libraries = vec![wire.clone(), hid.clone()];

    let bundled = select_bundled_libraries(
        &libraries,
        &project_dir,
        &src_dir,
        &HashMap::new(),
        &[],
        &[],
    )
    .unwrap();

    assert_eq!(bundled.names, vec!["Wire"]);
    assert_eq!(
        bundled.sources,
        vec![NormalizedPath::from(wire.source_files[0].clone())]
    );
    assert_eq!(
        bundled.include_dirs,
        vec![NormalizedPath::from(wire.include_dirs[0].clone())]
    );
    assert!(
        !bundled
            .sources
            .contains(&NormalizedPath::from(hid.source_files[0].clone())),
        "an unreached bundled library must stay out of the compile set: {bundled:?}"
    );
}

#[test]
fn declared_lib_deps_selects_a_bundled_library_the_scan_cannot_see() {
    // The `lib_deps` escape hatch (#1214) applies to bundled AVR libraries too:
    // a library reached only by name must still be compiled and linked.
    let tmp = tempfile::TempDir::new().unwrap();
    let project_dir = tmp.path().join("project");
    let src_dir = project_dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(src_dir.join("main.cpp"), "void setup() {}\n").unwrap();

    let framework = tmp.path().join("framework");
    let eeprom = avr_library(&framework, "EEPROM", &["EEPROM.cpp"]);

    let bundled = select_bundled_libraries(
        std::slice::from_ref(&eeprom),
        &project_dir,
        &src_dir,
        &HashMap::new(),
        &["EEPROM".to_string()],
        &[],
    )
    .unwrap();

    assert_eq!(bundled.names, vec!["EEPROM"]);
    assert_eq!(
        bundled.sources,
        vec![NormalizedPath::from(eeprom.source_files[0].clone())]
    );
}

#[test]
fn apply_bundled_libraries_folds_the_selection_in_without_duplicating_entries() {
    // The orchestrator owns both vectors already (core/variant sources,
    // toolchain sysroot); folding the selection in twice must be a no-op the
    // second time, or a rebuild would compile the same file twice.
    let tmp = tempfile::TempDir::new().unwrap();
    let framework = tmp.path().join("framework");
    let wire = avr_library(&framework, "Wire", &["Wire.cpp"]);
    let bundled = BundledLibraries {
        names: vec!["Wire".to_string()],
        sources: wire
            .source_files
            .iter()
            .map(|path| NormalizedPath::from(path.clone()))
            .collect(),
        include_dirs: wire
            .include_dirs
            .iter()
            .map(|path| NormalizedPath::from(path.clone()))
            .collect(),
    };

    let core_dir = tmp.path().join("core");
    let mut include_dirs = vec![core_dir.clone()];
    let mut compile_sources = Vec::new();

    assert_eq!(
        apply_bundled_libraries(&bundled, &mut include_dirs, &mut compile_sources),
        1
    );
    assert_eq!(include_dirs, vec![core_dir, wire.include_dirs[0].clone()]);
    assert_eq!(compile_sources, wire.source_files);

    assert_eq!(
        apply_bundled_libraries(&bundled, &mut include_dirs, &mut compile_sources),
        0
    );
    assert_eq!(include_dirs.len(), 2);
    assert_eq!(compile_sources.len(), 1);
    assert!(BundledLibraries::default().is_empty());
}
