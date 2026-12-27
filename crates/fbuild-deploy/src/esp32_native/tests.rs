//! Unit tests for the `esp32_native` module tree. Kept in a single
//! file so a refactor that splits the module doesn't fan tests out
//! into multiple test binaries.

use espflash::connection::{ResetAfterOperation, ResetBeforeOperation};

use crate::DeployOutcome;
use crate::esp32::{FlashRegion, RegionVerifyResult};

use super::progress::LoggingProgressBridge;
use super::transport::{
    find_usb_port_info, listed_usb_port, local_md5, parse_after_reset, parse_before_reset,
    parse_chip, region_name, render_native_stdout,
};
use super::types::NativeWriteRegion;
use super::verify::collect_standard_regions;
use super::write::{
    collect_selected_write_regions, collect_standard_write_regions, outcome_for,
    try_write_deployment_native,
};

#[test]
fn parse_chip_accepts_lowercase_family_members() {
    // All ten currently-supported chips must round-trip through
    // our wrapper. Guards against a future espflash bump that
    // renames a variant.
    for name in [
        "esp32", "esp32c2", "esp32c3", "esp32c5", "esp32c6", "esp32c61", "esp32h2", "esp32p4",
        "esp32s2", "esp32s3",
    ] {
        parse_chip(name)
            .unwrap_or_else(|e| panic!("chip '{}' must parse in espflash: {:?}", name, e));
    }
}

#[test]
fn parse_chip_accepts_uppercase_because_we_lowercase_first() {
    parse_chip("ESP32S3").unwrap();
    parse_chip("Esp32C6").unwrap();
}

#[test]
fn parse_chip_rejects_unknown() {
    assert!(parse_chip("esp99").is_err());
}

#[test]
fn parse_before_reset_covers_esptool_spellings() {
    assert!(matches!(
        parse_before_reset("default-reset").unwrap(),
        ResetBeforeOperation::DefaultReset
    ));
    assert!(matches!(
        parse_before_reset("no-reset").unwrap(),
        ResetBeforeOperation::NoReset
    ));
    assert!(matches!(
        parse_before_reset("usb-reset").unwrap(),
        ResetBeforeOperation::UsbReset
    ));
    assert!(parse_before_reset("bogus").is_err());
}

#[test]
fn parse_after_reset_covers_esptool_spellings() {
    assert!(matches!(
        parse_after_reset("hard-reset").unwrap(),
        ResetAfterOperation::HardReset
    ));
    assert!(matches!(
        parse_after_reset("no-reset").unwrap(),
        ResetAfterOperation::NoReset
    ));
    assert!(parse_after_reset("bogus").is_err());
}

/// RFC 1321 vectors, read the way espflash reads the chip's answer: the hex
/// digest is one big-endian number.
#[test]
fn local_md5_compares_equal_to_the_digest_espflash_returns() {
    let from_chip = |hex: &str| u128::from_str_radix(hex, 16).unwrap();
    assert_eq!(
        local_md5(b""),
        from_chip("d41d8cd98f00b204e9800998ecf8427e")
    );
    assert_eq!(
        local_md5(b"abc"),
        from_chip("900150983cd24fb0d6963f7d28e17f72")
    );
}

#[test]
fn collect_standard_regions_skips_missing_optional_files() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fw = tmp.path().join("firmware.bin");
    std::fs::write(&fw, b"firmware").unwrap();

    let regions = collect_standard_regions(&fw, 0x0, 0x8000, 0x10000);
    assert_eq!(regions.len(), 1);
    assert_eq!(regions[0].region, FlashRegion::Firmware);
    assert_eq!(regions[0].offset, 0x10000);
}

#[test]
fn collect_standard_regions_includes_optional_files_when_present() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fw = tmp.path().join("firmware.bin");
    std::fs::write(&fw, b"firmware").unwrap();
    std::fs::write(tmp.path().join("bootloader.bin"), b"boot").unwrap();
    std::fs::write(tmp.path().join("partitions.bin"), b"part").unwrap();

    let regions = collect_standard_regions(&fw, 0x0, 0x8000, 0x10000);
    assert_eq!(regions.len(), 3);
    assert_eq!(regions[0].region, FlashRegion::Bootloader);
    assert_eq!(regions[0].offset, 0x0);
    assert_eq!(regions[1].region, FlashRegion::Partitions);
    assert_eq!(regions[1].offset, 0x8000);
    assert_eq!(regions[2].region, FlashRegion::Firmware);
    assert_eq!(regions[2].offset, 0x10000);
}

#[test]
fn render_native_stdout_mentions_all_regions() {
    let results = vec![
        RegionVerifyResult {
            region: FlashRegion::Bootloader,
            matched: true,
        },
        RegionVerifyResult {
            region: FlashRegion::Firmware,
            matched: false,
        },
    ];
    let out = render_native_stdout(&results);
    assert!(out.contains("bootloader"));
    assert!(out.contains("firmware"));
    assert!(out.contains("digest matched"));
    assert!(out.contains("digest mismatch"));
}

// --- native write-flash tests (issue #66 PR #89 follow-up) ---
//
// Most of the write flow is live hardware code. What we can test
// without a board attached is the region assembly, the
// DeployOutcome mapping, and the progress-bridge throttling — the
// three pure pieces where a regression would silently corrupt the
// daemon's deploy response.

#[test]
fn collect_standard_write_regions_skips_missing_optional_files() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fw = tmp.path().join("firmware.bin");
    std::fs::write(&fw, b"firmware").unwrap();

    let regions = collect_standard_write_regions(&fw, 0x0, 0x8000, 0x10000);
    assert_eq!(regions.len(), 1);
    assert_eq!(regions[0].region, FlashRegion::Firmware);
    assert_eq!(regions[0].offset, 0x10000);
}

#[test]
fn collect_standard_write_regions_includes_optional_files_when_present() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fw = tmp.path().join("firmware.bin");
    std::fs::write(&fw, b"firmware").unwrap();
    std::fs::write(tmp.path().join("bootloader.bin"), b"boot").unwrap();
    std::fs::write(tmp.path().join("partitions.bin"), b"part").unwrap();

    let regions = collect_standard_write_regions(&fw, 0x0, 0x8000, 0x10000);
    assert_eq!(regions.len(), 3);
    assert_eq!(regions[0].region, FlashRegion::Bootloader);
    assert_eq!(regions[0].offset, 0x0);
    assert_eq!(regions[1].region, FlashRegion::Partitions);
    assert_eq!(regions[1].offset, 0x8000);
    assert_eq!(regions[2].region, FlashRegion::Firmware);
    assert_eq!(regions[2].offset, 0x10000);
}

#[test]
fn collect_selected_write_regions_errors_on_empty_request() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fw = tmp.path().join("firmware.bin");
    std::fs::write(&fw, b"firmware").unwrap();
    let err = collect_selected_write_regions(&fw, 0x0, 0x8000, 0x10000, &[]).unwrap_err();
    assert!(err.to_string().contains("empty request"));
}

#[test]
fn collect_selected_write_regions_errors_when_file_missing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fw = tmp.path().join("firmware.bin");
    std::fs::write(&fw, b"firmware").unwrap();
    // No bootloader.bin on disk.
    let err = collect_selected_write_regions(&fw, 0x0, 0x8000, 0x10000, &[FlashRegion::Bootloader])
        .unwrap_err();
    assert!(err.to_string().contains("missing"));
}

#[test]
fn collect_selected_write_regions_returns_requested_subset() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fw = tmp.path().join("firmware.bin");
    std::fs::write(&fw, b"firmware").unwrap();
    std::fs::write(tmp.path().join("bootloader.bin"), b"boot").unwrap();
    std::fs::write(tmp.path().join("partitions.bin"), b"part").unwrap();

    let out = collect_selected_write_regions(
        &fw,
        0x0,
        0x8000,
        0x10000,
        &[FlashRegion::Firmware, FlashRegion::Bootloader],
    )
    .unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].region, FlashRegion::Firmware);
    assert_eq!(out[0].offset, 0x10000);
    assert_eq!(out[1].region, FlashRegion::Bootloader);
    assert_eq!(out[1].offset, 0x0);
}

#[test]
fn outcome_for_full_write_reports_full_flash() {
    let regions = vec![NativeWriteRegion {
        region: FlashRegion::Firmware,
        offset: 0x10000,
        path: std::path::PathBuf::from("firmware.bin"),
    }];
    assert!(matches!(
        outcome_for(false, &regions),
        DeployOutcome::FullFlash
    ));
}

#[test]
fn outcome_for_selective_write_carries_region_list() {
    let regions = vec![
        NativeWriteRegion {
            region: FlashRegion::Bootloader,
            offset: 0x0,
            path: std::path::PathBuf::from("bootloader.bin"),
        },
        NativeWriteRegion {
            region: FlashRegion::Firmware,
            offset: 0x10000,
            path: std::path::PathBuf::from("firmware.bin"),
        },
    ];
    match outcome_for(true, &regions) {
        DeployOutcome::SelectiveFlash { regions } => {
            assert_eq!(
                regions,
                vec![FlashRegion::Bootloader, FlashRegion::Firmware]
            );
        }
        other => panic!("expected SelectiveFlash, got {:?}", other),
    }
}

#[test]
fn try_write_deployment_native_rejects_empty_regions() {
    let err = try_write_deployment_native(
        "esp32s3",
        "COM99",
        460_800,
        "default-reset",
        "hard-reset",
        &[],
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("no regions"));
}

#[test]
fn progress_bridge_throttles_updates_to_ten_percent_boundaries() {
    use espflash::target::ProgressCallbacks;
    // Assert the 10%-boundary throttle actually fires — without it
    // a 1 MB write spams hundreds of log lines per region.
    let mut bridge = LoggingProgressBridge::new("COM13");
    bridge.enter_region(FlashRegion::Firmware);
    bridge.init(0x10000, 1000);

    // Simulate espflash calling update every 10 bytes. After 1000
    // calls we should have logged at roughly 0, 10, 20, ..., 100%
    // — i.e. last_pct_logged should have landed on a 10-multiple.
    for current in (10..=1000).step_by(10) {
        bridge.update(current);
    }
    assert_eq!(bridge.last_current, 1000);
    assert_eq!(bridge.last_pct_logged % 10, 0);
    // Finishing resets the per-region state for the next region.
    bridge.finish(false);
}

#[test]
fn progress_bridge_handles_zero_total_without_panic() {
    use espflash::target::ProgressCallbacks;
    // A zero-byte region is defensive: espflash shouldn't ever
    // emit one, but our arithmetic must not divide by zero.
    let mut bridge = LoggingProgressBridge::new("COM13");
    bridge.enter_region(FlashRegion::Firmware);
    bridge.init(0x10000, 0);
    bridge.update(0);
    bridge.finish(true);
}

#[test]
fn progress_bridge_reports_correct_region_label() {
    let mut bridge = LoggingProgressBridge::new("COM13");
    assert_eq!(bridge.region_label(), "unknown");
    bridge.enter_region(FlashRegion::Bootloader);
    assert_eq!(bridge.region_label(), "bootloader");
    bridge.enter_region(FlashRegion::Partitions);
    assert_eq!(bridge.region_label(), "partitions");
    bridge.enter_region(FlashRegion::Firmware);
    assert_eq!(bridge.region_label(), "firmware");
}

#[test]
fn region_name_is_stable() {
    // Daemon log messages and integration tests depend on these
    // literal names. Pin them here so a refactor that renames
    // them trips a unit test first.
    assert_eq!(region_name(FlashRegion::Bootloader), "bootloader");
    assert_eq!(region_name(FlashRegion::Partitions), "partitions");
    assert_eq!(region_name(FlashRegion::Firmware), "firmware");
}

/// `/dev/serial/by-id/...` is a symlink to the device node the OS lists. Its USB
/// identity picks espflash's reset sequence (FastLED/fbuild#2642).
#[test]
fn a_port_alias_has_the_usb_identity_of_its_device() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let by_id = root.join("serial/by-id");
    std::fs::create_dir_all(&by_id).unwrap();
    let usb_port = |name: &str, pid: u16| {
        let node = root.join(name);
        std::fs::write(&node, "").unwrap();
        listed_usb_port(&node.to_string_lossy(), pid)
    };
    let ports = vec![usb_port("ttyACM0", 0x1001), usb_port("ttyACM1", 0x4001)];
    let alias = by_id.join("usb-Espressif_USB_JTAG-if00");
    if fbuild_core::platform::host::is_windows() {
        return; // no such aliases, and creating a symlink needs extra rights
    }
    fbuild_core::platform::fs::symlink_file(std::path::Path::new("../../ttyACM0"), &alias).unwrap();

    let pid = |port: &std::path::Path| {
        find_usb_port_info(ports.clone(), &port.to_string_lossy()).map(|info| info.pid)
    };
    assert_eq!(pid(&alias), Some(0x1001));
    assert_eq!(pid(&root.join("ttyACM1")), Some(0x4001));
    assert_eq!(pid(&root.join("missing")), None);
}

#[test]
fn worker_response_roundtrips_through_sentinel_with_noisy_stdout() {
    use super::worker::{
        WireDeployOutcome, WireDeploymentResult, WireFlashRegion, WireRegionVerifyResult,
        WireVerifyOutcome, WorkerResponse, encode_worker_response, parse_worker_response,
    };

    let cases = vec![
        WorkerResponse::Verify(WireVerifyOutcome::Match {
            stdout: "native verify: firmware: ok\n".to_string(),
            stderr: String::new(),
        }),
        WorkerResponse::Verify(WireVerifyOutcome::Mismatch {
            stdout: "mismatch\n".to_string(),
            stderr: String::new(),
            regions: vec![
                WireRegionVerifyResult {
                    region: WireFlashRegion::Bootloader,
                    matched: true,
                },
                WireRegionVerifyResult {
                    region: WireFlashRegion::Firmware,
                    matched: false,
                },
            ],
        }),
        WorkerResponse::Write(WireDeploymentResult {
            success: true,
            message: "ok".to_string(),
            port: Some("/dev/ttyACM0".to_string()),
            stdout: "written".to_string(),
            stderr: String::new(),
            outcome: WireDeployOutcome::SelectiveFlash {
                regions: vec![WireFlashRegion::Firmware],
            },
        }),
        WorkerResponse::Error("connect failed".to_string()),
    ];

    for expected in cases {
        let frame = encode_worker_response(&expected).unwrap();
        let noisy = format!("Binary successfully written to flash!\n{frame}");
        let decoded = parse_worker_response(&noisy).unwrap();
        assert_eq!(decoded, expected);
    }
}

#[test]
fn worker_response_errors_when_sentinel_missing() {
    use super::worker::parse_worker_response;

    let err = parse_worker_response("Binary successfully written to flash!\n").unwrap_err();
    assert!(
        err.to_string().contains("without emitting a result frame"),
        "{err}"
    );
}

#[tokio::test]
async fn worker_timeout_terminates_stalled_subprocess_and_reports_port_released() {
    use std::time::Duration;

    use super::worker::{WorkerRequest, invoke_worker_with_exe};

    if fbuild_core::platform::host::is_windows() {
        return;
    }

    let tmp = tempfile::TempDir::new().unwrap();
    let fake_worker = tmp.path().join("fake-espflash-worker");
    let staging = fake_worker.with_extension("staging");
    std::fs::write(&staging, "#!/bin/sh\nsleep 30\n").unwrap();
    fbuild_core::platform::fs::set_executable(&staging).unwrap();
    std::fs::rename(&staging, &fake_worker).unwrap();

    let req = WorkerRequest::Verify {
        chip_name: "esp32c3".to_string(),
        port: "/dev/ttyACM0".to_string(),
        baud: 460_800,
        before_reset: "default-reset".to_string(),
        after_reset: "hard-reset".to_string(),
        regions: Vec::new(),
        bootloader_offset: 0x0,
        partitions_offset: 0x8000,
        firmware_offset: 0x10000,
    };

    let err = invoke_worker_with_exe(
        &fake_worker.to_string_lossy(),
        "native verify",
        "/dev/ttyACM0",
        Duration::from_millis(200),
        &req,
    )
    .await
    .unwrap_err();

    let msg = err.to_string();
    assert!(
        !err.is_port_still_held(),
        "killed worker releases the port immediately and must not report PortStillHeld: {msg}"
    );
    assert!(
        msg.contains("worker terminated; port released"),
        "expected worker-terminated timeout message, got: {msg}"
    );
}
