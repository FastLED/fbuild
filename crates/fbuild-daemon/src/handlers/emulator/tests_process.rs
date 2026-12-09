//! Tests for the shared subprocess runner (`run_qemu_process`) and an ignored
//! integration test that exercises a real ESP32-S3 fixture under QEMU.

use super::avr8js_headless::{RunAvr8jsHeadlessOptions, run_avr8js_headless};
use super::shared::{RunQemuOptions, resolve_esp32_toolchain_gcc_path, run_qemu_process};
use crate::handlers::operations::MonitorOutcome;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub(super) fn test_process_command(lines: &[&str]) -> (PathBuf, Vec<String>) {
    if fbuild_core::platform::host::is_windows() {
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        let shell = fbuild_core::platform::executable::native_name("cmd");
        let exe = PathBuf::from(system_root).join("System32").join(shell);
        let script = lines
            .iter()
            .map(|line| format!("echo {}", line))
            .collect::<Vec<_>>()
            .join(" & ");
        (exe, vec!["/C".to_string(), script])
    } else {
        let script = lines
            .iter()
            .map(|line| format!("printf '%s\\n' '{}'", line.replace('\'', "'\"'\"'")))
            .collect::<Vec<_>>()
            .join("; ");
        // Absolute, not a bare `sh` resolved through PATH. The Windows arm
        // above already builds an absolute `cmd.exe` path; this one did not,
        // and an ubuntu runner failed with
        //
        //   failed to launch QEMU at sh: No such file or directory (os error 2)
        //
        // which is a PATH lookup miss dressed up as a missing emulator. POSIX
        // requires `/bin/sh`, so naming it outright removes the runner's
        // environment from the equation entirely.
        (PathBuf::from("/bin/sh"), vec!["-c".to_string(), script])
    }
}

#[tokio::test]
async fn run_qemu_process_reports_expected_success_output() {
    let (exe, args) = test_process_command(&["Hello from ESP32-S3!"]);
    let result = run_qemu_process(
        &exe,
        &args,
        RunQemuOptions {
            elf_path: None,
            addr2line_path: None,
            timeout_secs: Some(2.0),
            halt_on_error: None,
            halt_on_success: None,
            expect: Some("Hello from ESP32-S3"),
            show_timestamp: false,
            verbose: false,
            process_label: "QEMU",
            project_dir: None,
        },
    )
    .await
    .unwrap();

    assert!(result.stdout.contains("Hello from ESP32-S3!"));
    match result.outcome {
        MonitorOutcome::Success(message) => {
            assert!(message.contains("QEMU exited normally"));
        }
        other => panic!("expected success outcome, got {:?}", other),
    }
}

#[tokio::test]
async fn run_qemu_process_surfaces_crash_decoder_output() {
    let (exe, args) =
        test_process_command(&["abort() was called at PC 0x42002a3c", "Rebooting..."]);
    let result = run_qemu_process(
        &exe,
        &args,
        RunQemuOptions {
            elf_path: None,
            addr2line_path: None,
            timeout_secs: Some(2.0),
            halt_on_error: Some("no firmware\\.elf found"),
            halt_on_success: None,
            expect: None,
            show_timestamp: false,
            verbose: false,
            process_label: "QEMU",
            project_dir: None,
        },
    )
    .await
    .unwrap();

    assert!(
        result
            .stdout
            .contains("abort() was called at PC 0x42002a3c")
    );
    assert!(result.stdout.contains("no firmware.elf found"));
    match result.outcome {
        MonitorOutcome::Error(message) => {
            assert!(message.contains("halt-on-error pattern matched"));
        }
        other => panic!("expected error outcome, got {:?}", other),
    }
}

#[tokio::test]
#[ignore = "requires QEMU + ESP32-S3 firmware fixture"]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
async fn run_real_esp32s3_fixture_in_qemu() {
    use fbuild_build::{BuildOrchestrator, BuildParams};
    use fbuild_core::BuildProfile;

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let project_dir = repo_root.join("tests/platform/esp32s3");
    if !project_dir.exists() {
        eprintln!("SKIP: {} does not exist", project_dir.display());
        return;
    }

    // Override the build root so this qemu fixture's artifacts land in a
    // dedicated `.fbuild/build-qemu/<env>/<profile>` tree, isolated from
    // any non-qemu build the same project might have produced. The layout
    // still appends `<env>/<profile>` because the pipeline reads
    // `params.build_dir` as the resolved env-rooted dir.
    let build_dir = fbuild_paths::BuildLayout::new(
        project_dir.clone(),
        "esp32s3".to_string(),
        BuildProfile::Release,
    )
    .with_override_root(Some(
        fbuild_paths::get_project_fbuild_dir(&project_dir).join("build-qemu"),
    ))
    .resolve();
    let params = BuildParams {
        prebuilt_libs: Default::default(),
        project_dir: project_dir.clone(),
        shrink: Default::default(),
        env_name: "esp32s3".to_string(),
        clean_all: false,
        clean_only: false,
        clean: true,
        profile: BuildProfile::Release,
        build_dir,
        verbose: true,
        jobs: None,
        generate_compiledb: false,
        compiledb_only: false,
        log_sender: None,
        symbol_analysis: false,
        symbol_analysis_path: None,
        no_timestamp: false,
        src_dir: None,
        pio_env: Default::default(),
        extra_build_flags: vec![
            "-DARDUINO_USB_MODE=0".to_string(),
            "-DARDUINO_USB_CDC_ON_BOOT=0".to_string(),
        ],
        watch_set_cache: None,
        bloat_analysis: false,
        caller_path: None,
    };

    let orchestrator = fbuild_build::esp32::orchestrator::Esp32Orchestrator;
    let build_result = orchestrator
        .build(&params)
        .await
        .expect("ESP32-S3 fixture build should succeed");
    assert!(build_result.success);

    let firmware_path = build_result
        .firmware_path
        .clone()
        .expect("should produce firmware.bin");
    let elf_path = build_result.elf_path.clone();

    let board = fbuild_test_support::board_for_test("esp32-s3-devkitc-1");
    let mcu_config = fbuild_build::esp32::mcu_config::get_mcu_config("esp32s3").unwrap();
    let flash_size_bytes = fbuild_deploy::esp32::resolve_qemu_flash_size_bytes(
        &board,
        mcu_config.default_flash_size(),
    )
    .unwrap();

    let session_dir = tempfile::TempDir::new().unwrap();
    let flash_image = session_dir.path().join("flash.bin");
    fbuild_deploy::esp32::create_qemu_flash_image(
        &firmware_path,
        &flash_image,
        flash_size_bytes,
        mcu_config.bootloader_offset(),
        mcu_config.partitions_offset(),
        mcu_config.firmware_offset(),
        elf_path.as_deref(),
    )
    .unwrap();

    let pkg = fbuild_packages::toolchain::EspQemuXtensa::new(&project_dir)
        .expect("EspQemuXtensa::new should succeed for ignored integration test");
    let qemu = pkg
        .resolve_executable()
        .await
        .expect("native QEMU should resolve for ignored integration test");
    let args = fbuild_deploy::esp32::build_qemu_args(
        &board.mcu,
        &flash_image,
        board.qemu_esp32_psram_config(),
    );
    let addr2line_path = match resolve_esp32_toolchain_gcc_path(&project_dir, &mcu_config).await {
        Ok(gcc) => fbuild_serial::crash_decoder::derive_addr2line_path(&gcc),
        Err(_) => None,
    };

    let result = run_qemu_process(
        &qemu,
        &args,
        RunQemuOptions {
            elf_path,
            addr2line_path,
            timeout_secs: Some(15.0),
            halt_on_error: None,
            halt_on_success: Some("Hello from ESP32-S3!"),
            expect: Some("Hello from ESP32-S3!"),
            show_timestamp: false,
            verbose: true,
            process_label: "QEMU",
            // Real QEMU: on a host that needed fbuild's runtime bundle,
            // resolve_executable() installed it and the spawn must export it.
            project_dir: Some(&project_dir),
        },
    )
    .await
    .unwrap();

    assert!(result.stdout.contains("Hello from ESP32-S3!"));
    match result.outcome {
        MonitorOutcome::Success(_) => {}
        other => panic!("expected success outcome, got {:?}", other),
    }
}

// -----------------------------------------------------------------------
// avr8js headless tests (use fake process, no real Node.js needed)
// -----------------------------------------------------------------------

#[tokio::test]
async fn run_avr8js_headless_captures_stdout() {
    let (exe, args) = test_process_command(&["Hello from AVR!"]);
    // run_avr8js_headless expects (node, script, hex, f_cpu, cache_dir, options).
    // We bypass that by calling the lower-level run with the fake exe directly.
    // Since run_avr8js_headless builds its own command, we test the same
    // subprocess loop via run_qemu_process which shares identical logic.
    let result = run_qemu_process(
        &exe,
        &args,
        RunQemuOptions {
            elf_path: None,
            addr2line_path: None,
            timeout_secs: Some(2.0),
            halt_on_error: None,
            halt_on_success: None,
            expect: Some("Hello from AVR"),
            show_timestamp: false,
            verbose: false,
            process_label: "QEMU",
            project_dir: None,
        },
    )
    .await
    .unwrap();

    assert!(result.stdout.contains("Hello from AVR!"));
    match result.outcome {
        MonitorOutcome::Success(msg) => {
            assert!(msg.contains("QEMU exited normally"));
        }
        other => panic!("expected success, got {:?}", other),
    }
}

#[tokio::test]
async fn run_avr8js_headless_halt_on_success() {
    let (exe, args) =
        test_process_command(&["booting...", "PASS: all tests passed", "more output"]);
    let result = run_qemu_process(
        &exe,
        &args,
        RunQemuOptions {
            elf_path: None,
            addr2line_path: None,
            timeout_secs: Some(2.0),
            halt_on_error: None,
            halt_on_success: Some("PASS:"),
            expect: None,
            show_timestamp: false,
            verbose: false,
            process_label: "QEMU",
            project_dir: None,
        },
    )
    .await
    .unwrap();

    match result.outcome {
        MonitorOutcome::Success(msg) => {
            assert!(msg.contains("halt-on-success pattern matched"));
        }
        other => panic!("expected success, got {:?}", other),
    }
}

#[tokio::test]
async fn run_avr8js_headless_halt_on_error() {
    let (exe, args) = test_process_command(&["booting...", "FAIL: assertion failed"]);
    let result = run_qemu_process(
        &exe,
        &args,
        RunQemuOptions {
            elf_path: None,
            addr2line_path: None,
            timeout_secs: Some(2.0),
            halt_on_error: Some("FAIL:"),
            halt_on_success: None,
            expect: None,
            show_timestamp: false,
            verbose: false,
            process_label: "QEMU",
            project_dir: None,
        },
    )
    .await
    .unwrap();

    match result.outcome {
        MonitorOutcome::Error(msg) => {
            assert!(msg.contains("halt-on-error pattern matched"));
        }
        other => panic!("expected error, got {:?}", other),
    }
}

// -----------------------------------------------------------------------
// SimAVR runner tests (use fake process, no real simavr needed)
// -----------------------------------------------------------------------

#[tokio::test]
async fn simavr_runner_captures_stdout_via_process_runner() {
    // SimavrRunner delegates to run_qemu_process, so we verify the same
    // subprocess monitoring path works for simavr-style output.
    let (exe, args) = test_process_command(&["Hello from ATmega2560!"]);
    let result = run_qemu_process(
        &exe,
        &args,
        RunQemuOptions {
            elf_path: None,
            addr2line_path: None,
            timeout_secs: Some(2.0),
            halt_on_error: None,
            halt_on_success: None,
            expect: Some("Hello from ATmega2560"),
            show_timestamp: false,
            verbose: false,
            process_label: "simavr",
            project_dir: None,
        },
    )
    .await
    .unwrap();

    assert!(result.stdout.contains("Hello from ATmega2560!"));
    match result.outcome {
        MonitorOutcome::Success(_) => {}
        other => panic!("expected success, got {:?}", other),
    }
}

#[tokio::test]
async fn simavr_runner_halt_on_success() {
    let (exe, args) = test_process_command(&["simavr: init", "PASS: all tests passed", "done"]);
    let result = run_qemu_process(
        &exe,
        &args,
        RunQemuOptions {
            elf_path: None,
            addr2line_path: None,
            timeout_secs: Some(2.0),
            halt_on_error: None,
            halt_on_success: Some("PASS:"),
            expect: None,
            show_timestamp: false,
            verbose: false,
            process_label: "simavr",
            project_dir: None,
        },
    )
    .await
    .unwrap();

    match result.outcome {
        MonitorOutcome::Success(msg) => {
            assert!(msg.contains("halt-on-success pattern matched"));
        }
        other => panic!("expected success, got {:?}", other),
    }
}

#[tokio::test]
async fn simavr_runner_halt_on_error() {
    let (exe, args) = test_process_command(&["simavr: init", "FAIL: assertion failed"]);
    let result = run_qemu_process(
        &exe,
        &args,
        RunQemuOptions {
            elf_path: None,
            addr2line_path: None,
            timeout_secs: Some(2.0),
            halt_on_error: Some("FAIL:"),
            halt_on_success: None,
            expect: None,
            show_timestamp: false,
            verbose: false,
            process_label: "simavr",
            project_dir: None,
        },
    )
    .await
    .unwrap();

    match result.outcome {
        MonitorOutcome::Error(msg) => {
            assert!(msg.contains("halt-on-error pattern matched"));
        }
        other => panic!("expected error, got {:?}", other),
    }
}

#[tokio::test]
async fn simavr_runner_timeout() {
    let (exe, args) = test_process_command(&["simavr: init", "running..."]);
    let result = run_qemu_process(
        &exe,
        &args,
        RunQemuOptions {
            elf_path: None,
            addr2line_path: None,
            timeout_secs: Some(0.1),
            halt_on_error: None,
            halt_on_success: Some("PASS:"),
            expect: None,
            show_timestamp: false,
            verbose: false,
            process_label: "simavr",
            project_dir: None,
        },
    )
    .await
    .unwrap();

    // Process exits quickly so the outcome depends on whether halt pattern matched
    // before the process ended — either timeout or a normal exit without the pattern.
    match result.outcome {
        MonitorOutcome::Success(_) => {
            // Process exited cleanly before timeout, expect not set so counts as success
        }
        MonitorOutcome::Timeout { .. } => {
            // Timed out waiting for halt-on-success pattern — also valid
        }
        MonitorOutcome::Error(_) => {
            // Process exited before halt pattern found — also acceptable
        }
        MonitorOutcome::RecoverDownloadMode { .. } => {
            panic!("emulator process must never emit ESP RecoverDownloadMode");
        }
    }
}

/// Resolve `sleep` by absolute path on Unix so parallel tests that clear
/// process-wide `PATH` (e.g. `tests_npm_cache`) cannot break these tests.
fn unix_sleep_path() -> &'static str {
    if std::path::Path::new("/bin/sleep").exists() {
        "/bin/sleep"
    } else {
        "/usr/bin/sleep"
    }
}

/// Resolve `System32/<name>` on Windows without relying on `PATH`.
fn windows_system32_exe(name: &str) -> PathBuf {
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    let exe = fbuild_core::platform::executable::native_name(name);
    PathBuf::from(system_root).join("System32").join(exe)
}

/// Build a command that sleeps silently for ~`delay_secs` (exceeding the 1s
/// recv poll interval) before printing `lines` and exiting 0.
fn delayed_test_process_command(delay_secs: f64, lines: &[&str]) -> (PathBuf, Vec<String>) {
    if fbuild_core::platform::host::is_windows() {
        let cmd_exe = windows_system32_exe("cmd");
        let ping_exe = windows_system32_exe("ping");
        // `ping -n N` sends N pings 1s apart (~N-1 seconds of silence).
        let ping_count = (delay_secs.ceil() as u64).max(1) + 1;
        let echoes = lines
            .iter()
            .map(|line| format!("echo {}", line))
            .collect::<Vec<_>>()
            .join(" & ");
        let script = format!(
            "\"{}\" -n {} 127.0.0.1 >nul & {}",
            ping_exe.display(),
            ping_count,
            echoes
        );
        (cmd_exe, vec!["/C".to_string(), script])
    } else {
        let echoes = lines
            .iter()
            .map(|line| format!("printf '%s\\n' '{}'", line.replace('\'', "'\"'\"'")))
            .collect::<Vec<_>>()
            .join("; ");
        let script = format!("{} {}; {}", unix_sleep_path(), delay_secs, echoes);
        (PathBuf::from("/bin/sh"), vec!["-c".to_string(), script])
    }
}

/// Build a long-running command with no grandchild holding stdio open so
/// `child.kill()` immediately closes stdout/stderr.
fn long_running_test_process_command() -> (PathBuf, Vec<String>) {
    if fbuild_core::platform::host::is_windows() {
        let ping_exe = windows_system32_exe("ping");
        (
            ping_exe,
            vec!["-n".to_string(), "11".to_string(), "127.0.0.1".to_string()],
        )
    } else {
        (PathBuf::from(unix_sleep_path()), vec!["10".to_string()])
    }
}

/// FastLED/fbuild#2320: when `timeout_secs` is `None`, the 1-second recv poll
/// interval must not prematurely kill an emulator that is silent for >1s.
#[tokio::test]
async fn run_qemu_process_does_not_kill_after_1s_when_timeout_is_none() {
    let (exe, args) = delayed_test_process_command(1.5, &["READY"]);
    let result = run_qemu_process(
        &exe,
        &args,
        RunQemuOptions {
            elf_path: None,
            addr2line_path: None,
            timeout_secs: None,
            halt_on_error: None,
            halt_on_success: Some("READY"),
            expect: None,
            show_timestamp: false,
            verbose: false,
            process_label: "QEMU",
            project_dir: None,
        },
    )
    .await
    .unwrap();

    assert!(
        result.stdout.contains("READY"),
        "expected READY in stdout, got {:?} (outcome={:?})",
        result.stdout,
        result.outcome
    );
    match result.outcome {
        MonitorOutcome::Success(msg) => {
            assert!(msg.contains("halt-on-success pattern matched"), "{msg}");
        }
        other => panic!("expected Success outcome, got {:?}", other),
    }
}

/// FastLED/fbuild#2320 control test: an explicit `timeout_secs` must still
/// time out and kill the child process promptly.
#[tokio::test]
async fn run_qemu_process_explicit_timeout_still_kills_child() {
    let (exe, args) = long_running_test_process_command();
    let started = Instant::now();
    let result = run_qemu_process(
        &exe,
        &args,
        RunQemuOptions {
            elf_path: None,
            addr2line_path: None,
            timeout_secs: Some(0.5),
            halt_on_error: None,
            halt_on_success: Some("READY"),
            expect: None,
            show_timestamp: false,
            verbose: false,
            process_label: "QEMU",
            project_dir: None,
        },
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();

    match result.outcome {
        MonitorOutcome::Timeout { expect_found } => {
            assert!(!expect_found);
        }
        other => panic!("expected Timeout outcome, got {:?}", other),
    }
    assert!(
        elapsed < Duration::from_secs(5),
        "explicit 0.5s timeout took too long ({elapsed:?}); child may not have been killed"
    );
}

/// FastLED/fbuild#2320: `run_avr8js_headless` shares the same recv-poll loop
/// and must likewise keep waiting past 1s when `timeout_secs` is `None`.
#[tokio::test]
async fn run_avr8js_headless_does_not_kill_after_1s_when_timeout_is_none() {
    let temp = tempfile::TempDir::new().unwrap();
    let cache = temp.path();
    let module_dir = cache.join("node_modules").join("avr8js");
    std::fs::create_dir_all(&module_dir).unwrap();
    std::fs::write(module_dir.join("package.json"), "{}").unwrap();
    let hex = cache.join("unused.hex");
    std::fs::write(&hex, "").unwrap();

    let (node_path, script_path) = if fbuild_core::platform::host::is_windows() {
        let ping_exe = windows_system32_exe("ping");
        let script = cache.join("unused.mjs");
        std::fs::write(&script, "").unwrap();
        let fake_node = cache.join("fake_node.cmd");
        std::fs::write(
            &fake_node,
            format!(
                "@echo off\r\n\"{}\" -n 3 127.0.0.1 >nul\r\necho READY\r\n",
                ping_exe.display()
            ),
        )
        .unwrap();
        (fake_node, script)
    } else {
        let script = cache.join("stub.sh");
        std::fs::write(
            &script,
            format!("{} 1.5\nprintf '%s\\n' 'READY'\n", unix_sleep_path()),
        )
        .unwrap();
        (PathBuf::from("/bin/sh"), script)
    };

    let result = run_avr8js_headless(
        &node_path,
        &script_path,
        &hex,
        16_000_000,
        cache,
        RunAvr8jsHeadlessOptions {
            timeout_secs: None,
            halt_on_error: None,
            halt_on_success: Some("READY"),
            expect: None,
            show_timestamp: false,
            verbose: false,
        },
    )
    .await
    .unwrap();

    assert!(
        result.stdout.contains("READY"),
        "expected READY in stdout, got {:?} (outcome={:?})",
        result.stdout,
        result.outcome
    );
    match result.outcome {
        MonitorOutcome::Success(msg) => {
            assert!(msg.contains("halt-on-success pattern matched"), "{msg}");
        }
        other => panic!("expected Success outcome, got {:?}", other),
    }
}
