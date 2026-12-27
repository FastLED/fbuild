//! Tests for [`super::run_command_reporting`] (FastLED/fbuild#1971).
//!
//! The contract under test is the one `run_command` does not offer: after a
//! deadline fires, the child is stopped *and* both streams it already wrote
//! come back with the report. The fake children are shell scripts, so the
//! spawn-driven cells return early on Windows (same shape as
//! `fbuild-deploy`'s containment tests); the bounded-tail logic is covered
//! without a spawn.

use std::path::Path;
use std::time::Duration;

use super::*;

/// Install an executable script without ever exec'ing a file that is open for
/// writing (a sibling test thread forking mid-write would hit ETXTBSY).
fn write_script(path: &Path, body: &str) {
    let staging = path.with_extension("staging");
    std::fs::write(&staging, body).unwrap();
    crate::platform::fs::set_executable(&staging).unwrap();
    std::fs::rename(&staging, path).unwrap();
}

/// A child that exits 0 with output on both streams reports success and both
/// streams.
#[tokio::test]
async fn success_reports_both_streams() {
    if crate::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let script = tmp.path().join("ok.sh");
    write_script(
        &script,
        "#!/bin/sh\necho 'out line'\necho 'err line' >&2\nexit 0\n",
    );
    let report = run_command_reporting(
        &[script.to_str().unwrap()],
        Some(tmp.path()),
        None,
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    assert!(report.success(), "{report:?}");
    assert_eq!(report.exit_code, Some(0));
    assert!(!report.timed_out);
    assert_eq!(report.stdout.trim(), "out line");
    assert_eq!(report.stderr.trim(), "err line");
    assert!(!report.stdout_truncated);
}

/// A non-zero exit is data: the caller needs the code and the streams, not an
/// opaque error.
#[tokio::test]
async fn failure_keeps_the_exit_code_and_streams() {
    if crate::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let script = tmp.path().join("fail.sh");
    write_script(
        &script,
        "#!/bin/sh\necho 'compiling'\necho 'CMake Error: boom' >&2\nexit 2\n",
    );
    let report = run_command_reporting(
        &[script.to_str().unwrap()],
        None,
        None,
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    assert!(!report.success());
    assert_eq!(report.exit_code, Some(2));
    assert!(!report.timed_out);
    assert!(report.stderr.contains("CMake Error: boom"), "{report:?}");
}

/// The whole point: a child that outlives its budget is stopped, and the
/// output it produced before the deadline survives into the report.
#[tokio::test]
async fn timeout_stops_the_child_and_keeps_what_it_printed() {
    if crate::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let script = tmp.path().join("hang.sh");
    write_script(
        &script,
        "#!/bin/sh\necho 'before the deadline'\necho 'partial error' >&2\nsleep 30\n",
    );
    let started = std::time::Instant::now();
    let report = run_command_reporting(
        &[script.to_str().unwrap()],
        None,
        None,
        // The budget includes the spawn, and this child must start to print.
        // Tests in one process share a single spawning thread, where a spawn
        // was seen to queue for 2.1 s (FastLED/fbuild#2609).
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();
    assert!(report.timed_out, "{report:?}");
    assert_eq!(report.exit_code, None);
    assert!(!report.success());
    assert!(report.stdout.contains("before the deadline"), "{report:?}");
    assert!(report.stderr.contains("partial error"), "{report:?}");
    assert!(
        elapsed < Duration::from_secs(20),
        "timeout was not bounded: {elapsed:?}, spawn took {:?}",
        report.spawn_duration
    );
    // Where the wall time went is part of the report: without the spawn and
    // teardown halves a slow run cannot be attributed (FastLED/fbuild#2609).
    assert!(
        report.spawn_duration > Duration::ZERO,
        "spawn time was not recorded: {report:?}"
    );
    assert!(
        report.teardown_duration > Duration::ZERO,
        "teardown time was not recorded for a stopped child: {report:?}"
    );
    assert!(
        report.spawn_duration + report.teardown_duration <= elapsed,
        "the recorded halves exceed the wall time: {report:?} after {elapsed:?}"
    );
}

#[tokio::test]
async fn an_expired_budget_does_not_schedule_a_spawn() {
    let (sent, called) = tokio::sync::oneshot::channel();
    let report = report_child(
        move || {
            let _ = sent.send(());
            Err(std::io::Error::other("unexpected spawn"))
        },
        &["expired"],
        Duration::ZERO,
        STREAM_CAPTURE_LIMIT,
    )
    .await
    .unwrap();
    assert!(report.timed_out);
    assert!(called.await.is_err());
}

#[tokio::test]
async fn a_large_budget_does_not_overflow_the_clock() {
    let err = report_child(
        || Err(std::io::Error::other("expected spawn failure")),
        &["missing"],
        Duration::MAX,
        STREAM_CAPTURE_LIMIT,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("expected spawn failure"));
}

/// The deadline covers the spawn too: one stuck in the host must not hold the
/// caller past its budget (FastLED/fbuild#2609). The spawn here ends only when
/// the test lets it, so no wall-clock margin is involved.
#[tokio::test]
async fn a_stuck_spawn_times_out_instead_of_holding_the_caller() {
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let budget = Duration::from_millis(50);
    let pending = report_child(
        move || {
            let _ = released.blocking_recv();
            Err(std::io::Error::other("the spawn was waited for"))
        },
        &["stuck"],
        budget,
        STREAM_CAPTURE_LIMIT,
    );
    let report = tokio::time::timeout(Duration::from_secs(10), pending)
        .await
        .expect("the spawn held the caller past its deadline")
        .expect("a stuck spawn is a timeout, not a spawn error");
    drop(release);
    assert!(report.timed_out, "{report:?}");
    assert_eq!(report.exit_code, None);
    assert!(report.spawn_duration >= budget, "{report:?}");
    assert_eq!(report.teardown_duration, Duration::ZERO);
    assert!(report.stdout.is_empty() && report.stderr.is_empty());
}

/// Each stream is bounded to its tail, and the report still states how much
/// the child wrote (the truncation is visible, not silent).
#[tokio::test]
async fn streams_are_bounded_to_a_tail_and_report_the_total() {
    if crate::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let script = tmp.path().join("chatty.sh");
    write_script(
        &script,
        "#!/bin/sh\nprintf 'HEAD'\ni=0\nwhile [ $i -lt 200 ]; do printf '0123456789'; i=$((i+1)); done\nprintf 'TAIL'\n",
    );
    let report = run_command_reporting_with_limit(
        &[script.to_str().unwrap()],
        None,
        None,
        Duration::from_secs(30),
        64,
    )
    .await
    .unwrap();
    assert!(report.success(), "{report:?}");
    assert!(report.stdout_truncated, "{report:?}");
    assert_eq!(report.stdout_bytes, 4 + 2000 + 4);
    // The rendered string carries the layout's trailing newline; the retained
    // bytes are bounded at 64.
    assert!(
        report.stdout.trim_end_matches('\n').len() <= 64,
        "retained {} bytes",
        report.stdout.len()
    );
    assert!(
        report.stdout.trim_end().ends_with("TAIL"),
        "tail was not kept: {:?}",
        report.stdout
    );
}

/// A spawn that cannot even start is an error, not an empty success.
#[tokio::test]
async fn missing_program_is_an_error() {
    let tmp = tempfile::TempDir::new().unwrap();
    let missing = tmp.path().join("does-not-exist");
    let error = run_command_reporting(
        &[missing.to_str().unwrap()],
        None,
        None,
        Duration::from_secs(5),
    )
    .await
    .expect_err("a missing program must not report success");
    assert!(
        !matches!(error, crate::FbuildError::Timeout(_)),
        "{error:?}"
    );
}

/// A child that ends inside its budget records what the spawn cost and reports
/// no teardown, so a caller can tell a slow spawn from a slow child.
#[tokio::test]
async fn spawn_time_is_recorded_and_a_fast_child_needs_no_teardown() {
    if crate::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let script = tmp.path().join("quick.sh");
    write_script(&script, "#!/bin/sh\nexit 0\n");
    let report = run_command_reporting(
        &[script.to_str().unwrap()],
        None,
        None,
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    assert!(report.success(), "{report:?}");
    assert!(
        report.spawn_duration > Duration::ZERO,
        "spawn time was not recorded: {report:?}"
    );
    assert!(
        report.spawn_duration < Duration::from_secs(30),
        "spawn time exceeds the deadline it was measured against: {report:?}"
    );
    assert_eq!(
        report.teardown_duration,
        Duration::ZERO,
        "an exit within the budget has nothing to tear down: {report:?}"
    );
    assert!(
        !report.spawn_outlasted(Duration::from_secs(30)),
        "{report:?}"
    );
}

/// The flag the warning is keyed on: a spawn longer than the deadline means the
/// caller had already waited past its budget before the child ran.
#[test]
fn a_spawn_that_outlasted_the_deadline_is_flagged() {
    let report = CommandReport {
        stdout: String::new(),
        stderr: String::new(),
        exit_code: Some(0),
        timed_out: false,
        stdout_bytes: 0,
        stderr_bytes: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        spawn_duration: Duration::from_secs(3),
        teardown_duration: Duration::ZERO,
    };
    assert!(
        report.spawn_outlasted(Duration::from_millis(400)),
        "{report:?}"
    );
    assert!(
        !report.spawn_outlasted(Duration::from_secs(30)),
        "a spawn inside the deadline is not flagged: {report:?}"
    );
}
