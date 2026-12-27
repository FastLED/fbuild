//! #2660: ELF/environment discovery on a copied or multi-environment
//! project. Split from `tests.rs` (the LOC gate caps a `.rs` at 1000 lines).

use super::*;

/// FastLED/fbuild#2660 item 2: a copied project's `build_info.json` still names
/// the ORIGINAL tree's `prog_path`. Discovery must never analyse that ELF —
/// the copy's own output tree wins — or the report silently describes a
/// different build.
#[test]
fn discover_elf_ignores_a_prog_path_outside_the_project() {
    let original = tempfile::tempdir().unwrap();
    let copied = tempfile::tempdir().unwrap();
    let original_elf = original.path().join("release").join("firmware.elf");
    std::fs::create_dir_all(original_elf.parent().unwrap()).unwrap();
    std::fs::write(&original_elf, b"\x7fELF").unwrap();

    let own = copied
        .path()
        .join(fbuild_paths::FBUILD_DIR_NAME)
        .join(fbuild_paths::BUILD_DIR_NAME)
        .join("uno")
        .join("release")
        .join("firmware.elf");
    std::fs::create_dir_all(own.parent().unwrap()).unwrap();
    std::fs::write(&own, b"\x7fELF").unwrap();

    let bi = copied.path().join("build_info.json");
    std::fs::write(
        &bi,
        format!(
            r#"{{"uno":{{"prog_path":"{}"}}}}"#,
            fbuild_core::path::NormalizedPath::from(original_elf.as_path()).display_slash()
        ),
    )
    .unwrap();

    assert_eq!(discover_elf_in_project(copied.path()), Some(own));
}

/// #2660 item 3: with several environments built in one directory, the named
/// environment chooses its own ELF instead of the newest one.
#[test]
fn discover_elf_for_environment_picks_that_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let mut built = Vec::new();
    for env in ["uno", "esp32"] {
        let elf = tmp
            .path()
            .join(fbuild_paths::FBUILD_DIR_NAME)
            .join(fbuild_paths::BUILD_DIR_NAME)
            .join(env)
            .join("release")
            .join("firmware.elf");
        std::fs::create_dir_all(elf.parent().unwrap()).unwrap();
        std::fs::write(&elf, b"\x7fELF").unwrap();
        built.push(elf);
    }

    assert_eq!(
        discover_elf_in_project_for_environment(tmp.path(), Some("esp32")),
        Some(built[1].clone())
    );
    assert_eq!(
        discover_elf_in_project_for_environment(tmp.path(), Some("uno")),
        Some(built[0].clone())
    );
    assert!(discover_elf_in_project(tmp.path()).is_some());
}

/// #2660 item 3: `prog_path`s are filtered to the requested environment, in
/// metadata (key) order, and the flat single-environment shape still answers.
#[test]
fn build_info_prog_paths_follow_the_named_environment() {
    let value = serde_json::json!({
        "uno": {"prog_path": "a/firmware.hex"},
        "esp": {"prog_path": "b/firmware.bin"}
    });
    assert_eq!(
        build_info_prog_paths(&value, Some("esp")),
        vec!["b/firmware.bin"]
    );
    assert_eq!(
        build_info_prog_paths(&value, None),
        vec!["b/firmware.bin", "a/firmware.hex"]
    );
    let flat = serde_json::json!({"prog_path": "flat/firmware.bin"});
    assert_eq!(
        build_info_prog_paths(&flat, Some("uno")),
        vec!["flat/firmware.bin"]
    );
}
