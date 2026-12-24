//! UI (compiletest) snapshots for the lints that ship them.
//!
//! Every lint is a module of the one `fbuild_dylints` library, so each fixture
//! directory under `ui/<lint>/` runs against the whole library. A fixture must
//! therefore only trigger its own lint; a stray diagnostic from a sibling lint
//! shows up in the `.stderr` snapshot and fails here.

/// Fixture directories (relative to the crate root), one per lint with UI
/// snapshots, each with the sibling lints it must not be judged against.
/// `ban_unrooted_tempdir` has fixtures but no `.stderr` snapshots yet, so it
/// is exercised by the workspace Dylint pass instead.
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
    (
        "./ui/ban_unrooted_tempdir/std_only",
        &["-Aban_unwrap_in_production"],
    ),
    ("./ui/enforce_platform_boundary", &[]),
];

#[test]
fn ui() {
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
            .run();
    }
}
