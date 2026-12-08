//! Tests for `crate::compiler`. Lives next to `compiler.rs` and is wired in
//! via `#[cfg(test)] #[path = "compiler_tests.rs"] mod tests;` so the
//! production module stays under the workspace's 1000-LOC-per-file limit.

use super::*;

/// Regression for #282. `compile_source` promotes `output` to absolute
/// before computing `compile_cwd`. This test exercises the post-fix
/// invariant: when the downstream zccache helpers
/// (`compile_cwd_from_output` + `path_arg_for_compile_cwd`) are fed an
/// absolute output under a `.fbuild` workspace, `cwd.join(arg_for_o)` must
/// resolve to that same absolute output. The pre-fix bug was that
/// `compile_cwd_from_output` canonicalized the workspace to absolute while
/// `path_arg_for_compile_cwd` short-circuited on relative paths and emitted
/// the raw relative string — so gcc received absolute `cwd` + relative `-o`,
/// resolving to a doubled path whose parent directory (`core/`) was never
/// created.
#[tokio::test]
async fn compile_path_contract_pairs_cwd_and_output_arg_for_282() {
    use crate::zccache::{compile_cwd_from_output, path_arg_for_compile_cwd};
    let tmp = tempfile::tempdir().unwrap();
    // Normalize the tempdir to the same form `compile_cwd_from_output` will
    // produce, so the final equality assertion compares like for like.
    // - macOS: `tempfile::tempdir()` returns `/var/folders/...` but
    //   `canonicalize` resolves the symlink to `/private/var/folders/...`,
    //   which is what the helper returns.
    // - Windows: `canonicalize` adds the `\\?\` extended-length prefix, but
    //   `compile_cwd_from_output` runs the result through `strip_unc_prefix`.
    //   Strip the prefix here too so both sides stay on the plain `C:\...`
    //   form.
    let tmp_canon = fbuild_core::path::canonicalize_existing(tmp.path())
        .await
        .unwrap()
        .into_path_buf();
    // Workspace shape mirrors CI: <project>/.fbuild/build/<env>/quick/core
    let workspace = tmp_canon.join("proj_for_282");
    let core = workspace
        .join(fbuild_paths::FBUILD_DIR_NAME)
        .join(fbuild_paths::BUILD_DIR_NAME)
        .join("x")
        .join("quick")
        .join("core");
    std::fs::create_dir_all(&core).unwrap();
    let abs_output = core.join("HWCDC_57cf.cpp.o");

    let cwd = compile_cwd_from_output(&abs_output)
        .expect("compile_cwd_from_output should locate the workspace");
    let arg = path_arg_for_compile_cwd(&abs_output, &cwd);

    // Contract: gcc's effective output (cwd joined with the `-o` arg) points
    // at the same file as the absolute output.
    let resolved = cwd.join(std::path::Path::new(&arg));
    assert_eq!(
        absolute_from_cwd(&resolved),
        absolute_from_cwd(&abs_output),
        "cwd.join(out_arg) must resolve to the absolute output"
    );
}

#[test]
fn absolute_from_cwd_is_identity_on_absolute_paths() {
    let p = if fbuild_core::platform::host::is_windows() {
        std::path::PathBuf::from(r"C:\some\absolute\path")
    } else {
        std::path::PathBuf::from("/some/absolute/path")
    };
    assert_eq!(absolute_from_cwd(&p), p);
}

#[test]
fn absolute_from_cwd_promotes_relative_paths() {
    let rel = std::path::Path::new("some/rel/path");
    let abs = absolute_from_cwd(rel);
    assert!(abs.is_absolute());
    assert!(abs.ends_with(rel));
}

#[test]
fn test_build_define_flags() {
    let base = CompilerBase {
        mcu: "atmega328p".to_string(),
        f_cpu: "16000000L".to_string(),
        defines: {
            let mut d = HashMap::new();
            d.insert("PLATFORMIO".to_string(), "1".to_string());
            d.insert("F_CPU".to_string(), "16000000L".to_string());
            d
        },
        include_dirs: Vec::new(),
        verbose: false,
    };
    let flags = base.build_define_flags();
    assert!(flags.contains(&"-DPLATFORMIO".to_string()));
    assert!(flags.contains(&"-DF_CPU=16000000L".to_string()));
}

#[test]
fn test_build_include_flags() {
    let base = CompilerBase {
        mcu: String::new(),
        f_cpu: String::new(),
        defines: HashMap::new(),
        include_dirs: vec![
            PathBuf::from("/usr/include"),
            PathBuf::from("/opt/avr/include"),
        ],
        verbose: false,
    };
    let flags = base.build_include_flags();
    assert_eq!(flags.len(), 2);
    assert!(flags[0].starts_with("-I"));
}

#[test]
fn test_needs_rebuild_missing_object() {
    let tmp = tempfile::TempDir::new().unwrap();
    let src = tmp.path().join("test.c");
    std::fs::write(&src, "int main() {}").unwrap();
    let obj = tmp.path().join("test.o");
    assert!(CompilerBase::needs_rebuild(&src, &obj));
}

#[test]
fn test_object_path() {
    let path = CompilerBase::object_path(Path::new("main.cpp"), Path::new("/build"));
    assert_eq!(path.parent(), Some(Path::new("/build")));
    assert!(
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .starts_with("main_")
    );
    assert_eq!(path.extension().unwrap(), "o");
}

#[test]
fn test_object_path_is_unique_per_source_path() {
    let p1 = CompilerBase::object_path(Path::new("/src/a/main.cpp"), Path::new("/build"));
    let p2 = CompilerBase::object_path(Path::new("/src/b/main.cpp"), Path::new("/build"));
    assert_ne!(p1, p2);
}

#[test]
fn test_object_path_preserves_source_extension_before_o() {
    let cpp = CompilerBase::object_path(Path::new("/src/main.cpp"), Path::new("/build"));
    let c = CompilerBase::object_path(Path::new("/src/startup.c"), Path::new("/build"));
    let asm = CompilerBase::object_path(Path::new("/src/vector.S"), Path::new("/build"));

    assert!(cpp.to_string_lossy().ends_with(".cpp.o"));
    assert!(c.to_string_lossy().ends_with(".c.o"));
    assert!(asm.to_string_lossy().ends_with(".S.o"));
}

#[test]
fn test_prepare_flags_for_exec_strips_escaped_quotes() {
    let flags = vec![
        r#"-DARDUINO_BOARD=\"ESP32_DEV\""#.to_string(),
        r#"-DMBEDTLS_CONFIG_FILE=\"mbedtls/esp_config.h\""#.to_string(),
        r#"-DIDF_VER=\"v5.3.2\""#.to_string(),
    ];
    let result = prepare_flags_for_exec(flags);
    assert_eq!(result[0], r#"-DARDUINO_BOARD="ESP32_DEV""#);
    assert_eq!(result[1], r#"-DMBEDTLS_CONFIG_FILE="mbedtls/esp_config.h""#);
    assert_eq!(result[2], r#"-DIDF_VER="v5.3.2""#);
}

#[test]
fn test_prepare_flags_for_exec_preserves_normal_flags() {
    let flags = vec![
        "-DPLATFORMIO".to_string(),
        "-DF_CPU=16000000L".to_string(),
        "-I/usr/include".to_string(),
        "-c".to_string(),
        "-Wall".to_string(),
    ];
    let result = prepare_flags_for_exec(flags.clone());
    assert_eq!(result, flags);
}

#[test]
fn test_prepare_flags_for_exec_empty() {
    let result = prepare_flags_for_exec(Vec::new());
    assert!(result.is_empty());
}

#[test]
fn test_prepare_flags_and_response_file_produce_same_define_value() {
    // Both paths must produce the same define value for GCC.
    // Given input: -DFOO=\"bar\"
    // - prepare_flags_for_exec → -DFOO="bar" (argv: GCC sees FOO = "bar")
    // - write_response_file → '-DFOO="bar"' (response file: GCC sees FOO = "bar")
    let input = r#"-DFOO=\"bar\""#.to_string();

    // Direct exec path
    let exec_result = prepare_flags_for_exec(vec![input.clone()]);
    assert_eq!(exec_result[0], r#"-DFOO="bar""#);

    // Response file path — sync test uses the blocking bridge.
    let tmp = tempfile::TempDir::new().unwrap();
    let rsp =
        fbuild_core::response_file::write_response_file_blocking(&[input], tmp.path(), "test")
            .unwrap();
    let content = std::fs::read_to_string(rsp).unwrap();
    // Response file wraps in single quotes with unescaped "
    assert_eq!(content, r#"'-DFOO="bar"'"#);
}

#[test]
fn test_response_file_preserves_bare_quoted_define_value() {
    // nRF52 MCU config provides ARDUINO_BSP_VERSION as a bare quoted JSON
    // value. Windows response files must preserve those quotes, otherwise
    // GCC sees 1.6.1 as a numeric token and fails with "too many decimal
    // points in number" in Adafruit nRF52 debug.cpp.
    let input = r#"-DARDUINO_BSP_VERSION="1.6.1""#.to_string();

    let tmp = tempfile::TempDir::new().unwrap();
    let rsp =
        fbuild_core::response_file::write_response_file_blocking(&[input], tmp.path(), "test")
            .unwrap();
    let content = std::fs::read_to_string(rsp).unwrap();
    assert_eq!(content, r#"'-DARDUINO_BSP_VERSION="1.6.1"'"#);
}

#[test]
fn test_response_file_dir_prefers_output_sibling_tmp() {
    let output = Path::new("C:/work/build/src/main.cpp.o");
    let fallback = Path::new("C:/temp");
    assert_eq!(
        response_file_dir(output, fallback),
        PathBuf::from("C:/work/build/src/tmp")
    );
}

#[test]
fn test_response_file_dir_falls_back_without_output_parent() {
    let output = Path::new("main.o");
    let fallback = Path::new("C:/temp");
    assert_eq!(
        response_file_dir(output, fallback),
        PathBuf::from("C:/temp")
    );
}

#[test]
fn test_invocation_response_file_path_makes_relative_path_absolute() {
    let relative = Path::new("build/tmp/test.rsp");
    let absolute = invocation_response_file_path(relative).unwrap();
    assert!(absolute.is_absolute());
    assert!(absolute.ends_with(relative));
}

#[test]
fn test_invocation_response_file_path_preserves_absolute_path() {
    let absolute_input = std::env::current_dir().unwrap().join("build/tmp/test.rsp");
    let absolute = invocation_response_file_path(&absolute_input).unwrap();
    assert_eq!(absolute, absolute_input);
}

#[test]
fn test_needs_rebuild_when_depfile_dependency_is_newer() {
    let tmp = tempfile::TempDir::new().unwrap();
    let src = tmp.path().join("main.cpp");
    let header = tmp.path().join("config.h");
    let obj = tmp.path().join("main.cpp.o");
    let dep = tmp.path().join("main.cpp.d");

    std::fs::write(&src, "#include \"config.h\"\n").unwrap();
    std::fs::write(&header, "#define X 1\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&obj, "obj").unwrap();
    std::fs::write(
        &dep,
        format!(
            "{}: {} {}\n",
            obj.display(),
            src.display(),
            header.display()
        ),
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&header, "#define X 2\n").unwrap();

    assert!(CompilerBase::needs_rebuild(&src, &obj));
}

#[test]
fn test_needs_rebuild_uses_depfile_when_dependencies_are_current() {
    let tmp = tempfile::TempDir::new().unwrap();
    let src = tmp.path().join("main.cpp");
    let header = tmp.path().join("config.h");
    let obj = tmp.path().join("main.cpp.o");
    let dep = tmp.path().join("main.cpp.d");

    std::fs::write(&src, "#include \"config.h\"\n").unwrap();
    std::fs::write(&header, "#define X 1\n").unwrap();
    std::fs::write(
        &dep,
        format!(
            "{}: {} {}\n",
            obj.display(),
            src.display(),
            header.display()
        ),
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&obj, "obj").unwrap();

    assert!(!CompilerBase::needs_rebuild(&src, &obj));
}

/// FastLED/fbuild#951: compiles run with cwd = the project workspace
/// (see `zccache::compile_cwd_from_output`), so gcc's `-MMD` depfiles
/// list *relative* prerequisites. The staleness walk runs inside the
/// long-lived daemon whose process cwd is unrelated — resolving those
/// prerequisites against the process cwd made `metadata()` fail and
/// `.unwrap_or(true)` marked every TU stale, recompiling the whole
/// sketch + core variant on no-change rebuilds (~103 s per build).
#[test]
fn test_needs_rebuild_resolves_relative_depfile_deps_against_workspace() {
    let tmp = tempfile::TempDir::new().unwrap();
    let ws = tmp.path();
    let src_dir = ws.join("src");
    let build_dir = ws.join(format!(
        "{}/{}/demo/release/src",
        fbuild_paths::FBUILD_DIR_NAME,
        fbuild_paths::BUILD_DIR_NAME
    ));
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&build_dir).unwrap();

    let src = src_dir.join("main.cpp");
    let header = src_dir.join("config.h");
    let obj = build_dir.join("main.cpp.o");
    let dep = build_dir.join("main.cpp.d");

    std::fs::write(&src, "#include \"config.h\"\n").unwrap();
    std::fs::write(&header, "#define X 1\n").unwrap();
    // Relative prerequisites, exactly as gcc -MMD emits them when the
    // compile cwd is the workspace root.
    std::fs::write(
        &dep,
        format!(
            "{}/{}/demo/release/src/main.cpp.o: src/main.cpp src/config.h\n",
            fbuild_paths::FBUILD_DIR_NAME,
            fbuild_paths::BUILD_DIR_NAME
        ),
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&obj, "obj").unwrap();

    // Everything is current — must NOT rebuild even though the deps are
    // relative and the test process cwd is nowhere near the workspace.
    assert!(!CompilerBase::needs_rebuild(&src, &obj));

    // And a genuinely newer relative dep must still trigger a rebuild.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&header, "#define X 2\n").unwrap();
    assert!(CompilerBase::needs_rebuild(&src, &obj));
}

#[test]
fn test_needs_rebuild_when_command_hash_changes() {
    let tmp = tempfile::TempDir::new().unwrap();
    let src = tmp.path().join("main.cpp");
    let obj = tmp.path().join("main.cpp.o");
    let stamp = tmp.path().join("main.cpp.cmdhash");

    std::fs::write(&src, "int main() { return 0; }\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&obj, "obj").unwrap();
    std::fs::write(&stamp, "old-signature").unwrap();

    assert!(CompilerBase::needs_rebuild_with_signature(
        &src,
        &obj,
        Some("new-signature")
    ));
}

#[test]
fn test_build_rebuild_signature_for_workspace_relativizes_workspace_includes() {
    // FastLED/fbuild#1346: sibling workspaces whose effective compile
    // commands are byte-identical after cwd relativization must hash
    // identically, or a stage-1 `.cmdhash` seeded into stage 2 never matches.
    let tmp = tempfile::tempdir().unwrap();
    let build_dir_for = |root: &std::path::Path| {
        fbuild_paths::BuildLayout::new(
            root.to_path_buf(),
            "uno".to_string(),
            fbuild_core::BuildProfile::Release,
        )
        .resolve()
    };
    let (s0, s1) = (tmp.path().join("s0"), tmp.path().join("s1"));
    for dir in [&s0, &s1] {
        std::fs::create_dir_all(dir.join("src")).unwrap();
    }
    let flags_s0 = vec![format!("-I{}", s0.join("src").display()), "-Os".to_string()];
    let flags_s1 = vec![format!("-I{}", s1.join("src").display()), "-Os".to_string()];
    let compiler = Path::new("/tool/bin/avr-g++");
    let obj_for = |root: &std::path::Path| build_dir_for(root).join("core/CDC.cpp.o");

    let sig_s0 = build_rebuild_signature_for_workspace(
        crate::zccache::compile_cwd_from_output(&obj_for(&s0)).as_deref(),
        compiler,
        &flags_s0,
        &[],
        &[],
        &[],
    );
    let sig_s1 = build_rebuild_signature_for_workspace(
        crate::zccache::compile_cwd_from_output(&obj_for(&s1)).as_deref(),
        compiler,
        &flags_s1,
        &[],
        &[],
        &[],
    );

    assert_eq!(sig_s0, sig_s1);
}

#[test]
fn test_build_rebuild_signature_for_workspace_none_matches_legacy() {
    // compile_cwd = None must stay byte-for-byte the legacy builder so
    // no-.fbuild-ancestor layouts keep their historical signatures.
    let flags = vec!["-I/tmp/ws/project/include".to_string(), "-Os".to_string()];
    let legacy = build_rebuild_signature(Path::new("/tool/bin/gcc"), &flags, &[], &[], &[]);
    let workspace = build_rebuild_signature_for_workspace(
        None,
        Path::new("/tool/bin/gcc"),
        &flags,
        &[],
        &[],
        &[],
    );
    assert_eq!(legacy, workspace);
}

#[test]
fn test_build_rebuild_signature_for_workspace_outside_paths_keep_legacy_normalization() {
    // Include dirs outside the workspace (global framework cache) fall back
    // to the project-independent normalization — unchanged behavior.
    let tmp_a = tempfile::tempdir().unwrap();
    let tmp_b = tempfile::tempdir().unwrap();
    let cache_rel = format!(
        "{}/cache/framework/cores/arduino",
        fbuild_paths::FBUILD_DIR_NAME
    );
    let global_a = tmp_a.path().join(&cache_rel);
    let global_b = tmp_b.path().join(&cache_rel);
    let ws_a = tmp_a.path().join("proj-a");
    let ws_b = tmp_b.path().join("other-name-proj-b");
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_b).unwrap();
    let flags_a = vec![format!("-I{}", global_a.display())];
    let flags_b = vec![format!("-I{}", global_b.display())];
    let compiler = Path::new("/tool/bin/gcc");

    let sig_a =
        build_rebuild_signature_for_workspace(Some(&ws_a), compiler, &flags_a, &[], &[], &[]);
    let sig_b =
        build_rebuild_signature_for_workspace(Some(&ws_b), compiler, &flags_b, &[], &[], &[]);

    assert_eq!(sig_a, sig_b);
}

#[test]
fn test_build_rebuild_signature_distinguishes_different_effective_includes() {
    // Two workspaces with genuinely different include targets inside them
    // must NOT collide — only identical effective commands hash equal.
    let tmp = tempfile::tempdir().unwrap();
    let (s0, s1) = (tmp.path().join("s0"), tmp.path().join("s1"));
    for dir in [&s0, &s1] {
        std::fs::create_dir_all(dir.join("src")).unwrap();
    }
    let compiler = Path::new("/tool/bin/gcc");
    let shared = vec!["-Os".to_string()];
    let flags_s0 = vec![format!("-I{}", s0.join("src").display())];
    let flags_s1 = vec![format!("-I{}", s1.join("include").display())];

    let sig_s0 = build_rebuild_signature_for_workspace(
        Some(&s0),
        compiler,
        &[flags_s0, shared.clone()].concat(),
        &[],
        &[],
        &[],
    );
    let sig_s1 = build_rebuild_signature_for_workspace(
        Some(&s1),
        compiler,
        &[flags_s1, shared].concat(),
        &[],
        &[],
        &[],
    );

    assert_ne!(sig_s0, sig_s1);
}

#[test]
fn test_build_rebuild_signature_ignores_absolute_compiler_path() {
    let flags = vec!["-Os".to_string(), "-mmcu=atmega328p".to_string()];
    let sig_a = build_rebuild_signature(
        Path::new("/opt/toolchains/a/bin/avr-gcc"),
        &flags,
        &[],
        &[],
        &[],
    );
    let sig_b = build_rebuild_signature(
        Path::new(&format!(
            "/home/runner/{}/packages/toolchain-atmelavr/bin/avr-gcc",
            fbuild_paths::FBUILD_DIR_NAME
        )),
        &flags,
        &[],
        &[],
        &[],
    );

    assert_eq!(sig_a, sig_b);
}

#[test]
fn test_build_rebuild_signature_changes_when_compiler_name_changes() {
    let flags = vec!["-Os".to_string()];
    let sig_a = build_rebuild_signature(
        Path::new("/tmp/toolchains/a/bin/avr-gcc"),
        &flags,
        &[],
        &[],
        &[],
    );
    let sig_b = build_rebuild_signature(
        Path::new("/tmp/toolchains/a/bin/xtensa-gcc"),
        &flags,
        &[],
        &[],
        &[],
    );

    assert_ne!(sig_a, sig_b);
}

#[test]
fn test_build_rebuild_signature_ignores_attached_include_root() {
    let flags_a = vec![
        "-I/tmp/ws-a/project/include".to_string(),
        format!(
            "-I/home/runner/{}/packages/framework-arduinoavr/cores/arduino",
            fbuild_paths::FBUILD_DIR_NAME
        ),
    ];
    let flags_b = vec![
        "-I/tmp/ws-b/project/include".to_string(),
        format!(
            "-I/Users/runner/{}/packages/framework-arduinoavr/cores/arduino",
            fbuild_paths::FBUILD_DIR_NAME
        ),
    ];

    let sig_a = build_rebuild_signature(
        Path::new("/tmp/ws-a/tool/bin/avr-gcc"),
        &flags_a,
        &[],
        &[],
        &[],
    );
    let sig_b = build_rebuild_signature(
        Path::new("/tmp/ws-b/tool/bin/avr-gcc"),
        &flags_b,
        &[],
        &[],
        &[],
    );

    assert_eq!(sig_a, sig_b);
}

#[test]
fn test_artifact_cache_signature_ignores_project_directory_name() {
    let tmp = tempfile::tempdir().unwrap();
    let project_a = tmp.path().join("nds");
    let project_b = tmp.path().join("nds-copy");
    let include_a = project_a.join("src");
    let include_b = project_b.join("src");
    std::fs::create_dir_all(&include_a).unwrap();
    std::fs::create_dir_all(&include_b).unwrap();
    let flags_a = vec![format!("-I{}", include_a.display())];
    let flags_b = vec![format!("-I{}", include_b.display())];

    let sig_a = build_rebuild_signature_for_project(
        &project_a,
        Path::new("/tmp/tool/bin/xtensa-esp32-elf-g++"),
        &flags_a,
        &[],
        &[],
        &[],
    );
    let sig_b = build_rebuild_signature_for_project(
        &project_b,
        Path::new("/tmp/tool/bin/xtensa-esp32-elf-g++"),
        &flags_b,
        &[],
        &[],
        &[],
    );

    assert_eq!(
        sig_a, sig_b,
        "artifact cache keys must depend on project layout, not checkout basename"
    );
}

#[test]
fn test_build_rebuild_signature_ignores_split_path_flag_values() {
    let flags_a = vec![
        "-isystem".to_string(),
        "/tmp/ws-a/project/sdk/include".to_string(),
    ];
    let flags_b = vec![
        "-isystem".to_string(),
        "/tmp/ws-b/project/sdk/include".to_string(),
    ];

    let sig_a = build_rebuild_signature(
        Path::new("/tmp/ws-a/tool/bin/xtensa-gcc"),
        &flags_a,
        &[],
        &[],
        &[],
    );
    let sig_b = build_rebuild_signature(
        Path::new("/tmp/ws-b/tool/bin/xtensa-gcc"),
        &flags_b,
        &[],
        &[],
        &[],
    );

    assert_eq!(sig_a, sig_b);
}

#[test]
fn test_build_rebuild_signature_changes_when_include_suffix_changes() {
    let flags_a = vec!["-I/tmp/ws-a/project/include".to_string()];
    let flags_b = vec!["-I/tmp/ws-a/project/generated".to_string()];

    let sig_a = build_rebuild_signature(
        Path::new("/tmp/ws-a/tool/bin/avr-gcc"),
        &flags_a,
        &[],
        &[],
        &[],
    );
    let sig_b = build_rebuild_signature(
        Path::new("/tmp/ws-a/tool/bin/avr-gcc"),
        &flags_b,
        &[],
        &[],
        &[],
    );

    assert_ne!(sig_a, sig_b);
}

#[test]
fn test_build_rebuild_signature_changes_when_non_path_flag_changes() {
    let flags_a = vec!["-Os".to_string()];
    let flags_b = vec!["-O2".to_string()];

    let sig_a = build_rebuild_signature(
        Path::new("/tmp/ws-a/tool/bin/avr-gcc"),
        &flags_a,
        &[],
        &[],
        &[],
    );
    let sig_b = build_rebuild_signature(
        Path::new("/tmp/ws-a/tool/bin/avr-gcc"),
        &flags_b,
        &[],
        &[],
        &[],
    );

    assert_ne!(sig_a, sig_b);
}

#[test]
fn test_depfile_own_mtime_does_not_force_rebuild() {
    // Regression for FastLED/fbuild#957: gcc writes the `.d` AFTER the `.o`, so
    // on a cold build the depfile is always slightly newer than its object.
    // That must NOT be treated as stale — only the real prerequisites the
    // depfile lists (source + headers) determine staleness. Before the fix,
    // this returned `true` and forced every TU to recompile once on the first
    // rebuild after a cold build.
    use filetime::{FileTime, set_file_mtime};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let src = dir.join("src.cpp");
    let hdr = dir.join("hdr.h");
    let obj = dir.join("obj.o");
    let dep = dir.join("obj.d");
    std::fs::write(&src, "int main(){}").unwrap();
    std::fs::write(&hdr, "#define X 1").unwrap();
    std::fs::write(&obj, b"obj").unwrap();
    // Relative prereqs (resolved against `base`) — avoids Windows drive-colon
    // ambiguity in the depfile parser.
    std::fs::write(&dep, "obj.o: src.cpp hdr.h\n").unwrap();

    // Prerequisites OLDEST, object newer, depfile NEWEST (exactly as gcc emits).
    let base = FileTime::from_unix_time(1_000_000, 0);
    set_file_mtime(&src, base).unwrap();
    set_file_mtime(&hdr, base).unwrap();
    set_file_mtime(&obj, FileTime::from_unix_time(1_000_100, 0)).unwrap();
    set_file_mtime(&dep, FileTime::from_unix_time(1_000_200, 0)).unwrap();

    let object_time = std::fs::metadata(&obj).unwrap().modified().unwrap();
    let stale = dependency_is_newer_than_object(&dep, object_time, Some(dir)).unwrap();
    assert!(
        !stale,
        "depfile newer than object must not force a rebuild (#957)"
    );
}

#[test]
fn test_depfile_newer_prerequisite_still_forces_rebuild() {
    // Complement: a real header edit (a prerequisite newer than the object) IS
    // stale — the fix must not weaken genuine staleness detection.
    use filetime::{FileTime, set_file_mtime};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let hdr = dir.join("hdr.h");
    let obj = dir.join("obj.o");
    let dep = dir.join("obj.d");
    std::fs::write(&hdr, "#define X 2").unwrap();
    std::fs::write(&obj, b"obj").unwrap();
    std::fs::write(&dep, "obj.o: hdr.h\n").unwrap();

    set_file_mtime(&obj, FileTime::from_unix_time(1_000_100, 0)).unwrap();
    // Header edited AFTER the object was built.
    set_file_mtime(&hdr, FileTime::from_unix_time(1_000_300, 0)).unwrap();

    let object_time = std::fs::metadata(&obj).unwrap().modified().unwrap();
    let stale = dependency_is_newer_than_object(&dep, object_time, Some(dir)).unwrap();
    assert!(
        stale,
        "a prerequisite newer than the object must force a rebuild"
    );
}

#[test]
fn test_build_rebuild_signature_strips_build_unflags() {
    // FastLED/fbuild#970: build_unflags must be filtered from the flags and
    // extra_flags groups INSIDE the shared signature fn, so every platform's
    // rebuild_signature stays symmetric with the write side (which strips via
    // compile_c/compile_cpp) regardless of whether the override remembered to
    // pre-strip. Centralizing here is what makes ch32v/renesas correct.
    let compiler = Path::new("/tmp/tc/bin/gcc");
    let flags = vec!["-Os".to_string(), "-std=gnu++2b".to_string()];
    let extra = vec!["-DX=1".to_string(), "-fno-rtti".to_string()];
    let unflags = vec!["-std=gnu++2b".to_string(), "-fno-rtti".to_string()];

    // Stripping inside == hashing the already-filtered set with no unflags.
    let stripped = build_rebuild_signature(compiler, &flags, &[], &extra, &unflags);
    let manual = build_rebuild_signature(
        compiler,
        &["-Os".to_string()],
        &[],
        &["-DX=1".to_string()],
        &[],
    );
    assert_eq!(
        stripped, manual,
        "build_unflags must be stripped inside build_rebuild_signature (#970)"
    );

    // ...and the unflag actually changes the hash (proves it isn't a no-op).
    let unstripped = build_rebuild_signature(compiler, &flags, &[], &extra, &[]);
    assert_ne!(stripped, unstripped);

    // pre_flags (group 2) are NOT unflag-filtered — mirrors the write side.
    let pre = vec!["-std=gnu++2b".to_string()];
    let with_pre = build_rebuild_signature(compiler, &[], &pre, &[], &unflags);
    let without = build_rebuild_signature(compiler, &[], &[], &[], &unflags);
    assert_ne!(
        with_pre, without,
        "pre_flags must survive unflag filtering (#970)"
    );
}

#[test]
fn compile_scratch_root_is_the_object_dir_not_the_project() {
    let project = Path::new("/proj");
    let rel_obj_dir = Path::new(fbuild_paths::FBUILD_DIR_NAME)
        .join(fbuild_paths::BUILD_DIR_NAME)
        .join("o");
    let abs_obj_dir = project.join(&rel_obj_dir);
    assert_eq!(
        compile_scratch_root(Some(project), &abs_obj_dir.join("a.o")),
        abs_obj_dir
    );
    assert_eq!(
        compile_scratch_root(Some(project), &rel_obj_dir.join("a.o")),
        abs_obj_dir
    );
    assert_eq!(
        compile_scratch_root(Some(project), Path::new("a.o")),
        PathBuf::from("/proj")
    );
}

/// Regression for FastLED/fbuild#2310: a prerequisite under a path containing
/// spaces is escaped as `/tmp/My\ Project/inc/cfg.h` in the depfile. The
/// pre-fix parser ran `split_whitespace()` first, so the escaped path arrived
/// as two tokens, `metadata()` failed, and every rebuild of such a project
/// recompiled from scratch.
#[test]
fn test_depfile_dependency_under_a_space_containing_path_forces_rebuild() {
    use filetime::{FileTime, set_file_mtime};

    let tmp = tempfile::tempdir().unwrap();
    let inc = tmp.path().join("My Project").join("inc");
    std::fs::create_dir_all(&inc).unwrap();
    let hdr = inc.join("cfg.h");
    let obj = tmp.path().join("obj.o");
    let dep = tmp.path().join("obj.d");
    std::fs::write(&hdr, "#define X 1").unwrap();
    std::fs::write(&obj, b"obj").unwrap();
    let escaped = hdr.display().to_string().replace(' ', "\\ ");
    std::fs::write(&dep, format!("obj.o: {escaped}\n")).unwrap();

    set_file_mtime(&obj, FileTime::from_unix_time(1_000_100, 0)).unwrap();
    set_file_mtime(&hdr, FileTime::from_unix_time(1_000_200, 0)).unwrap();

    let object_time = std::fs::metadata(&obj).unwrap().modified().unwrap();
    let stale = dependency_is_newer_than_object(&dep, object_time, None).unwrap();
    assert!(
        stale,
        "a header under a space-containing path must force a rebuild (#2310)"
    );
}

/// Complement for #2310: the same escaped path must NOT force a rebuild when
/// the header is older than the object — the fix must not turn every
/// space-containing depfile into an unconditional recompile.
#[test]
fn test_depfile_dependency_under_a_space_containing_path_can_be_current() {
    use filetime::{FileTime, set_file_mtime};

    let tmp = tempfile::tempdir().unwrap();
    let inc = tmp.path().join("My Project").join("inc");
    std::fs::create_dir_all(&inc).unwrap();
    let hdr = inc.join("cfg.h");
    let obj = tmp.path().join("obj.o");
    let dep = tmp.path().join("obj.d");
    std::fs::write(&hdr, "#define X 1").unwrap();
    std::fs::write(&obj, b"obj").unwrap();
    let escaped = hdr.display().to_string().replace(' ', "\\ ");
    std::fs::write(&dep, format!("obj.o: {escaped}\n")).unwrap();

    set_file_mtime(&hdr, FileTime::from_unix_time(1_000_000, 0)).unwrap();
    set_file_mtime(&obj, FileTime::from_unix_time(1_000_100, 0)).unwrap();

    let object_time = std::fs::metadata(&obj).unwrap().modified().unwrap();
    let stale = dependency_is_newer_than_object(&dep, object_time, None).unwrap();
    assert!(
        !stale,
        "an unchanged header under a space-containing path must stay current (#2310)"
    );
}
