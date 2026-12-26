//! A daemon that replaces an exiting one must wait for the old one's zccache
//! writer lock, not give up on it (FastLED/fbuild#2640).
//!
//! This test process plays the old daemon: it holds the writer lock of a
//! private cache root while the real `fbuild-daemon` binary starts on it.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fbuild_core::file_lock::{FileLockGuard, FileLockMode, try_acquire};
use fbuild_core::path::NormalizedPath;

use super::legacy_daemon_transition::{free_port, hard_kill, wait_with_timeout};

struct Daemon {
    child: Child,
    port: u16,
    log: NormalizedPath,
}

impl Daemon {
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Poll until `done`, the daemon's own exit, or `budget`.
    async fn wait_until(&mut self, budget: Duration, done: impl Fn(&str, &str) -> bool) -> bool {
        let deadline = Instant::now() + budget;
        let url = format!("http://127.0.0.1:{}/health", self.port);
        while Instant::now() < deadline {
            let health = match reqwest::get(&url).await {
                Ok(response) => response.text().await.unwrap_or_default(),
                Err(_) => String::new(),
            };
            if done(&health, &self.log()) {
                return true;
            }
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        hard_kill(&self.child);
        let _ = wait_with_timeout(&mut self.child, Duration::from_secs(30));
    }
}

/// Be the old daemon: hold the file zccache locks for `root`.
fn hold_writer_lock(root: &std::path::Path) -> FileLockGuard {
    try_acquire(
        &fbuild_build::zccache_writer_lock::lock_path(root),
        FileLockMode::Exclusive,
    )
    .expect("lock io")
    .expect("a fresh lock is free")
}

fn start_daemon(home: &std::path::Path, zccache_root: &std::path::Path) -> Daemon {
    let port = free_port();
    let bin = std::env::var("CARGO_BIN_EXE_fbuild-daemon").expect("fbuild-daemon binary path");
    let home_key = if fbuild_core::platform::host::is_windows() {
        "USERPROFILE"
    } else {
        "HOME"
    };
    let log = NormalizedPath::new(home).join("stderr.log");
    let stderr = std::fs::File::create(&log).expect("daemon log");
    // allow-direct-spawn: test driver spawns the real fbuild-daemon binary under test.
    let child = Command::new(bin)
        .env(home_key, home)
        .env("FBUILD_DEV_MODE", "1")
        .env("FBUILD_DAEMON_PORT", port.to_string())
        .env("FBUILD_ZCCACHE_ROOT", zccache_root)
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("spawn real fbuild-daemon");
    Daemon { child, port, log }
}

#[tokio::test]
#[ignore = "spawns real fbuild-daemon (#2640)"]
async fn replacement_daemon_waits_for_the_old_writer_lock() {
    let home = tempfile::tempdir().expect("temp home");
    let root = home.path().join("zccache-root");
    let held = hold_writer_lock(&root);

    let mut daemon = start_daemon(home.path(), &root);
    let reached = daemon
        .wait_until(Duration::from_secs(60), |health, _| {
            health.contains("compile_backend")
        })
        .await;
    assert!(reached, "gave up on the held lock:\n{}", daemon.log());
    // Longer than the 250 ms an exiting daemon can still hold the lock.
    tokio::time::sleep(Duration::from_secs(1)).await;
    drop(held);

    let ready = daemon
        .wait_until(Duration::from_secs(30), |_, log| {
            log.contains("zccache backend ready")
        })
        .await;
    assert!(ready, "did not start after the release:\n{}", daemon.log());
}

/// A lock that stays held is named in the error; permissions and disk space
/// have nothing to do with it.
#[tokio::test]
#[ignore = "spawns real fbuild-daemon (#2640)"]
async fn a_writer_that_stays_is_named_in_the_error() {
    let home = tempfile::tempdir().expect("temp home");
    let root = home.path().join("zccache-root");
    let _held = hold_writer_lock(&root);

    let mut daemon = start_daemon(home.path(), &root);
    let _ = daemon
        .wait_until(Duration::from_secs(90), |_, _| false)
        .await;
    let log = daemon.log();
    assert!(
        matches!(daemon.child.try_wait(), Ok(Some(status)) if !status.success()),
        "must give up in the end:\n{log}"
    );
    assert!(log.contains("still in use by another process"), "{log}");
    assert!(log.contains(".writer.lock"), "{log}");
    assert!(!log.contains("permissions and disk space"), "{log}");
}
