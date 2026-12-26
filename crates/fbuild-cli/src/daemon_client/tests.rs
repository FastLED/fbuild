//! Unit tests for the parent `daemon_client` module. Extracted to keep the
//! parent file under the 1000-LOC gate (see ci.yml LOC Gate workflow).

use super::{
    DaemonAcquisition, DaemonClient, DaemonInfoResponse, HealthResponseFull,
    broker_refusal_is_fatal, capture_pio_env_for_project, daemon_cache_identity_error,
    foreign_root_owner_message, forwarded_daemon_env, launcher_path, restart_diag::SiblingDaemon,
    same_running_image, should_restart_daemon, wedged_daemon_note,
};
use running_process::broker::client::RefusalKind::{VersionBlocked, VersionUnsupported};

#[test]
fn launcher_path_accepts_windows_spelling() {
    let path = launcher_path([
        ("UNRELATED".into(), "ignored".into()),
        ("Path".into(), "C:\\tools".into()),
    ])
    .expect("PATH is present");

    assert_eq!(path, "C:\\tools");
}

/// The daemon outlives the checkout it was started from (FastLED/fbuild#2638).
#[test]
fn the_daemon_does_not_start_in_the_callers_directory() {
    let (_, command) = super::daemon_command().unwrap();
    let directory = command.get_current_dir().expect("a working directory");
    // Not compared with `get_daemon_dir()`: other tests in this binary swap HOME.
    assert!(directory.is_absolute());
    assert_eq!(
        directory.file_name(),
        fbuild_paths::get_daemon_dir().file_name()
    );
    assert_ne!(directory, std::env::current_dir().unwrap());
}

#[test]
fn forwarded_daemon_env_preserves_fbuild_and_allowlisted_zccache_controls() {
    let forwarded = forwarded_daemon_env([
        ("FBUILD_DEV_MODE".into(), "1".into()),
        ("fbuild_cache_dir".into(), "/tmp/cache".into()),
        ("ZCCACHE_DURABILITY".into(), "none".into()),
        ("zccache_durability".into(), "none".into()),
        ("ZCCACHE_MODE".into(), "reflink".into()),
        ("ZCCACHE_LOCK_WATCHDOG".into(), "off".into()),
        ("ZCCACHE_CACHE_DIR".into(), "/elsewhere".into()),
        ("ZCCACHE_SCOPE".into(), "soldr".into()),
        ("CLUD_SESSION".into(), "drop-me".into()),
        ("RUNNING_PROCESS_BROKER".into(), "drop-me".into()),
        ("UNRELATED".into(), "drop-me".into()),
    ]);
    let keys: Vec<String> = forwarded
        .into_iter()
        .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
        .collect();
    assert_eq!(
        keys,
        vec![
            "FBUILD_DEV_MODE=1",
            "fbuild_cache_dir=/tmp/cache",
            "ZCCACHE_DURABILITY=none",
            "zccache_durability=none",
            "ZCCACHE_MODE=reflink",
            "ZCCACHE_LOCK_WATCHDOG=off",
        ]
    );
}

#[test]
fn broker_version_refusals_are_fatal() {
    assert!(broker_refusal_is_fatal(Some(VersionUnsupported)));
    assert!(broker_refusal_is_fatal(Some(VersionBlocked)));
}

#[test]
fn broker_non_refusal_errors_can_fallback() {
    assert!(!broker_refusal_is_fatal(None));
}

#[test]
fn broker_acquisition_reports_negotiated_state() {
    let acquisition = DaemonAcquisition::BrokerNegotiated {
        endpoint: "rp-backend".to_string(),
        daemon_version: Some("2.2.29".to_string()),
    };

    assert_eq!(acquisition.mode(), "broker-negotiated");
    assert_eq!(acquisition.endpoint(), Some("rp-backend"));
    assert_eq!(acquisition.daemon_version(), Some("2.2.29"));
    assert_eq!(acquisition.reason(), None);
    assert!(acquisition.summary().contains("version 2.2.29"));
}

#[test]
fn direct_acquisition_reports_fallback_reason() {
    let acquisition = DaemonAcquisition::DirectFallback {
        reason: "broker unavailable".to_string(),
    };

    assert_eq!(acquisition.mode(), "direct-fallback");
    assert_eq!(acquisition.endpoint(), None);
    assert_eq!(acquisition.daemon_version(), None);
    assert_eq!(acquisition.reason(), Some("broker unavailable"));
    assert!(acquisition.summary().contains("broker unavailable"));
}

fn daemon_info_for_cache_identity(
    cache_identity: Option<String>,
    cache_schema_version: Option<u32>,
) -> DaemonInfoResponse {
    DaemonInfoResponse {
        status: "running".to_string(),
        uptime_seconds: 1.0,
        version: "2.2.29".to_string(),
        build_id: "test".to_string(),
        pid: 123,
        rss_bytes: None,
        peak_rss_bytes: None,
        port: 8765,
        dev_mode: fbuild_paths::is_dev_mode(),
        operation_in_progress: false,
        daemon_state: fbuild_core::DaemonState::Idle,
        current_operation: None,
        dependency_install: None,
        client_count: 0,
        cache_identity,
        long_path_support: None,
        cache_schema_version,
        spawner_cwd: None,
        source_mtime: None,
        progress_seq: None,
    }
}

#[test]
fn daemon_cache_identity_accepts_current_identity() {
    let identity = fbuild_paths::running_process::DaemonCacheIdentity::discover();
    let info = daemon_info_for_cache_identity(
        Some(identity.label_value()),
        Some(fbuild_paths::running_process::CACHE_SCHEMA_VERSION),
    );

    assert!(daemon_cache_identity_error(&info).is_none());
}

#[test]
fn daemon_cache_identity_rejects_missing_identity() {
    let info = daemon_info_for_cache_identity(
        None,
        Some(fbuild_paths::running_process::CACHE_SCHEMA_VERSION),
    );

    let err = daemon_cache_identity_error(&info).expect("missing identity must fail closed");
    assert!(err.contains("cache identity"));
}

#[test]
fn daemon_cache_identity_rejects_wrong_schema() {
    let identity = fbuild_paths::running_process::DaemonCacheIdentity::discover();
    let info = daemon_info_for_cache_identity(Some(identity.label_value()), Some(u32::MAX));

    let err = daemon_cache_identity_error(&info).expect("schema mismatch must fail closed");
    assert!(err.contains("cache schema"));
}

// FastLED/fbuild#1009 — version-based daemon arbitration.

#[test]
fn older_cli_never_evicts_newer_daemon_regardless_of_mtime() {
    // The bug: a freshly-built OLDER binary (newer mtime) displacing a running
    // NEWER daemon. Must not restart even though cli_mtime > daemon_mtime.
    assert!(!should_restart_daemon("2.4.0", "2.5.0", 9999.0, 1.0));
    assert!(!should_restart_daemon("2.4.0", "2.4.1", 9999.0, 1.0));
}

#[test]
fn newer_cli_upgrades_the_daemon() {
    // CLI strictly newer → restart regardless of mtime.
    assert!(should_restart_daemon("2.5.0", "2.4.0", 1.0, 9999.0));
    assert!(should_restart_daemon("2.4.1", "2.4.0", 0.0, 0.0));
}

#[test]
fn same_version_restarts_only_on_newer_binary_mtime() {
    // Dev rebuild of the same version: restart iff the on-disk binary is newer.
    assert!(should_restart_daemon("2.4.0", "2.4.0", 200.0, 100.0));
    assert!(!should_restart_daemon("2.4.0", "2.4.0", 100.0, 200.0));
    assert!(!should_restart_daemon("2.4.0", "2.4.0", 100.0, 100.0));
    // No usable mtimes → don't churn.
    assert!(!should_restart_daemon("2.4.0", "2.4.0", 0.0, 0.0));
}

#[test]
fn unparseable_versions_fall_back_to_mtime() {
    assert!(should_restart_daemon("not-semver", "2.4.0", 200.0, 100.0));
    assert!(!should_restart_daemon("2.4.0", "garbage", 100.0, 200.0));
}

#[tokio::test]
async fn content_check_resolves_newer_mtime_without_hiding_different_images() {
    use std::io::{Read, Write};

    let image = tempfile::NamedTempFile::new().unwrap();
    let memo_dir = tempfile::tempdir().unwrap();
    std::fs::write(image.path(), b"running image bytes").unwrap();
    let sibling = SiblingDaemon {
        path: Some(image.path().to_string_lossy().into_owned()),
        mtime: 200.0,
    };
    let health = HealthResponseFull {
        status: "healthy".into(),
        uptime_seconds: 1.0,
        version: "2.4.0".into(),
        pid: 42,
        source_mtime: 100.0,
        source_exe: None,
        launched_by_broker: None,
    };
    assert!(should_restart_daemon(
        "2.4.0",
        "2.4.0",
        sibling.mtime,
        health.source_mtime
    ));

    for (remote_pid, remote_bytes, expected_match) in [
        (42, b"running image bytes".as_slice(), true),
        (42, b"different image bytes".as_slice(), false),
        (99, b"running image bytes".as_slice(), false),
    ] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let digest = blake3::hash(remote_bytes).to_hex().to_string();
        let response = format!(r#"{{"pid":{remote_pid},"blake3":"{digest}"}}"#);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let count = stream.read(&mut request).unwrap();
            assert!(String::from_utf8_lossy(&request[..count]).contains("/api/daemon/image-hash"));
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.len(),
                response
            );
            stream.write_all(reply.as_bytes()).unwrap();
        });
        let client = DaemonClient::with_port(port);
        assert_eq!(
            same_running_image(&client, &health, &sibling, memo_dir.path()).await,
            expected_match
        );
        server.join().unwrap();
    }
}

/// FastLED/fbuild#1360: when a daemon is alive but not answering, the spawn
/// failure must say so and name the recovery, rather than leaving the caller
/// with an error that reads like their sketch failed to compile.
#[test]
fn a_live_unresponsive_daemon_is_named_along_with_its_recovery() {
    let note = wedged_daemon_note(Some(4321));
    assert!(note.contains("4321"), "{note}");
    assert!(
        note.contains("fbuild daemon stop"),
        "the hint must point at the recovery, not just describe the problem: {note}"
    );
}

/// Without a live daemon of our own there is nothing to diagnose — and a guess
/// here would be worse than silence, because the spawn failure already carries
/// a correct version-mismatch explanation that the hint would talk over.
#[test]
fn no_live_daemon_produces_no_hint() {
    assert_eq!(wedged_daemon_note(None), "");
}

/// A busy daemon of another build that owns the cache root must be named,
/// not reported as an unhealthy daemon after three doomed spawns.
#[test]
fn foreign_root_owner_message_names_the_owner() {
    let claim = fbuild_paths::daemon_ownership::OwnerClaim {
        pid: 98258,
        exe: fbuild_core::path::NormalizedPath::new("/venv/bin/fbuild-daemon"),
        version: "2.5.44".to_string(),
        mode: "prod".to_string(),
        cache_root_key: "/c".to_string(),
        port: 60903,
    };
    // NormalizedPath renders host-native separators, so assert against the
    // same path the message will carry on any platform (Windows would turn
    // the unix literal below into backslashes and fail the match).
    let exe = claim.exe.display().to_string();
    let message = foreign_root_owner_message(&claim, 19142);
    assert!(
        message.contains(&exe),
        "the owner's executable must be named: {message}"
    );
    for needle in ["98258", "2.5.44", "60903", "19142", "No compilation"] {
        assert!(message.contains(needle), "{needle} missing from: {message}");
    }
}

/// FastLED/fbuild#2371: TCP read boundaries fall wherever they fall, so a
/// multi-byte character can straddle two writes. The stream decoder must hand
/// out `pass ✓`, not two replacement characters.
#[tokio::test]
async fn a_multibyte_character_split_across_tcp_writes_survives_the_stream_decoder() {
    use std::io::{Read, Write};

    // `✓` is [0xE2, 0x9C, 0x93]; the fake daemon stops after the first two bytes.
    let head = b"{\"type\":\"result\",\"message\":\"pass \xE2\x9C".as_slice();
    let tail = b"\x93\",\"success\":true,\"exit_code\":0}\n".as_slice();

    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0_u8; 4096];
        let _ = socket.read(&mut request).unwrap();
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
                  Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        for part in [head, tail] {
            socket
                .write_all(format!("{:x}\r\n", part.len()).as_bytes())
                .unwrap();
            socket.write_all(part).unwrap();
            socket.write_all(b"\r\n").unwrap();
            socket.flush().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        socket.write_all(b"0\r\n\r\n").unwrap();
        socket.flush().unwrap();
    });

    let client = DaemonClient::with_port(port);
    let response = client
        .client
        .get(format!("{}/api/build", client.base_url))
        .send()
        .await
        .expect("the fake daemon answers");
    assert!(response.status().is_success());

    let final_response = super::consume_event_stream(response.bytes_stream())
        .await
        .expect("the stream decodes");
    server.join().unwrap();

    let final_response = final_response.expect("a result event arrives");
    assert_eq!(final_response.message, "pass \u{2713}");
    assert!(final_response.success);
}

#[test]
fn capture_pio_env_for_project_survives_a_project_without_an_ini() {
    // The env-forwarding scan must never be the thing that fails a request: a
    // project with no platformio.ini (or an unparsable one) still yields the
    // plain PLATFORMIO_* snapshot instead of an error (FastLED/fbuild#2389).
    let dir = fbuild_paths::temp_subdir("fbuild-cli-pio-env-no-ini-2389");
    let env = capture_pio_env_for_project(&dir.to_string_lossy());
    assert!(
        !env.keys().any(|key| key.starts_with("PLATFORMIO_X")),
        "no made-up PLATFORMIO_ vars may appear: {env:?}"
    );
    assert!(
        env.keys()
            .all(|key| key.starts_with("PLATFORMIO_") || !key.contains("PLATFORMIO")),
        "forwarded keys are either PLATFORMIO_* or explicitly referenced: {env:?}"
    );
}

/// A port nothing listens on: a bind that is closed again gives the number
/// back while every later connect is refused at once.
fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    port
}

/// FastLED/fbuild#2640, through the retry loop rather than the helper: a
/// daemon that is gone at once must not spend the readiness budget of its
/// attempt, or the three attempts take `3 x readiness` (30 s by default) while
/// a later spawn works immediately. The spawner here reports a PID that never
/// existed, which is the fail-closed case `pid_is_alive` rejects, so the
/// attempt ends the moment the watchdog sees it.
#[tokio::test]
async fn a_daemon_that_is_gone_at_once_does_not_spend_the_readiness_budget() {
    let client = DaemonClient::with_port(closed_port());
    let started = tokio::time::Instant::now();
    let attempts = super::spawn_attempts(&client, || async { Ok(0_u32) })
        .await
        .expect("three attempts against a silent endpoint is not an error");
    let waited = started.elapsed();
    assert_eq!(attempts.healthy, None);
    assert!(
        attempts.died_early,
        "the loop must record that the daemon it spawned exited"
    );
    assert!(
        waited < std::time::Duration::from_secs(5),
        "the three attempts must cost the backoff only (0.5 s + 2 s), not \
         3 x the readiness budget, waited {waited:?}"
    );
}
