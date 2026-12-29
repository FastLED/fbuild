//! Otadata / `boot_app0` region tests for the ESP32 deployer.

#![cfg(test)]

use super::deployer::Esp32Deployer;
use super::tests::test_esptool_params;
use super::verify::{FlashRegion, parse_verify_regions};

fn make_partition_entry(ptype: u8, subtype: u8, offset: u32, size: u32, name: &str) -> [u8; 32] {
    let mut entry = [0u8; 32];
    entry[0..2].copy_from_slice(&0x50AAu16.to_le_bytes());
    entry[2] = ptype;
    entry[3] = subtype;
    entry[4..8].copy_from_slice(&offset.to_le_bytes());
    entry[8..12].copy_from_slice(&size.to_le_bytes());
    let bytes = name.as_bytes();
    let n = bytes.len().min(15);
    entry[12..12 + n].copy_from_slice(&bytes[..n]);
    entry
}

#[test]
fn build_write_flash_args_firmware_only_includes_boot_app0_when_present() {
    let params = test_esptool_params();
    let deployer = Esp32Deployer::new(
        "esp32s3", "921600", "0x0", "0x8000", "0x10000", &params, false,
    );
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(tmp.path().join("bootloader.bin"), b"boot").unwrap();
    let mut parts = Vec::new();
    parts.extend_from_slice(&make_partition_entry(0x01, 0x02, 0x9000, 0x5000, "nvs"));
    parts.extend_from_slice(&make_partition_entry(0x01, 0x00, 0xe000, 0x2000, "otadata"));
    parts.extend_from_slice(&make_partition_entry(0x00, 0x10, 0x10000, 0x1e0000, "app0"));
    std::fs::write(tmp.path().join("partitions.bin"), &parts).unwrap();
    std::fs::write(tmp.path().join("boot_app0.bin"), b"ota0").unwrap();
    let fw = tmp.path().join("firmware.bin");
    std::fs::write(&fw, b"firm").unwrap();

    let args = deployer.build_write_flash_args(&fw, "COM13", Some(&[FlashRegion::Firmware]));
    assert!(!args.iter().any(|a| a.ends_with("bootloader.bin")));
    assert!(!args.iter().any(|a| a.ends_with("partitions.bin")));
    assert!(args.contains(&"0xe000".to_string()));
    assert!(args.iter().any(|a| a.ends_with("boot_app0.bin")));
    assert!(args.contains(&"0x10000".to_string()));
    assert!(args.iter().any(|a| a.ends_with("firmware.bin")));
}

#[test]
fn resolve_boot_app0_region_skips_non_ota_partition_table() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut parts = Vec::new();
    parts.extend_from_slice(&make_partition_entry(0x01, 0x02, 0x9000, 0x5000, "nvs"));
    parts.extend_from_slice(&make_partition_entry(
        0x00, 0x00, 0x10000, 0x300000, "factory",
    ));
    std::fs::write(tmp.path().join("partitions.bin"), &parts).unwrap();
    std::fs::write(tmp.path().join("boot_app0.bin"), b"ota0").unwrap();

    assert!(super::verify::resolve_boot_app0_region(tmp.path()).is_none());
}

#[test]
fn parse_verify_regions_flags_firmware_mismatch_when_otadata_stale() {
    let stdout = "\
Verifying 0x6000 (24576) bytes at 0x00000000 in flash against 'bootloader.bin'...\n\
Verification successful (digest matched).\n\
Verifying 0xc00 (3072) bytes at 0x00008000 in flash against 'partitions.bin'...\n\
Verification successful (digest matched).\n\
Verifying 0x2000 (8192) bytes at 0x0000e000 in flash against 'boot_app0.bin'...\n\
Verification failed (digest mismatch).\n\
Verifying 0x100000 (1048576) bytes at 0x00010000 in flash against 'firmware.bin'...\n\
Verification successful (digest matched).\n";
    let res = parse_verify_regions(stdout, "0x0", "0x8000", "0x10000");
    assert_eq!(res.len(), 3);
    assert!(
        res.iter()
            .any(|r| r.region == FlashRegion::Bootloader && r.matched)
    );
    assert!(
        res.iter()
            .any(|r| r.region == FlashRegion::Partitions && r.matched)
    );
    assert!(
        res.iter()
            .any(|r| r.region == FlashRegion::Firmware && !r.matched)
    );
}
