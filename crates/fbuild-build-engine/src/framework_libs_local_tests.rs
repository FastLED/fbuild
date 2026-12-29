//! Tests for [`super::select_local_libraries`] — which project `lib/`
//! libraries a build compiles (FastLED/fbuild#1410).
//!
//! Kept apart from `framework_libs_tests.rs` to stay under the workspace
//! 1000-LOC limit.

use super::*;

/// Lay out `lib/<name>/src/<name>.{h,cpp}` with the given `.cpp` body.
fn write_local_lib(project: &Path, name: &str, cpp: &str) {
    let src = project.join("lib").join(name).join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join(format!("{name}.h")), "").unwrap();
    std::fs::write(src.join(format!("{name}.cpp")), cpp).unwrap();
}

fn selected_names(project: &Path, src: &Path, declared: &[String]) -> Vec<String> {
    select_local_libraries(project, src, declared)
        .unwrap()
        .into_iter()
        .map(|library| library.name)
        .collect()
}

/// FastLED/fbuild#1410: the report's shape. `lib/` holds FastLED and a
/// SAMD-only library; the sketch includes only FastLED, so the SAMD library
/// must not be compiled for an Uno.
#[test]
fn local_library_nothing_includes_is_not_selected() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path();
    let src = project.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("main.ino"), "#include <FastLED.h>\n").unwrap();
    write_local_lib(project, "FastLED", "#include \"FastLED.h\"\n");
    write_local_lib(
        project,
        "Adafruit_ZeroDMA",
        "#include <malloc.h>\n#include \"Adafruit_ZeroDMA.h\"\n",
    );

    assert_eq!(selected_names(project, &src, &[]), vec!["FastLED"]);
}

/// A library reached only through another local library's source is part of
/// the link, so it must still be selected.
#[test]
fn local_library_reached_through_another_local_library_is_selected() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path();
    let src = project.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("main.cpp"), "#include <A.h>\n").unwrap();
    write_local_lib(project, "A", "#include <B.h>\n");
    write_local_lib(project, "B", "");
    write_local_lib(project, "C", "");

    assert_eq!(selected_names(project, &src, &[]), vec!["A", "B"]);
}

/// A guard on a compiler-builtin macro is invisible to the scanner. Pruning
/// it would drop a library the compiler includes, so every arm is scanned.
#[test]
fn local_library_behind_builtin_macro_guard_is_selected() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path();
    let src = project.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("main.cpp"),
        "#if defined(__XTENSA__)\n#include <Xtensa.h>\n#endif\n",
    )
    .unwrap();
    write_local_lib(project, "Xtensa", "");

    assert_eq!(selected_names(project, &src, &[]), vec!["Xtensa"]);
}

/// `lib_deps` naming a local library selects it even though no include
/// reaches it — PlatformIO's explicit-dependency escape hatch.
#[test]
fn lib_deps_selects_an_unincluded_local_library() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path();
    let src = project.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("main.cpp"), "int main() {}\n").unwrap();
    write_local_lib(project, "Weak", "");

    assert!(selected_names(project, &src, &[]).is_empty());
    assert_eq!(
        selected_names(project, &src, &["Weak".to_string()]),
        vec!["Weak"]
    );
}

/// Without a `src/`, the project directory is the sketch root. Walking it
/// must not turn every `lib/` source into a seed, or every library is
/// selected again.
#[test]
fn sketch_at_project_root_does_not_seed_from_lib() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path();
    std::fs::write(project.join("sketch.ino"), "#include <Used.h>\n").unwrap();
    write_local_lib(project, "Used", "");
    write_local_lib(project, "Unused", "");

    assert_eq!(selected_names(project, project, &[]), vec!["Used"]);
}

/// An unselected local library is not compiled, so its sources must not
/// select a framework library either ("what compiles is what seeds").
#[test]
fn unselected_local_library_source_cannot_select_framework_library() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let src = project.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("main.cpp"), "int main() {}\n").unwrap();
    write_local_lib(&project, "Unused", "#include <SPI.h>\n");

    let spi = tmp.path().join("framework").join("libraries").join("SPI");
    std::fs::create_dir_all(&spi).unwrap();
    std::fs::write(spi.join("SPI.h"), "").unwrap();
    std::fs::write(spi.join("SPI.cpp"), "").unwrap();
    let libraries = vec![FrameworkLibrary {
        name: "SPI".to_string(),
        dir: spi.clone(),
        include_dirs: vec![spi.clone()],
        source_files: vec![spi.join("SPI.cpp")],
    }];

    let sources =
        resolve_framework_library_sources_active(&libraries, &project, &src, &HashMap::new())
            .unwrap();
    assert!(sources.is_empty(), "{sources:?}");
}

mod local_manifest_selection_tests {
    #[test]
    fn reached_local_library_selection_honors_manifest_filter() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src");
        let library = temp.path().join("lib/Actual/src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&library).unwrap();
        std::fs::write(
            source.join("main.cpp"),
            "#include <Actual.h>\nint main(){return permitted();}\n",
        )
        .unwrap();
        std::fs::write(library.join("Actual.h"), "int permitted();\n").unwrap();
        std::fs::write(
            library.join("permitted.cpp"),
            "int permitted(){return 1;}\n",
        )
        .unwrap();
        std::fs::write(library.join("poison.cpp"), "#error excluded\n").unwrap();
        std::fs::write(
            temp.path().join("lib/Actual/library.json"),
            r#"{"name":"Actual","build":{"srcFilter":"+<*> -<poison.cpp>"}}"#,
        )
        .unwrap();
        let libraries = super::select_local_libraries(temp.path(), &source, &[]).unwrap();
        assert_eq!(libraries.len(), 1);
        assert_eq!(
            libraries[0].source_files,
            vec![library.join("permitted.cpp")]
        );
    }
}

mod local_manifest_error_tests {
    #[test]
    fn local_selection_propagates_invalid_metadata_and_resolves_custom_include_root() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let library = temp.path().join("lib/Actual/code");
        std::fs::create_dir_all(&library).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("main.cpp"), "#include <Actual.h>\n").unwrap();
        std::fs::write(library.join("Actual.h"), "int actual();\n").unwrap();
        std::fs::write(library.join("actual.cpp"), "int actual(){return 1;}\n").unwrap();
        let manifest = temp.path().join("lib/Actual/library.json");
        std::fs::write(&manifest, r#"{"build":{"srcDir":"code"}}"#).unwrap();
        let selected = super::select_local_libraries(temp.path(), &src, &[]).unwrap();
        assert_eq!(selected.len(), 1);
        assert!(selected[0].include_dirs.contains(&library));
        assert_eq!(selected[0].source_files, vec![library.join("actual.cpp")]);
        std::fs::write(&manifest, r#"{"build":{"srcFilter":false}}"#).unwrap();
        assert!(super::select_local_libraries(temp.path(), &src, &[]).is_err());
    }
}

mod manifest_example_search_tests {
    #[test]
    fn project_library_custom_source_root_reaches_dependency_search() {
        let temp = tempfile::tempdir().unwrap();
        let code = temp.path().join("code");
        std::fs::create_dir_all(&code).unwrap();
        std::fs::write(code.join("Actual.h"), "int actual();\n").unwrap();
        std::fs::write(
            temp.path().join("library.json"),
            r#"{"name":"Actual","build":{"srcDir":"code"}}"#,
        )
        .unwrap();
        let search = super::project_search_paths(&[temp.path().to_path_buf()]).unwrap();
        assert!(
            search.contains(&code),
            "example dependency scan must see project library headers: {search:?}"
        );
    }

    #[test]
    fn ldf_selection_cache_key_ignores_body_edits_and_invalidates_on_include_change() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let sketch = src.join("Blink.ino");
        std::fs::write(
            &sketch,
            "#include <FastLED.h>\nvoid setup() {}\nvoid loop() { delay(10); }\n",
        )
        .unwrap();
        let roots = vec![temp.path().to_path_buf(), src.clone()];
        let seeds = vec![sketch.clone()];
        let defines = std::collections::HashMap::new();

        let key1 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);

        // Editing function bodies only must keep the exact same LDF cache key.
        std::fs::write(
            &sketch,
            "#include <FastLED.h>\nvoid setup() { Serial.begin(115200); }\nvoid loop() { delay(42); }\n",
        )
        .unwrap();
        let key2 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);
        assert_eq!(key1, key2);

        // Adding a preprocessor directive must immediately invalidate the cache key.
        std::fs::write(
            &sketch,
            "#include <FastLED.h>\n#include <WiFi.h>\nvoid setup() {}\nvoid loop() {}\n",
        )
        .unwrap();
        let key3 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);
        assert_ne!(key1, key3);

        // Commenting out an #include inside a block comment must invalidate the cache key.
        std::fs::write(
            &sketch,
            "#include <FastLED.h>\n/*\n#include <WiFi.h>\n*/\nvoid setup() {}\nvoid loop() {}\n",
        )
        .unwrap();
        let key4 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);
        assert_ne!(key3, key4);
        assert_eq!(key1, key4);

        // Multiline backslash-continued #define and non-UTF-8 comments must invalidate cleanly.
        let mut raw =
            b"#include <FastLED.h>\n#define FOO \\\n  1\n// caf\xe9\nvoid setup() {}\n".to_vec();
        std::fs::write(&sketch, &raw).unwrap();
        let key5 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);
        raw = b"#include <FastLED.h>\n#define FOO \\\n  2\n// caf\xe9\nvoid setup() {}\n".to_vec();
        std::fs::write(&sketch, &raw).unwrap();
        let key6 = super::ldf_selection_cache_key(&[], &roots, &seeds, &[], &[], &defines, &[]);
        assert_ne!(key5, key6);
    }
}
