//! A daemon that idles out before the periodic GC's first tick must still keep
//! the cache inside its budget.
//!
//! Real processes against a temp `HOME`: the daemon under test never sees the
//! caller's `~/.fbuild`.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use fbuild_core::path::NormalizedPath;
use fbuild_packages::{DiskCache, disk_cache::Kind};

const URL: &str = "https://example.com/stale-toolchain.tar.gz";

/// One over-budget install, last used long before the background idle floor.
#[expect(clippy::disallowed_methods, reason = "ages a row in a temp index")]
fn seed_stale_install(cache_root: &Path) -> NormalizedPath {
    let rel = "installed/toolchains/stale/abc/1.0";
    let dir = NormalizedPath::new(cache_root.join(rel));
    std::fs::create_dir_all(&dir).expect("install dir");
    std::fs::write(dir.join("payload"), vec![0u8; 4096]).expect("payload");
    std::fs::write(dir.join(".install_complete"), b"").expect("sentinel");
    let cache = DiskCache::open_at(cache_root).expect("open temp cache");
    cache
        .record_install(Kind::Toolchains, URL, "1.0", rel, 4096)
        .expect("record");
    drop(cache);
    rusqlite::Connection::open(cache_root.join("index.sqlite"))
        .and_then(|db| db.execute("UPDATE entries SET last_used_at = 1", []))
        .expect("age the entry");
    dir
}

/// A temp file nothing has touched since 1970, under the daemon's dev root.
fn seed_old_temp_file(fbuild_dir: &Path) -> NormalizedPath {
    let path = NormalizedPath::new(fbuild_dir.join("dev/tmp/old-run/leftover"));
    std::fs::create_dir_all(path.parent().expect("parent")).expect("temp dir");
    let file = std::fs::File::create(&path).expect("temp file");
    let long_ago = std::time::SystemTime::UNIX_EPOCH;
    file.set_modified(long_ago).expect("age the file");
    path
}

/// Run a real daemon until it idles out on its own.
fn run_short_lived_daemon(home: &Path) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("free port")
        .port();
    let home_key = if fbuild_core::platform::host::is_windows() {
        "USERPROFILE"
    } else {
        "HOME"
    };
    let bin = std::env::var("CARGO_BIN_EXE_fbuild-daemon").expect("fbuild-daemon binary path");
    // allow-direct-spawn: the test drives the real daemon binary.
    let mut child = Command::new(bin)
        .args(["--port", &port.to_string()])
        .env(home_key, home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("FBUILD_DEV_MODE", "1")
        .env("FBUILD_SELF_EVICTION_SECS", "5")
        .env("FBUILD_CACHE_INSTALLED_BUDGET", "1")
        .env("FBUILD_CACHE_HIGH_WATERMARK", "1")
        .env_remove("FBUILD_CACHE_DIR")
        .env_remove("FBUILD_DISABLE_BACKGROUND_GC")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn fbuild-daemon");
    let deadline = Instant::now() + Duration::from_secs(40);
    while child.try_wait().expect("wait").is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("daemon did not idle out");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_short_lived_daemon_still_evicts_and_the_next_one_skips_the_pass() {
    let home = tempfile::TempDir::new().expect("temp home");
    let cache_root = home
        .path()
        .join(fbuild_paths::FBUILD_DIR_NAME)
        .join("dev/cache");

    let first = seed_stale_install(&cache_root);
    let leftover = seed_old_temp_file(&home.path().join(fbuild_paths::FBUILD_DIR_NAME));
    run_short_lived_daemon(home.path());
    assert!(!leftover.exists(), "the pass also sweeps unindexed stores");
    assert!(
        !first.exists(),
        "a daemon that idles out must run the overdue GC pass first"
    );

    // The completed pass is on disk, so the next short-lived daemon leaves an
    // over-budget entry for a later pass.
    let second = seed_stale_install(&cache_root);
    run_short_lived_daemon(home.path());
    assert!(
        second.exists(),
        "the stored timestamp must keep the next daemon from running again"
    );
}
