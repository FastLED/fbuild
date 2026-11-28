//! `containment_harness` roles that drive the spawn helper (FastLED/fbuild#2209).
//!
//! Both roles install containment and enable the helper the way the daemon
//! does, so the code under test is the production spawn path.

use std::io::Write;
use std::time::{Duration, Instant};

use fbuild_core::platform::process::{
    self, ChildStdio, ContainedStdioPlan, spawn_tokio_contained_planned,
};

fn setup() -> tokio::runtime::Runtime {
    process::init_containment("FBUILD-TEST").expect("init_containment");
    process::enable_spawn_helper();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
}

const NULL_STDIO: ContainedStdioPlan = ContainedStdioPlan {
    stdin: ChildStdio::Null,
    stdout: ChildStdio::Null,
    stderr: ChildStdio::Null,
};

fn sleeper(seconds: &str) -> tokio::process::Command {
    // allow-direct-spawn: harness builds the command; it is spawned through containment.
    let mut command = tokio::process::Command::new("sleep");
    command
        .arg(seconds)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
}

/// Start a helper-owned `sleep`, print `<self> <helper> <child>`, then idle so
/// the test can kill this process and watch the helper and child die.
pub(super) fn run_parent() {
    let runtime = setup();
    let child = runtime.block_on(async {
        spawn_tokio_contained_planned(&mut sleeper("120"), NULL_STDIO, false).expect("spawn")
    });
    assert!(
        child.spawned_by_helper(),
        "child was not started by the helper"
    );
    let helper = process::spawn_helper_pid().expect("helper pid");
    let line = format!(
        "{} {} {}\n",
        std::process::id(),
        helper,
        child.id().expect("child pid")
    );
    std::io::stdout()
        .write_all(line.as_bytes())
        .expect("write line");
    std::io::stdout().flush().ok();
    std::mem::forget(child);
    std::thread::sleep(Duration::from_secs(120));
}

/// Spawn, stdio, exit-code, timeout and kill checks through the helper.
pub(super) fn run_checks() {
    let runtime = setup();
    runtime.block_on(async {
        check_capture().await;
        check_stdin().await;
        check_missing_program().await;
        check_timeout().await;
        check_kill().await;
        check_concurrent().await;
    });
    assert!(
        process::spawn_helper_pid().is_some(),
        "helper stopped serving"
    );
    println!("OK");
}

async fn check_capture() {
    let dir = std::env::temp_dir();
    let out = fbuild_core::subprocess::run_command(
        &[
            "sh",
            "-c",
            "echo out; echo err >&2; pwd; echo \"$FBUILD_2209\"; exit 3",
        ],
        Some(&dir),
        Some(&[("FBUILD_2209", "env-ok")]),
        Some(Duration::from_secs(30)),
    )
    .await
    .expect("run_command");
    assert_eq!(out.exit_code, 3, "{out:?}");
    assert!(out.stderr.contains("err"), "{out:?}");
    let lines: Vec<&str> = out.stdout.lines().collect();
    assert_eq!(lines[0], "out", "{out:?}");
    let canonical = std::fs::canonicalize(&dir).expect("canonical temp dir");
    assert_eq!(std::path::Path::new(lines[1]), canonical, "{out:?}");
    assert_eq!(lines[2], "env-ok", "{out:?}");

    // Inherited environment reaches the child when no overlay is given.
    let out = fbuild_core::subprocess::run_command(
        &["sh", "-c", "echo \"$HOME\""],
        None,
        None,
        Some(Duration::from_secs(30)),
    )
    .await
    .expect("run_command");
    assert_eq!(out.stdout.trim(), std::env::var("HOME").unwrap_or_default());
}

async fn check_stdin() {
    let out = fbuild_core::subprocess::run_command_with_stdin(
        &["cat"],
        b"payload-2209",
        None,
        None,
        Some(Duration::from_secs(30)),
    )
    .await
    .expect("run_command_with_stdin");
    assert_eq!(out.stdout.trim(), "payload-2209");
}

async fn check_missing_program() {
    let error = fbuild_core::subprocess::run_command(
        &["/nonexistent/fbuild-2209-tool"],
        None,
        None,
        Some(Duration::from_secs(5)),
    )
    .await
    .expect_err("missing program must fail to spawn");
    assert!(error.to_string().contains("failed to spawn"), "{error}");
}

async fn check_timeout() {
    let started = Instant::now();
    let error = fbuild_core::subprocess::run_command(
        &["sh", "-c", "sleep 60 & wait"],
        None,
        None,
        Some(Duration::from_secs(1)),
    )
    .await
    .expect_err("command must time out");
    assert!(
        matches!(error, fbuild_core::FbuildError::Timeout(_)),
        "{error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "timeout did not stop the tree"
    );
}

async fn check_kill() {
    let mut child =
        spawn_tokio_contained_planned(&mut sleeper("60"), NULL_STDIO, false).expect("spawn");
    assert!(child.spawned_by_helper());
    let pid = child.id().expect("pid");
    child.kill().await.expect("kill");
    let status = child.wait().await.expect("wait after kill");
    assert_eq!(process::exit_code(status), -9, "{status:?}");
    assert!(
        child.id().is_none(),
        "reaped child must not report pid {pid}"
    );
}

async fn check_concurrent() {
    let runs = (0..16).map(|index| async move {
        let text = format!("run-{index}");
        fbuild_core::subprocess::run_command(
            &["echo", text.as_str()],
            None,
            None,
            Some(Duration::from_secs(30)),
        )
        .await
        .map(|out| (text, out.stdout))
    });
    for result in futures::future::join_all(runs).await {
        let (text, stdout) = result.expect("concurrent run");
        assert_eq!(stdout.trim(), text);
    }
}
