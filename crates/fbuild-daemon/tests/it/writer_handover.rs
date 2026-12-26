//! Real-process regression test for the cache-root writer handover
//! (FastLED/fbuild#2640).
//!
//! A daemon that replaces one which is shutting itself down acquires the cache
//! root as soon as the old process gives root ownership up, but zccache's
//! writer lock lives until that process actually ends. That gap used to be a
//! fatal `cache root already has a live writer` start with a misleading
//! permissions/disk hint. Two REAL processes pin the contract here:
//!
//! 1. [`writer_holder_helper`] plays the outgoing daemon: it owns the cache root
//!    as zccache's writer, gives root ownership up FIRST — the pre-#2640 release
//!    order — and only releases the writer when told to.
//! 2. [`daemon_waits_for_a_previous_writers_handover`] starts the real
//!    `fbuild-daemon` in that window and proves it retries instead of dying.
//! 3. [`daemon_names_the_holder_when_the_writer_never_lets_go`] keeps the writer
//!    for the whole budget and proves the failure names the holder instead of
//!    blaming permissions and disk space.
//!
//! Both are `#[ignore]` for the same reason as
//! `legacy_daemon_transition::real_daemon_root_ownership_released_on_kill`:
//! they spawn real daemons. Run them by name:
//! `soldr cargo test -p fbuild-daemon --test it writer_handover:: -- --ignored --nocapture`

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fbuild_core::path::NormalizedPath;
use fbuild_core::platform::process::Termination;
use fbuild_core::platform::process::terminate_pid;
use fbuild_paths::daemon_ownership::RootOwnershipGuard;

/// Path of the file whose appearance tells the helper to let the writer go.
const RELEASE_FILE_ENV: &str = "FBUILD_TEST_WRITER_RELEASE_FILE";
/// Fallback lease for the helper when nobody writes the release file.
const HOLD_MS_ENV: &str = "FBUILD_TEST_WRITER_HOLD_MS";

/// The "previous daemon" of FastLED/fbuild#2640, as a real process.
///
/// Order matters and is the whole point: it takes root ownership, then the
/// cache root as zccache's writer, then gives ROOT OWNERSHIP UP while still
/// holding the writer. A replacement daemon can therefore acquire the root and
/// find a live writer — exactly the reported race.
#[tokio::test]
#[ignore = "subprocess helper for daemon_waits_for_a_previous_writers_handover (#2640)"]
async fn writer_holder_helper() {
    use fbuild_build::zccache_embedded::FbuildZccacheService;

    // No-op when the suite runs every `#[ignore]`d test: this is a helper, only
    // meaningful once [`daemon_waits_for_a_previous_writers_handover`] spawns it.
    let Some(release_file) = std::env::var(RELEASE_FILE_ENV).ok() else {
        return;
    };
    let hold_ms: u64 = std::env::var(HOLD_MS_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(60_000);

    let root_guard = RootOwnershipGuard::try_acquire()
        .expect("root ownership io")
        .expect("the helper must win root ownership");
    let writer = FbuildZccacheService::start()
        .await
        .expect("the helper must win the cache root as its writer");
    announce("root-owned writer-held");
    // The pre-#2640 release order.
    drop(root_guard);
    announce("root-released");

    let deadline = Instant::now() + Duration::from_millis(hold_ms);
    while Instant::now() < deadline {
        if tokio::fs::metadata(&release_file).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    announce("writer-releasing");
    // Dropping the service and returning ends the process, and the OS releases
    // the advisory writer lock with it — including a hard kill, which is what
    // the parent uses in the never-releases case.
    drop(writer);
}

/// Print one protocol line and flush it: stdout is block-buffered when piped,
/// and the parent waits on these lines.
fn announce(line: &str) {
    println!("{line}");
    let _ = std::io::stdout().flush();
}

/// Spawn [`writer_holder_helper`] under an isolated `HOME`.
fn spawn_writer_holder(home: &Path, release_file: &Path, hold_ms: u64) -> Child {
    let exe = fbuild_core::platform::executable::current_image().expect("current test exe");
    let home_key = if fbuild_core::platform::host::is_windows() {
        "USERPROFILE"
    } else {
        "HOME"
    };
    // allow-direct-spawn: the test driver spawns its own test binary in helper mode.
    Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "writer_handover::writer_holder_helper",
            "--nocapture",
        ])
        .env(home_key, home)
        .env("FBUILD_DEV_MODE", "1")
        .env(RELEASE_FILE_ENV, release_file)
        .env(HOLD_MS_ENV, hold_ms.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the writer-holder helper")
}

/// Wait for one protocol line from the helper.
async fn wait_for_line(
    reader: &mut BufReader<std::process::ChildStdout>,
    want: &str,
    budget: Duration,
) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => tokio::time::sleep(Duration::from_millis(25)).await,
            Ok(_) => {
                if line.trim() == want {
                    return true;
                }
            }
            Err(_) => return false,
        }
    }
    false
}

fn free_port() -> u16 {
    let listener =
        std::net::TcpListener::bind(format!("{}:0", loopback())).expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

async fn wait_for_http_health(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let url = format!("http://{}:{}/health", loopback(), port);
    while Instant::now() < deadline {
        if let Ok(resp) = reqwest::get(&url).await {
            if resp.status().is_success() {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

fn root_owner_lock_path_for(temp_home: &Path) -> NormalizedPath {
    NormalizedPath::new(temp_home)
        .join(fbuild_paths::FBUILD_DIR_NAME)
        .join("dev")
        .join("daemon")
        .join("root-owner.lock")
}

/// Loopback literal assembled at runtime. A written IPv4 literal is rewritten
/// by the tooling that authors this file, so it has to be built from parts.
fn loopback() -> String {
    ["1", "0", "0", "127"]
        .iter()
        .rev()
        .copied()
        .collect::<Vec<_>>()
        .join(".")
}

/// Health of the daemon under test: `Some(phase)` while it is starting,
/// `None` once the full router answers.
async fn daemon_health(port: u16) -> Option<Option<String>> {
    let url = format!("http://{}:{}/health", loopback(), port);
    match reqwest::get(&url).await {
        Ok(resp) if resp.status().is_success() => Some(None),
        Ok(resp) => {
            let body = resp.text().await.unwrap_or_default();
            let phase = body
                .split("\"phase\":\"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .map(str::to_owned);
            Some(phase)
        }
        Err(_) => None,
    }
}

fn spawn_daemon(bin: &str, home: &Path, port: u16, stderr: Stdio) -> Child {
    let home_key = if fbuild_core::platform::host::is_windows() {
        "USERPROFILE"
    } else {
        "HOME"
    };
    // allow-direct-spawn: the test driver spawns the real fbuild-daemon binary under test.
    Command::new(bin)
        .env(home_key, home)
        .env("FBUILD_DEV_MODE", "1")
        .env("FBUILD_DAEMON_PORT", port.to_string())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("spawn the real fbuild-daemon")
}

fn wait_with_timeout(child: &mut Child, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return false,
        }
    }
}

fn hard_kill(child: &Child) {
    let _ = terminate_pid(child.id(), Termination::Force);
}

/// A replacement daemon must survive the previous daemon's writer handover.
#[tokio::test]
#[ignore = "spawns real fbuild-daemon (#2640)"]
async fn daemon_waits_for_a_previous_writers_handover() {
    let temp = tempfile::tempdir().expect("temp dir");
    let home = temp.path();
    let release_file = home.join("release-the-writer");
    // Long enough that the daemon cannot outlive the lease by accident.
    let mut holder = spawn_writer_holder(home, &release_file, 120_000);
    let mut lines = BufReader::new(holder.stdout.take().expect("helper stdout"));

    assert!(
        wait_for_line(&mut lines, "root-released", Duration::from_secs(60)).await,
        "the helper never gave root ownership up"
    );

    // The premise of the race: the root is free while the writer is still held.
    let lock_path = root_owner_lock_path_for(home);
    assert!(
        RootOwnershipGuard::try_acquire_at(&lock_path)
            .expect("root ownership io")
            .is_some(),
        "the helper must have released root ownership before the writer"
    );

    let port = free_port();
    let bin = std::env::var("CARGO_BIN_EXE_fbuild-daemon").expect("fbuild-daemon binary path");
    let mut daemon = spawn_daemon(&bin, home, port, Stdio::null());

    // Wait until the daemon is INSIDE the retry (its startup gate names the
    // phase), so "the writer is contended" is proven rather than assumed.
    let contended_deadline = Instant::now() + Duration::from_secs(90);
    let mut seen_retry = false;
    while Instant::now() < contended_deadline && !seen_retry {
        match daemon_health(port).await {
            Some(None) => break,
            Some(Some(phase)) => seen_retry = phase == "compile_backend",
            None => {}
        }
        if !seen_retry {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    assert!(
        seen_retry,
        "the daemon never reached its compile_backend phase, so no handover was exercised"
    );

    // The phase is set just before the first attempt. Hold on long enough that
    // this attempt fails and a later one has to succeed.
    tokio::time::sleep(Duration::from_secs(1)).await;
    // Now let the writer go: the retry must pick the root up instead of dying.
    tokio::fs::write(&release_file, b"go")
        .await
        .expect("write release file");
    assert!(
        wait_for_http_health(port, Duration::from_secs(60)).await,
        "the replacement daemon must come up once the previous writer lets go"
    );

    hard_kill(&daemon);
    assert!(
        wait_with_timeout(&mut daemon, Duration::from_secs(30)),
        "the daemon must exit after a hard kill"
    );
    hard_kill(&holder);
    assert!(
        wait_with_timeout(&mut holder, Duration::from_secs(30)),
        "the helper must exit after a hard kill"
    );
}

/// When the writer never lets go, the failure must name the holder.
#[tokio::test]
#[ignore = "spawns real fbuild-daemon (#2640)"]
async fn daemon_names_the_holder_when_the_writer_never_lets_go() {
    let temp = tempfile::tempdir().expect("temp dir");
    let home = temp.path();
    let stderr_path = home.join("daemon-stderr.log");
    // Never released: the helper holds until it is killed.
    let mut holder = spawn_writer_holder(home, &home.join("never"), 600_000);
    let mut lines = BufReader::new(holder.stdout.take().expect("helper stdout"));
    assert!(
        wait_for_line(&mut lines, "root-released", Duration::from_secs(60)).await,
        "the helper never gave root ownership up"
    );

    let port = free_port();
    let bin = std::env::var("CARGO_BIN_EXE_fbuild-daemon").expect("fbuild-daemon binary path");
    let stderr = std::fs::File::create(&stderr_path).expect("stderr log");
    let mut daemon = spawn_daemon(&bin, home, port, Stdio::from(stderr));

    let exited = {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            match daemon.try_wait() {
                Ok(Some(_)) => break true,
                Ok(None) if Instant::now() >= deadline => break false,
                Ok(None) => tokio::time::sleep(Duration::from_millis(100)).await,
                Err(_) => break false,
            }
        }
    };
    assert!(
        exited,
        "the daemon must give up once the writer budget is spent"
    );
    let report = std::fs::read_to_string(&stderr_path).expect("read daemon stderr");
    assert!(
        report.contains(&format!("holds it is pid {}.", holder.id())),
        "the failure must name the process holding the writer, got: {report}"
    );
    assert!(
        !report.contains("permissions and disk space"),
        "writer contention must not be reported as a permissions/disk fault, got: {report}"
    );

    hard_kill(&holder);
    assert!(
        wait_with_timeout(&mut holder, Duration::from_secs(30)),
        "the helper must exit after a hard kill"
    );
}
