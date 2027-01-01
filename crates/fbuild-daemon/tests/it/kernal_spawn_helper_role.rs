//! The daemon image must claim kernal-api's `posix_spawn` helper role before it
//! builds a runtime or binds a port (FastLED/fbuild#2392).
//!
//! This is the WIRING proof, not a unit proof of the facade: the daemon is
//! started with `KERNAL_API_SPAWN_HELPER` set, so a daemon whose `run()` calls
//! `run_embedded_compiler_spawn_helper_if_requested()` exits as the helper
//! (kernal-api's Linux `helper_main` returns 1 when the request socketpair is
//! absent, before any tracing exists). A daemon without that call ignores the
//! marker, binds its port, and never exits — which is exactly the regression
//! this test reds on.

use fbuild_test_support::daemon_isolation::use_temp_home;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The helper role is claimed and abandoned without ever serving a port.
#[test]
#[ignore = "expects a real fbuild-daemon binary; run with --ignored"]
fn daemon_image_claims_the_kernal_spawn_helper_role_before_starting() {
    if !fbuild_core::platform::process::embedded_compiler_spawn_helper_supported() {
        return;
    }
    let bin = std::env::var("CARGO_BIN_EXE_fbuild-daemon").expect("fbuild-daemon binary path");
    // A regression would start the daemon proper, hence the temp home.
    let home = tempfile::TempDir::new().expect("temp home");
    let mut command = Command::new(&bin);
    use_temp_home(&mut command, home.path());
    // allow-direct-spawn: test driver spawns the real fbuild-daemon binary under test.
    let mut child = command
        // Owner pid 0 can never match `getppid()`, so kernal-api's helper
        // declines the context and exits 1 instead of polling an inherited fd.
        .env("KERNAL_API_SPAWN_HELPER", "0")
        .env("FBUILD_DAEMON_PORT", "18913")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fbuild-daemon as the kernal-api spawn helper");

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert_eq!(
                    status.code(),
                    Some(1),
                    "the helper role exits 1 without a request socketpair; got {status:?}"
                );
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    use std::io::Read;
                    let _ = pipe.read_to_string(&mut stderr);
                }
                assert!(
                    !stderr.contains("daemon") && !stderr.contains("listening"),
                    "the image started the daemon instead of the spawn helper: {stderr:?}"
                );
                return;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "fbuild-daemon ignored KERNAL_API_SPAWN_HELPER for 30s — `run()` \
                         does not call run_embedded_compiler_spawn_helper_if_requested() \
                         (FastLED/fbuild#2392)"
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => panic!("waiting on fbuild-daemon failed: {error}"),
        }
    }
}
