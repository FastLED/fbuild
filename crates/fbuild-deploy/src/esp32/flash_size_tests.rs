//! Tests for the declared-vs-detected flash-size preflight
//! (FastLED/fbuild#1992).
//!
//! The defect: `fbuild deploy` on an 8 MB board JSON over a 4 MB ESP32-C6FH4
//! flashed and verified, printed `deploy succeeded`, and the app then panicked
//! in `spi_flash` because the image header declared twice the flash the chip
//! has. These tests pin the parser, the verdict, the argv, the message and the
//! refusal itself (through a fake `esptool` that answers `flash-id`).

#![cfg(test)]

use std::path::Path;
use std::time::Duration;

use fbuild_core::path::NormalizedPath;

use super::deployer::Esp32Deployer;
use super::flash_size::{
    FlashSizeVerdict, ProbeHandover, build_flash_id_args, describe_flash_size, flash_size_verdict,
    mismatch_message, preflight_skipped,
};
use super::parse::parse_detected_flash_size;
use super::tests::test_esptool_params;
use crate::Deployer;

const MB: u64 = 1024 * 1024;

/// The real `esptool flash-id` tail captured from an ESP32-C6FH4 on
/// 2026-11-11 (the run that exposed the defect).
const REAL_FLASH_ID: &str = "\
esptool v5.4.0
Uploading stub flasher...
Running stub flasher...
Stub flasher running.

Flash Memory Information:
=========================
Manufacturer: 20
Device: 4016
Detected flash size: 4MB

Hard resetting via RTS pin...
";

#[test]
fn parses_the_detected_size_out_of_real_flash_id_output() {
    assert_eq!(parse_detected_flash_size(REAL_FLASH_ID), Some(4 * MB));
}

#[test]
fn parses_kilobyte_labels_and_ignores_unrelated_lines() {
    assert_eq!(
        parse_detected_flash_size("Connecting...\nDetected flash size: 512KB\n"),
        Some(512 * 1024)
    );
    assert_eq!(parse_detected_flash_size("esptool v5.4.0\nDone.\n"), None);
    assert_eq!(parse_detected_flash_size(""), None);
}

#[test]
fn verdict_flags_only_a_declared_size_larger_than_the_chip() {
    assert_eq!(
        flash_size_verdict(Some(8 * MB), Some(4 * MB)),
        FlashSizeVerdict::Exceeds {
            declared: 8 * MB,
            detected: 4 * MB
        }
    );
    assert_eq!(
        flash_size_verdict(Some(4 * MB), Some(4 * MB)),
        FlashSizeVerdict::Fits
    );
    // A board JSON that under-declares the chip still boots, so it is not a
    // refusal: flashing it just wastes flash.
    assert_eq!(
        flash_size_verdict(Some(4 * MB), Some(8 * MB)),
        FlashSizeVerdict::Fits
    );
    assert_eq!(
        flash_size_verdict(None, Some(4 * MB)),
        FlashSizeVerdict::Unknown
    );
    assert_eq!(
        flash_size_verdict(Some(4 * MB), None),
        FlashSizeVerdict::Unknown
    );
}

#[test]
fn flash_id_argv_carries_the_resolved_tool_chip_and_port() {
    let esptool = vec!["/usr/bin/esptool".to_string()];
    assert_eq!(
        build_flash_id_args(&esptool, "esp32c6", "/dev/ttyACM0", "460800"),
        vec![
            "/usr/bin/esptool".to_string(),
            "--chip".to_string(),
            "esp32c6".to_string(),
            "--port".to_string(),
            "/dev/ttyACM0".to_string(),
            "--baud".to_string(),
            "460800".to_string(),
            "--after".to_string(),
            "no-reset".to_string(),
            "flash-id".to_string(),
        ]
    );
}

/// The probe must NOT reset the chip: the `write-flash` it guards resets it
/// anyway, and the reset in between costs a USB-JTAG re-enumeration
/// (FastLED/fbuild#2260). Pinned as its own assertion so a future argv
/// reshuffle cannot silently reintroduce the reset.
#[test]
fn flash_id_probe_leaves_the_chip_in_the_bootloader_for_the_write_that_follows() {
    let args = build_flash_id_args(
        &["esptool".to_string()],
        "esp32c6",
        "/dev/ttyACM0",
        "460800",
    );
    let after = args
        .iter()
        .position(|a| a == "--after")
        .expect("probe argv must set --after explicitly");
    assert_eq!(args[after + 1], "no-reset", "{args:?}");
    assert!(
        !args.iter().any(|a| a == "hard-reset"),
        "probe must not hard-reset the chip: {args:?}"
    );
}

#[test]
fn message_names_both_sizes_the_knob_and_the_boot_failure() {
    let msg = mismatch_message("esp32c6", 8 * MB, 4 * MB);
    assert!(msg.contains("4MB"), "{msg}");
    assert!(msg.contains("8MB"), "{msg}");
    assert!(
        msg.contains("board_upload.flash_size = 4MB"),
        "the fix must be spelled out: {msg}"
    );
    assert!(
        msg.contains("__esp_system_init_fn_init_flash"),
        "the prevented failure must be named: {msg}"
    );
    assert!(
        msg.contains("FBUILD_SKIP_FLASH_SIZE_PREFLIGHT"),
        "the escape hatch must be discoverable: {msg}"
    );
    assert!(
        msg.contains("--skip-flash-size-preflight"),
        "the escape hatch must work through the daemon too (#2279): {msg}"
    );
    assert_eq!(describe_flash_size(8 * MB), "8MB");
    assert_eq!(describe_flash_size(512 * 1024), "512KB");
}

/// Install an executable shell script without ever exec'ing a file that is
/// still open for writing (a sibling test thread forking mid-write inherits
/// the write fd and exec then fails with ETXTBSY).
fn write_script(path: &Path, body: &str) {
    let staging = path.with_extension("staging");
    std::fs::write(&staging, body).unwrap();
    fbuild_core::platform::fs::set_executable(&staging).unwrap();
    std::fs::rename(&staging, path).unwrap();
}

/// A fake `esptool` that answers `flash-id` with `detected` and otherwise
/// behaves like a successful full flash.
fn fake_esptool(dir: &Path, detected: &str) -> NormalizedPath {
    let script = dir.join("esptool");
    write_script(
        &script,
        &format!(
            "#!/bin/sh\n\
             case \" $* \" in\n\
               *\" flash-id \"*) echo 'Detected flash size: {detected}'; exit 0;;\n\
             esac\n\
             echo 'Hash of data verified.'\n\
             exit 0\n"
        ),
    );
    NormalizedPath::new(script)
}

fn deployer(esptool: &NormalizedPath, flash_size: &str) -> Esp32Deployer {
    let params = test_esptool_params();
    let mut deployer = Esp32Deployer::new(
        "esp32c6", "460800", "0x0", "0x8000", "0x10000", &params, false,
    )
    .with_esptool_path(Some(esptool.clone()))
    .with_flash_timeout(Duration::from_secs(30));
    deployer.flash_size = flash_size.to_string();
    deployer
}

/// The regression: an 8 MB declaration over a 4 MB chip used to flash, verify
/// and report success, producing a device that panics at boot. It must now be
/// refused before anything is written.
#[tokio::test]
async fn refuses_to_flash_an_image_header_larger_than_the_chip() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let esptool = fake_esptool(tmp.path(), "4MB");
    let firmware = NormalizedPath::new(tmp.path().join("firmware.bin"));
    std::fs::write(firmware.as_path(), [0u8; 32]).unwrap();

    let err = deployer(&esptool, "8MB")
        .deploy(tmp.path(), "default", firmware.as_path(), Some("COM13"))
        .await
        .expect_err("an image header bigger than the chip must not be flashed");

    let message = err.to_string();
    assert!(
        message.contains("board_upload.flash_size = 4MB"),
        "{message}"
    );
    assert!(message.contains("panics at boot"), "{message}");
}

/// FastLED/fbuild#2279: the flag forwarded from the deploy request must reach
/// the preflight through the deployer. Same evidence as the refusal above (an
/// 8 MB declaration over a 4 MB chip) — with the skip, nothing is probed and
/// nothing is refused. Without it the identical deploy is refused, so this is
/// a same-fixture RED/GREEN pair, and it is the deployer path the daemon uses.
#[tokio::test]
async fn skip_flag_forwarded_to_the_deployer_bypasses_the_refusal() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let esptool = fake_esptool(tmp.path(), "4MB");
    let firmware = NormalizedPath::new(tmp.path().join("firmware.bin"));
    std::fs::write(firmware.as_path(), [0u8; 32]).unwrap();

    let result = deployer(&esptool, "8MB")
        .with_skip_flash_size_preflight(true)
        .deploy(tmp.path(), "default", firmware.as_path(), Some("COM13"))
        .await
        .expect("the forwarded skip flag must bypass the preflight");

    assert!(result.success, "{}", result.message);
    assert!(result.stdout.contains("Hash of data verified."));
}

/// The decision itself: the forwarded flag wins, and the env var stays a
/// fallback for in-process callers (`uploadfs`) that have no request.
#[test]
fn skip_decision_honours_the_forwarded_flag_and_the_env_fallback() {
    assert!(
        preflight_skipped(true),
        "the forwarded --skip-flash-size-preflight must skip the preflight"
    );
    if std::env::var_os("FBUILD_SKIP_FLASH_SIZE_PREFLIGHT").is_none() {
        assert!(
            !preflight_skipped(false),
            "with neither the flag nor the env var the preflight must run"
        );
    }
}

/// Control: the same fake tool reporting a chip that matches the declaration
/// still flashes, so the preflight cannot wedge a working deploy.
#[tokio::test]
async fn flashes_when_the_chip_matches_the_declaration() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let esptool = fake_esptool(tmp.path(), "8MB");
    let firmware = NormalizedPath::new(tmp.path().join("firmware.bin"));
    std::fs::write(firmware.as_path(), [0u8; 32]).unwrap();

    let result = deployer(&esptool, "8MB")
        .deploy(tmp.path(), "default", firmware.as_path(), Some("COM13"))
        .await
        .expect("a matching chip must not be refused");

    assert!(result.success, "{}", result.message);
    assert!(result.stdout.contains("Hash of data verified."));
}

/// A tool that cannot answer `flash-id` (older esptool, wedged port) leaves
/// the deploy untouched: the diagnostic never blocks a flash on its own.
#[tokio::test]
async fn unparseable_probe_leaves_the_flash_unchanged() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let esptool = fake_esptool(tmp.path(), "unknown");
    let firmware = NormalizedPath::new(tmp.path().join("firmware.bin"));
    std::fs::write(firmware.as_path(), [0u8; 32]).unwrap();

    let result = deployer(&esptool, "8MB")
        .deploy(tmp.path(), "default", firmware.as_path(), Some("COM13"))
        .await
        .expect("an unknown detected size must not fail the deploy");

    assert!(result.success, "{}", result.message);
}

/// Handover semantics: the write may only skip its reset when the probe
/// actually ran and answered (FastLED/fbuild#2260).
#[test]
fn handover_maps_to_the_write_reset_mode() {
    assert_eq!(
        ProbeHandover::not_probed().before_reset("default-reset"),
        "default-reset",
        "an unprobed chip must be reset by the write exactly as before"
    );
    let esptool = vec!["esptool".to_string()];
    // The probe's own argv must already carry the baud the write will use,
    // otherwise a `--before no-reset` write would sync at a different speed
    // than the stub the probe left running.
    let probe = build_flash_id_args(&esptool, "esp32c6", "/dev/ttyACM0", "460800");
    let baud = probe
        .iter()
        .position(|a| a == "--baud")
        .expect("probe baud");
    assert_eq!(probe[baud + 1], "460800", "{probe:?}");
}

/// A fake `esptool` that records every argv it was given and can fail the
/// no-reset write on demand, so the handover and its fallback are provable
/// through the real spawn path instead of by inspection.
fn fake_esptool_recording(dir: &Path, detected: &str, fail_no_reset: bool) -> NormalizedPath {
    let script = dir.join("esptool");
    let log = dir.join("esptool-argv.log");
    let fail = if fail_no_reset {
        "case \" $* \" in\n\
         *\" --before no-reset \"*)\n\
         \techo 'Failed to connect to ESP32-C6: No serial data received.' >&2\n\
         \texit 1;; esac"
    } else {
        ":"
    };
    write_script(
        &script,
        &format!(
            "#!/bin/sh\n\
             echo \"$@\" >> '{log}'\n\
             case \" $* \" in\n\
               *\" flash-id \"*) echo 'Detected flash size: {detected}'; exit 0;;\n\
             esac\n\
             {fail}\n\
             echo 'Hash of data verified.'\n\
             exit 0\n",
            log = log.display()
        ),
    );
    NormalizedPath::new(script)
}

fn recorded_argv(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| line.to_string())
        .collect()
}

/// The point of the change: after a successful probe the write attaches to the
/// bootloader the probe left running, i.e. argv carries `--before no-reset`.
#[tokio::test]
async fn successful_probe_lets_the_write_skip_its_reset() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let esptool = fake_esptool_recording(tmp.path(), "4MB", false);
    let firmware = NormalizedPath::new(tmp.path().join("firmware.bin"));
    std::fs::write(firmware.as_path(), [0u8; 32]).unwrap();

    let result = deployer(&esptool, "4MB")
        .deploy(tmp.path(), "default", firmware.as_path(), Some("COM13"))
        .await
        .expect("a matching chip must flash");

    assert!(result.success, "{}", result.message);
    let argv = recorded_argv(&tmp.path().join("esptool-argv.log"));
    assert_eq!(argv.len(), 2, "probe + write: {argv:?}");
    assert!(
        argv[1].contains("--before no-reset"),
        "the write must reuse the probe's bootloader: {argv:?}"
    );
    assert!(
        !argv[1].contains("default-reset"),
        "the write must not reset a chip the probe left in the bootloader: {argv:?}"
    );
}

/// Skipping the preflight means nothing is known about the chip, so the write
/// keeps the configured reset: the optimisation can never fire on a guess.
#[tokio::test]
async fn skipped_preflight_keeps_the_write_reset() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let esptool = fake_esptool_recording(tmp.path(), "4MB", false);
    let firmware = NormalizedPath::new(tmp.path().join("firmware.bin"));
    std::fs::write(firmware.as_path(), [0u8; 32]).unwrap();

    deployer(&esptool, "4MB")
        .with_skip_flash_size_preflight(true)
        .deploy(tmp.path(), "default", firmware.as_path(), Some("COM13"))
        .await
        .expect("the skip flag must not fail the deploy");

    let argv = recorded_argv(&tmp.path().join("esptool-argv.log"));
    assert_eq!(argv.len(), 1, "no probe, one write: {argv:?}");
    assert!(
        argv[0].contains("--before default-reset"),
        "an unprobed write must reset the chip: {argv:?}"
    );
}

/// The fallback: a write that cannot attach to the handover is retried once
/// with the configured reset, so the optimisation cannot turn a flashable
/// board into a failed deploy.
#[tokio::test]
async fn failed_handover_write_is_retried_with_the_configured_reset() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let esptool = fake_esptool_recording(tmp.path(), "4MB", true);
    let firmware = NormalizedPath::new(tmp.path().join("firmware.bin"));
    std::fs::write(firmware.as_path(), [0u8; 32]).unwrap();

    let result = deployer(&esptool, "4MB")
        .deploy(tmp.path(), "default", firmware.as_path(), Some("COM13"))
        .await
        .expect("the retry must rescue a failed handover write");

    assert!(result.success, "{}", result.message);
    let argv = recorded_argv(&tmp.path().join("esptool-argv.log"));
    assert_eq!(
        argv.len(),
        3,
        "probe, failed handover write, retry: {argv:?}"
    );
    assert!(argv[1].contains("--before no-reset"), "{argv:?}");
    assert!(argv[2].contains("--before default-reset"), "{argv:?}");
}

/// Run a deploy against `esptool` and return the ports that were reset into
/// the application afterwards.
async fn ports_reset_by_deploy(dir: &Path, esptool: &NormalizedPath, skip: bool) -> Vec<String> {
    let firmware = NormalizedPath::new(dir.join("firmware.bin"));
    std::fs::write(firmware.as_path(), [0u8; 32]).unwrap();
    let ports = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&ports);
    let mut deployer = deployer(esptool, "4MB").with_skip_flash_size_preflight(skip);
    deployer.app_reset = std::sync::Arc::new(move |port| {
        seen.lock().unwrap().push(port.to_string());
        Ok(())
    });
    let result = deployer
        .deploy(dir, "default", firmware.as_path(), Some("COM13"))
        .await
        .expect("the fake esptool flashes");
    assert!(result.success, "{}", result.message);
    let ports = ports.lock().unwrap().clone();
    ports
}

/// esptool's `--after hard-reset` only pulses RTS. After `--before no-reset`
/// DTR is still asserted from opening the port, and then the pulse resets
/// nothing: the chip stays in the flasher stub and the application never runs
/// (FastLED/fbuild#2628). fbuild has to boot it.
#[tokio::test]
async fn a_handover_write_is_followed_by_a_reset_into_the_application() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let esptool = fake_esptool_recording(tmp.path(), "4MB", false);
    assert_eq!(
        ports_reset_by_deploy(tmp.path(), &esptool, false).await,
        ["COM13"]
    );
}

/// The image is verified by then, so a port that cannot be reset must not turn
/// the deploy into a failure, but the user has to hear about it.
#[tokio::test]
async fn a_failed_reset_after_a_handover_write_is_reported_and_not_fatal() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let esptool = fake_esptool_recording(tmp.path(), "4MB", false);
    let firmware = NormalizedPath::new(tmp.path().join("firmware.bin"));
    std::fs::write(firmware.as_path(), [0u8; 32]).unwrap();
    let mut deployer = deployer(&esptool, "4MB");
    deployer.app_reset =
        std::sync::Arc::new(|_| Err(fbuild_core::FbuildError::SerialError("port busy".into())));
    let result = deployer
        .deploy(tmp.path(), "default", firmware.as_path(), Some("COM13"))
        .await
        .unwrap();
    assert!(result.success, "{}", result.message);
    assert!(
        result.stderr.contains("port busy") && result.stderr.contains("fbuild reset -p COM13"),
        "{}",
        result.stderr
    );
}

/// With `--before default-reset` esptool releases DTR itself, so its final
/// reset works and a second one would only restart the application.
#[tokio::test]
async fn a_write_that_reset_the_chip_itself_is_not_reset_again() {
    if fbuild_core::platform::host::is_windows() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let probed = fake_esptool_recording(tmp.path(), "4MB", false);
    assert!(
        ports_reset_by_deploy(tmp.path(), &probed, true)
            .await
            .is_empty(),
        "preflight skipped"
    );
    let retried = fake_esptool_recording(tmp.path(), "4MB", true);
    assert!(
        ports_reset_by_deploy(tmp.path(), &retried, false)
            .await
            .is_empty(),
        "handover failed and the write was retried with the configured reset"
    );
}
