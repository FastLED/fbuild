//! Integration tests for the `fbuild ci` subcommand (FastLED/fbuild#242).
//!
//! These spawn the compiled `fbuild` binary and assert the clap surface:
//! `--help` documents the PIO-compatible flags and required-arg validation
//! produces usage errors. The inline parse tests in `main.rs::ci_tests`
//! cover positive-parse + mutual-exclusion contracts at unit-test speed.

use fbuild_test_support::daemon_isolation::keep_real_stores;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Run a `Command` with a hard wall-clock budget (FastLED/fbuild#806).
///
/// `Command::output()` blocks indefinitely if the spawned process wedges
/// (e.g. a regression in clap parsing → infinite loop). 10 s is overkill
/// for `--help` / argument-validation paths, but keeps the test runner
/// from sitting on its 6 h job budget if the CLI ever does wedge.
///
/// stdout/stderr must be piped explicitly: `spawn()` inherits the parent
/// streams by default, so without this `wait_with_output()` reports an
/// empty stdout and the `--help`-content assertions panic spuriously.
/// `Command::output()` pipes for you; `spawn()` does not.
fn run_cli_or_timeout(mut cmd: Command) -> Output {
    let budget = Duration::from_secs(10);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn fbuild");
    let deadline = Instant::now() + budget;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                return child.wait_with_output().expect("wait_with_output");
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("fbuild child did not exit within {budget:?} — #806 timeout");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("try_wait error: {e}"),
        }
    }
}

#[test]
fn ci_help_lists_pio_compat_flags() {
    let bin = std::env::var("CARGO_BIN_EXE_fbuild").expect("fbuild binary path");
    // allow-direct-spawn: integration test driver invoking the compiled fbuild binary.
    let mut cmd = Command::new(bin);
    cmd.args(["ci", "--help"]);
    let output = run_cli_or_timeout(cmd);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "ci --help should exit 0\nstdout: {}\nstderr: {}",
        stdout,
        stderr
    );
    for needle in [
        "--board",
        "--lib",
        "--project-conf",
        "--keep-build-dir",
        "--build-dir",
    ] {
        assert!(
            stdout.contains(needle),
            "help should document {}. got:\n{}",
            needle,
            stdout
        );
    }
}

#[test]
fn ci_without_board_is_a_usage_error() {
    let bin = std::env::var("CARGO_BIN_EXE_fbuild").expect("fbuild binary path");
    // allow-direct-spawn: integration test driver.
    let mut cmd = Command::new(bin);
    cmd.args(["ci", "examples/Blink/Blink.ino"]);
    let output = run_cli_or_timeout(cmd);

    assert!(
        !output.status.success(),
        "ci without --board must exit non-zero.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn ci_without_sketches_is_a_usage_error() {
    let bin = std::env::var("CARGO_BIN_EXE_fbuild").expect("fbuild binary path");
    // allow-direct-spawn: integration test driver.
    let mut cmd = Command::new(bin);
    cmd.args(["ci", "--board", "uno"]);
    let output = run_cli_or_timeout(cmd);

    assert!(
        !output.status.success(),
        "ci with no positional sketches must exit non-zero.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

/// Exercise the production CLI, without the test harness installing its own
/// compile backend (#2760). Both stages start with a fresh project directory.
#[test]
#[ignore = "requires the AVR toolchain and a matching sibling fbuild-daemon binary"]
fn batch_commands_compile_both_stages() {
    let root = tempfile::tempdir().expect("temporary project root");
    for name in ["first", "second"] {
        let project = root.path().join(name);
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(
            project.join("platformio.ini"),
            "[env:uno]\nplatform = atmelavr\nboard = uno\nframework = arduino\n",
        )
        .unwrap();
    }
    for (command, first, second) in [
        ("ci", "first", "second"),
        ("compile-many", "second", "first"),
    ] {
        for name in [first, second] {
            std::fs::write(
                root.path().join(name).join("src/main.cpp"),
                format!("#include <Arduino.h>\nvoid setup() {{ Serial.begin(9600); Serial.print(\"{command}-{name}\"); }}\nvoid loop() {{}}\n"),
            )
            .unwrap();
        }
        // allow-direct-spawn: real production CLI with a developer daemon.
        let mut fbuild = Command::new(env!("CARGO_BIN_EXE_fbuild"));
        keep_real_stores(&mut fbuild);
        let output = fbuild
            .env("FBUILD_DEV_MODE", "1")
            .current_dir(root.path())
            .args([command, "--board", "uno", first, second])
            .output()
            .expect("spawn fbuild");
        let log = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{command} failed: {log}");
        for (stage, name) in [("stage1", first), ("stage2", second)] {
            assert!(
                log.lines()
                    .any(|line| line.contains(&format!("[{stage}] OK")) && line.contains(name)),
                "{log}"
            );
            let dir = fbuild_paths::BuildLayout::new(
                root.path().join(name),
                "uno".into(),
                fbuild_core::BuildProfile::Release,
            )
            .resolve();
            assert!(dir.join("firmware.elf").is_file(), "{dir:?}: {log}");
        }
    }
}
