//! The `fbuild` image must claim kernal-api's `posix_spawn` helper role before
//! the stack trampoline, clap, or the daemon dispatch (FastLED/fbuild#2392).
//!
//! WIRING proof: with `KERNAL_API_SPAWN_HELPER` set, a wired CLI exits as the
//! helper (code 1, no output) before parsing `--version`. Without the call in
//! `main()` the flag is inert and the CLI prints its version, exiting 0.

use std::process::Command;

#[test]
fn fbuild_image_claims_the_kernal_spawn_helper_role_before_clap() {
    if !fbuild_core::platform::process::embedded_compiler_spawn_helper_supported() {
        return;
    }
    // allow-direct-spawn: test driver invoking the fbuild CLI binary under test.
    let output = Command::new(env!("CARGO_BIN_EXE_fbuild"))
        .arg("--version")
        .env("KERNAL_API_SPAWN_HELPER", "0")
        .env("FBUILD_NO_UPDATE_CHECK", "1")
        .output()
        .expect("run fbuild as the kernal-api spawn helper");
    assert_eq!(
        output.status.code(),
        Some(1),
        "the helper role exits 1 before clap runs; got {output:?}"
    );
    assert!(
        output.stdout.is_empty(),
        "the CLI ran `--version` instead of the spawn helper: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}
