//! Verify-flash region types and stdout parser.

use std::path::Path;

use fbuild_core::path::NormalizedPath;

use super::parse::parse_hex_offset;

/// Default `otadata` partition offset in standard Arduino-ESP32 partition tables
/// (`default.csv`, `min_spiffs.csv`, etc.).
pub const DEFAULT_OTADATA_OFFSET: u32 = 0xe000;

/// Parse an ESP32 binary partition table (`partitions.bin`) for an `otadata`
/// entry (`type = 0x01`, `subtype = 0x00`).
///
/// Returns:
/// - `None` if `bytes` does not begin with the ESP32 partition magic (`0x50AA`)
/// - `Some(Some(offset))` when an `otadata` partition entry is present
/// - `Some(None)` when the table is valid but contains no `otadata` entry
pub fn parse_otadata_offset_from_partitions(bytes: &[u8]) -> Option<Option<u32>> {
    if bytes.len() < 32 || u16::from_le_bytes([bytes[0], bytes[1]]) != 0x50AA {
        return None;
    }
    for chunk in bytes.as_chunks::<32>().0 {
        if u16::from_le_bytes([chunk[0], chunk[1]]) != 0x50AA {
            break;
        }
        if chunk[2] == 0x01 && chunk[3] == 0x00 {
            let offset = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            return Some(Some(offset));
        }
    }
    Some(None)
}

/// Resolve `(otadata_offset, boot_app0_path)` for `build_dir`.
///
/// Flashing `boot_app0.bin` alongside `firmware.bin` resets `otadata` back to
/// `ota_0` so a USB deploy never reboots into a stale `ota_1` slot left active
/// by a previous OTA update.
pub fn resolve_boot_app0_region(build_dir: &Path) -> Option<(u32, NormalizedPath)> {
    let boot_app0_path = NormalizedPath::new(build_dir.join("boot_app0.bin"));
    if !boot_app0_path.as_path().is_file() {
        return None;
    }
    let partitions_path = NormalizedPath::new(build_dir.join("partitions.bin"));
    if let Ok(bytes) = std::fs::read(partitions_path.as_path()) {
        if let Some(parsed) = parse_otadata_offset_from_partitions(&bytes) {
            return parsed.map(|off| (off, boot_app0_path));
        }
    }
    Some((DEFAULT_OTADATA_OFFSET, boot_app0_path))
}

/// Which of the three logical flash regions a verify/write targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashRegion {
    Bootloader,
    Partitions,
    Firmware,
}

/// Per-region outcome parsed from `esptool verify-flash` stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionVerifyResult {
    pub region: FlashRegion,
    pub matched: bool,
}

/// Result of a `try_verify_deployment` call.
#[derive(Debug, Clone)]
pub enum VerifyOutcome {
    /// All flashed regions match the candidate image; flashing would be
    /// a no-op. The device has been hard-reset by esptool's
    /// `--after hard-reset` so it's already running the requested image.
    Match { stdout: String, stderr: String },
    /// At least one region differs from the local files. `regions` carries
    /// the parsed per-region verdict when stdout was understood; empty
    /// when parsing failed and the caller must flash everything.
    Mismatch {
        stdout: String,
        stderr: String,
        regions: Vec<RegionVerifyResult>,
    },
}

impl VerifyOutcome {
    /// Convenience: returns `true` only for `Match`.
    pub fn is_match(&self) -> bool {
        matches!(self, VerifyOutcome::Match { .. })
    }
}

/// Parse `esptool verify-flash` stdout into per-region results.
///
/// esptool 5.x emits, for each region:
///
/// ```text
/// Verifying 0x6060 (24672) bytes at 0x00000000 in flash against 'bootloader.bin'...
/// Verification successful (digest matched).
/// ```
///
/// or, on mismatch, `Verification failed (digest mismatch).`. We map the
/// `at 0x{addr:#010x}` line to one of the three known offsets, then read
/// the next non-blank line as the verdict. Unknown addresses are skipped.
/// Returns an empty `Vec` when nothing could be parsed — callers must then
/// fall back to flashing all regions.
pub fn parse_verify_regions(
    stdout: &str,
    bootloader_offset: &str,
    partitions_offset: &str,
    firmware_offset: &str,
) -> Vec<RegionVerifyResult> {
    parse_verify_regions_with_otadata(
        stdout,
        bootloader_offset,
        partitions_offset,
        firmware_offset,
        Some(DEFAULT_OTADATA_OFFSET),
    )
}

/// Same as [`parse_verify_regions`], also mapping an optional `otadata` offset
/// (`boot_app0.bin`) into [`FlashRegion::Firmware`] so a stale OTA slot
/// selection forces a firmware + `boot_app0.bin` rewrite even when `ota_0`
/// already holds the candidate firmware bytes.
pub fn parse_verify_regions_with_otadata(
    stdout: &str,
    bootloader_offset: &str,
    partitions_offset: &str,
    firmware_offset: &str,
    otadata_offset: Option<u32>,
) -> Vec<RegionVerifyResult> {
    let boot_addr = parse_hex_offset(bootloader_offset).ok();
    let parts_addr = parse_hex_offset(partitions_offset).ok();
    let fw_addr = parse_hex_offset(firmware_offset).ok();
    let ota_addr = otadata_offset.map(u64::from);

    let mut results: Vec<RegionVerifyResult> = Vec::new();
    let mut pending: Option<FlashRegion> = None;

    for raw in stdout.lines() {
        let line = raw.trim();
        if let Some(addr) = extract_verifying_at_address(line) {
            pending = if Some(addr) == boot_addr {
                Some(FlashRegion::Bootloader)
            } else if Some(addr) == parts_addr {
                Some(FlashRegion::Partitions)
            } else if Some(addr) == fw_addr || (ota_addr.is_some() && Some(addr) == ota_addr) {
                Some(FlashRegion::Firmware)
            } else {
                None
            };
            continue;
        }
        if let Some(region) = pending {
            let verdict = if line.starts_with("Verification successful") {
                Some(true)
            } else if line.starts_with("Verification failed") {
                Some(false)
            } else {
                None
            };
            if let Some(matched) = verdict {
                if let Some(existing) = results.iter_mut().find(|r| r.region == region) {
                    existing.matched &= matched;
                } else {
                    results.push(RegionVerifyResult { region, matched });
                }
                pending = None;
            }
        }
    }
    results
}

/// Extract the `0x...` address from an esptool `Verifying ... at 0xNNNNNNNN in flash ...` line.
fn extract_verifying_at_address(line: &str) -> Option<u64> {
    if !line.starts_with("Verifying ") {
        return None;
    }
    let marker = " at 0x";
    let start = line.find(marker)? + marker.len();
    let tail = &line[start..];
    let end = tail
        .find(|c: char| !c.is_ascii_hexdigit())
        .unwrap_or(tail.len());
    u64::from_str_radix(&tail[..end], 16).ok()
}
