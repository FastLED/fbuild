//! Cross-platform nRF52 UF2 mass-storage volume discovery, mounting, and write.
//!
//! Explicitly filters `INFO_UF2.TXT` to Nordic nRF52 bootloaders (and rejects
//! Raspberry Pi RP2040/RP2350 volumes) so an attached Pico is never touched.

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

/// Return true if `path/INFO_UF2.TXT` identifies an nRF52 UF2 bootloader.
pub fn has_nrf52_uf2_marker(path: &Path) -> bool {
    let info = path.join("INFO_UF2.TXT");
    let Ok(contents) = fs::read_to_string(info) else {
        return false;
    };
    let upper = contents.to_ascii_uppercase();
    if upper.contains("RPI-RP2") || upper.contains("RP2040") || upper.contains("RP2350") {
        return false;
    }
    upper.contains("NRF52") || upper.contains("S140") || upper.contains("XIAO")
}

/// Candidate removable volume roots for the current host OS.
pub fn volume_roots() -> Vec<NormalizedPath> {
    if fbuild_core::platform::host::is_windows() {
        return fbuild_core::platform::fs::removable_volume_roots().unwrap_or_default();
    }
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(NormalizedPath::new) {
        if let Some(user) = home.file_name() {
            roots.push(NormalizedPath::new("/media").join(user));
            roots.push(NormalizedPath::new("/run/media").join(user));
        }
    }
    roots.push(NormalizedPath::new("/Volumes"));
    roots.push(NormalizedPath::new("/media"));
    roots.push(NormalizedPath::new("/run/media"));
    roots
}

/// Scan `roots` for mounted nRF52 UF2 volumes.
pub fn find_nrf52_uf2_volumes(roots: &[NormalizedPath]) -> Vec<NormalizedPath> {
    let mut matches = BTreeSet::new();
    for root in roots {
        if has_nrf52_uf2_marker(root) {
            matches.insert(root.clone());
        }
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = NormalizedPath::new(entry.path());
            if path.is_dir() && has_nrf52_uf2_marker(&path) {
                matches.insert(path);
            }
        }
    }
    matches.into_iter().collect()
}

/// Parse an explicit `UF2=<path>` selector targeting an nRF52 UF2 volume.
pub fn parse_explicit_uf2_selector(selector: &str) -> Option<NormalizedPath> {
    let candidate = selector
        .strip_prefix("UF2=")
        .or_else(|| selector.strip_prefix("uf2="))?;
    Some(NormalizedPath::new(candidate))
}

/// Discover candidate Linux USB mass-storage block devices matching Adafruit /
/// Seeed nRF52 UF2 bootloaders (supporting superfloppy whole-disk FAT volumes
/// without `-part1` as well as partitioned ones).
fn nrf52_block_devices(by_id: &Path, by_label: &Path) -> Vec<NormalizedPath> {
    let mut out = BTreeSet::new();
    if let Ok(entries) = fs::read_dir(by_label) {
        for entry in entries.flatten() {
            let upper = entry.file_name().to_string_lossy().to_ascii_uppercase();
            if upper.contains("XIAO")
                || upper.contains("NRF52")
                || upper.contains("FTHR840")
                || upper.contains("BOOT")
                || upper.contains("NICENANO")
            {
                out.insert(NormalizedPath::new(entry.path()));
            }
        }
    }
    if let Ok(entries) = fs::read_dir(by_id) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_uppercase();
            if !name.starts_with("USB-") || name.contains("RPI_RP2") {
                continue;
            }
            if name.contains("XIAO")
                || name.contains("NRF")
                || name.contains("ADAFRUIT")
                || name.contains("UF2")
            {
                out.insert(NormalizedPath::new(entry.path()));
            }
        }
    }
    out.into_iter().collect()
}

/// Best-effort mount of any nRF52 UF2 block device on Linux (`udisksctl`).
pub fn try_mount_nrf52_uf2_devices() -> bool {
    let devices = nrf52_block_devices(
        Path::new("/dev/disk/by-id"),
        Path::new("/dev/disk/by-label"),
    );
    let device_strs: Vec<String> = devices
        .iter()
        .map(|d| d.to_string_lossy().into_owned())
        .collect();
    let refs: Vec<&str> = device_strs.iter().map(String::as_str).collect();
    fbuild_core::platform::device::mount_block_devices(&refs);
    !devices.is_empty()
}

/// Write encoded UF2 blocks to `<volume>/NEW.UF2`.
///
/// The nRF52 UF2 bootloader immediately resets and ejects the volume once the
/// final block is accepted, so an I/O disconnect right at flush/close after all
/// bytes have been written is treated as success.
pub fn write_uf2_to_volume(uf2: &[u8], volume: &Path) -> Result<NormalizedPath> {
    if !has_nrf52_uf2_marker(volume) {
        return Err(FbuildError::DeployFailed(format!(
            "{} does not contain an nRF52 INFO_UF2.TXT",
            volume.display()
        )));
    }
    let destination = NormalizedPath::new(volume).join("NEW.UF2");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&destination)
        .map_err(|e| {
            FbuildError::DeployFailed(format!("failed to open {}: {e}", destination.display()))
        })?;
    let mut written = 0usize;
    while written < uf2.len() {
        match file.write(&uf2[written..]) {
            Ok(0) => {
                return Err(FbuildError::DeployFailed(format!(
                    "short write to {} ({written} of {} bytes)",
                    destination.display(),
                    uf2.len()
                )));
            }
            Ok(n) => written += n,
            Err(e) if written == uf2.len() => {
                tracing::debug!(error = %e, "UF2 volume ejected at final write");
                break;
            }
            Err(e) => {
                return Err(FbuildError::DeployFailed(format!(
                    "failed writing {} ({written} of {} bytes): {e}",
                    destination.display(),
                    uf2.len()
                )));
            }
        }
    }
    let _ = file.flush();
    let _ = file.sync_all();
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_accepts_xiao_nrf52_and_rejects_rp2040() {
        let tmp = tempfile::tempdir().unwrap();
        let xiao = tmp.path().join("XIAO-SENSE");
        let pico = tmp.path().join("RPI-RP2");
        fs::create_dir_all(&xiao).unwrap();
        fs::create_dir_all(&pico).unwrap();
        fs::write(
            xiao.join("INFO_UF2.TXT"),
            "UF2 Bootloader 0.6.1\nModel: Seeed XIAO nRF52840 Sense\nBoard-ID: Seeed_XIAO_nRF52840_Sense\nSoftDevice: S140 7.3.0\n",
        )
        .unwrap();
        fs::write(
            pico.join("INFO_UF2.TXT"),
            "UF2 Bootloader v3.0\nModel: Raspberry Pi RP2\nBoard-ID: RPI-RP2\n",
        )
        .unwrap();

        assert!(has_nrf52_uf2_marker(&xiao));
        assert!(!has_nrf52_uf2_marker(&pico));
        assert_eq!(
            find_nrf52_uf2_volumes(&[NormalizedPath::new(tmp.path())]),
            vec![NormalizedPath::new(&xiao)]
        );
    }

    #[test]
    fn block_device_filter_picks_nrf_and_skips_rp2() {
        let by_id = tempfile::tempdir().unwrap();
        let by_label = tempfile::tempdir().unwrap();
        fs::write(
            by_id.path().join("usb-Seeed_XIAO_nRF52840_Sense_1234-0:0"),
            [],
        )
        .unwrap();
        fs::write(by_id.path().join("usb-RPI_RP2_E0C91234-part1"), []).unwrap();
        fs::write(by_label.path().join("XIAO-SENSE"), []).unwrap();

        let found = nrf52_block_devices(by_id.path(), by_label.path());
        assert_eq!(found.len(), 2);
        assert!(
            found
                .iter()
                .all(|p| !p.to_string_lossy().contains("RPI_RP2"))
        );
    }
}
