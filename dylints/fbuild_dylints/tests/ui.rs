//! UI (compiletest) snapshots for the lints that ship them.
//!
//! Every lint is a module of the one `fbuild_dylints` library, so each fixture
//! directory under `ui/<lint>/` runs against the whole library. A fixture must
//! therefore only trigger its own lint; a stray diagnostic from a sibling lint
//! shows up in the `.stderr` snapshot and fails here.

/// Fixture directories (relative to the crate root), one per lint with UI
/// snapshots, each with the sibling lints it must not be judged against.
///
/// A sibling lint is allowed here, never edited out of the fixture, when the
/// fixture legitimately needs code that sibling bans (the `PathBuf` that the
/// slash-rewrite fixture builds its subject string from).
const UI_CASES: &[(&str, &[&str])] = &[
    ("./ui/ban_manual_slash_normalize", &["-Aban_std_pathbuf"]),
    // `Mutex::lock().unwrap()` is also a production `.unwrap()`, so the poison
    // fixture is judged against this lint alone.
    (
        "./ui/ban_poison_panic/crates/lint_probe/src",
        &["-Aban_unwrap_in_production"],
    ),
    ("./ui/ban_raw_fbuild_path", &[]),
    (
        "./ui/ban_raw_path_prefix_compare/crates/lint_probe/src",
        &[],
    ),
    ("./ui/ban_raw_subprocess/crates/lint_probe/src", &[]),
    (
        "./ui/ban_env_var_set_after_import/crates/lint_probe/src",
        &[],
    ),
    (
        "./ui/ban_deploy_tool_direct_invocation/crates/lint_probe/src",
        &[],
    ),
    ("./ui/ban_file_based_locks/crates/lint_probe/src", &[]),
    (
        "./ui/require_oncelock_install_before_use/crates/lint_probe/src",
        &[],
    ),
    ("./ui/ban_std_fs_canonicalize/crates/lint_probe/src", &[]),
    (
        "./ui/ban_std_mpsc_in_async_reachable/crates/lint_probe/src",
        &["-Aban_unwrap_in_production"],
    ),
    ("./ui/ban_std_pathbuf", &[]),
    (
        "./ui/ban_process_exit_outside_main/crates/lint_probe/src",
        &[],
    ),
    ("./ui/ban_std_fs_in_async/crates/fbuild-daemon/src", &[]),
    (
        "./ui/ban_unwrap_in_production/crates/fbuild-daemon/src",
        &[],
    ),
    ("./ui/ban_unrooted_tempdir", &["-Aban_unwrap_in_production"]),
    ("./ui/ban_std_thread_sleep/crates/lint_probe/src", &[]),
    (
        "./ui/ban_std_sync_mutex_in_async/crates/fbuild-daemon/src",
        &[],
    ),
    ("./ui/ban_print_in_production/crates/fbuild-cli/src", &[]),
    ("./ui/enforce_platform_boundary", &[]),
    // Lints keyed on an external crate. `extern_flags` links the real one: a
    // stub would only prove the lint matches the path its author guessed.
    ("./ui/ban_bare_reqwest/crates/lint_probe/src", &[]),
    ("./ui/ban_direct_serialport/crates/lint_probe/src", &[]),
    (
        "./ui/ban_runtime_new_outside_main/crates/lint_probe/src",
        &[],
    ),
    ("./ui/ban_tokio_fs_direct_import/crates/lint_probe/src", &[]),
    (
        "./ui/ban_tokio_mpsc_direct_import/crates/lint_probe/src",
        &[],
    ),
    (
        "./ui/cli_no_build_deploy_direct_use/crates/fbuild-cli/src",
        &[],
    ),
];

/// Dev-dependencies the fixtures may name.
const EXTERN_CRATES: &[&str] = &["reqwest", "serialport", "tempfile", "tokio"];

/// `--extern`/`-L` flags for [`EXTERN_CRATES`], which `dylint_testing` only
/// supplies for example targets (whose path scoping it discards). Cargo reports
/// the exact artifacts this test was built against, so a stale rlib left in the
/// target directory by another toolchain or feature set is never picked.
fn extern_flags() -> Vec<String> {
    let output = std::process::Command::new(env!("CARGO"))
        .args(["test", "--test", "ui", "--no-run", "--message-format=json"])
        .stderr(std::process::Stdio::inherit())
        .output()
        .expect("cargo reports the UI test's dependency artifacts");
    assert!(output.status.success(), "building the UI test failed");

    let mut flags = std::collections::BTreeSet::new();
    let mut linked = std::collections::BTreeSet::new();
    for line in String::from_utf8(output.stdout).unwrap().lines() {
        let Ok(message) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if message["reason"] != "compiler-artifact" {
            continue;
        }
        // Cargo may build a crate twice, for this test and for a build script.
        // Either serves, but rustc rejects two candidates for one name.
        let name = message["target"]["name"].as_str().unwrap();
        let link = EXTERN_CRATES.contains(&name) && linked.insert(name.to_owned());
        for file in message["filenames"].as_array().unwrap() {
            let file = std::path::Path::new(file.as_str().unwrap());
            flags.insert(format!("-Ldependency={}", file.parent().unwrap().display()));
            // The rlib only carries a metadata stub; the sibling rmeta has the rest.
            let library = file
                .extension()
                .is_some_and(|ext| ext == "rlib" || ext == "rmeta");
            if link && library {
                flags.insert(format!("--extern={name}={}", file.display()));
            }
        }
    }
    assert!(
        EXTERN_CRATES.iter().all(|name| linked.contains(*name)),
        "missing dependency artifacts: found only {linked:?}"
    );
    flags.insert("--edition=2021".to_owned());
    flags.into_iter().collect()
}

#[test]
fn ui() {
    // Before CARGO_BUILD_TARGET goes away, so Cargo finds everything fresh.
    let extern_flags = extern_flags();
    // Dylint looks for its test library directly under
    // <target>/debug, while Soldr selects the host through
    // CARGO_BUILD_TARGET and Cargo writes to <target>/<host>/debug.
    // SAFETY: this integration-test binary contains only this test, so no peer
    // observes this process-wide target override.
    unsafe {
        std::env::remove_var("CARGO_BUILD_TARGET");
    }
    // The leading `./` keeps compiletest's `$DIR` replacement from matching
    // the `ui` inside diagnostic text such as `fbuild_core`. Cases run in
    // sequence: dylint_testing serialises on one process-wide lock that a
    // failing case poisons, so the first mismatch is the one to read.
    for (dir, flags) in UI_CASES {
        dylint_testing::ui::Test::src_base(env!("CARGO_PKG_NAME"), dir)
            .rustc_flags(flags.iter().copied())
            .rustc_flags(&extern_flags)
            .run();
    }
}
