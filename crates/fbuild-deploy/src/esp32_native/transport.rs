//! Transport-layer helpers shared by the native verify and write paths:
//! chip / reset-string parsing, local MD5, USB port discovery, and the
//! per-region stdout renderer.

use std::path::Path;
use std::str::FromStr;

use espflash::connection::{ResetAfterOperation, ResetBeforeOperation};
use espflash::target::Chip;
use md5::{Digest, Md5};
use serialport::{SerialPortInfo, SerialPortType, UsbPortInfo};

use fbuild_core::path::normalize;
use fbuild_core::{FbuildError, Result};

use crate::esp32::{FlashRegion, RegionVerifyResult};

/// Parse a chip name string (`"esp32s3"`, `"esp32c6"`, ...) into
/// espflash's [`Chip`] enum.
///
/// espflash derives [`strum::EnumString`] with `serialize_all =
/// "lowercase"` on `Chip`, so this is a thin wrapper around the existing
/// `FromStr` impl. Kept as a named helper so error messages point at
/// this module instead of at espflash internals.
pub(super) fn parse_chip(name: &str) -> Result<Chip> {
    Chip::from_str(&name.to_ascii_lowercase()).map_err(|_| {
        FbuildError::DeployFailed(format!(
            "native verify: unknown chip name '{}' (espflash does not recognize it)",
            name
        ))
    })
}

pub(super) fn parse_before_reset(s: &str) -> Result<ResetBeforeOperation> {
    // Match the esptool CLI spellings we already accept in board JSON.
    match s {
        "default-reset" | "default_reset" => Ok(ResetBeforeOperation::DefaultReset),
        "no-reset" | "no_reset" => Ok(ResetBeforeOperation::NoReset),
        "no-reset-no-sync" | "no_reset_no_sync" => Ok(ResetBeforeOperation::NoResetNoSync),
        "usb-reset" | "usb_reset" => Ok(ResetBeforeOperation::UsbReset),
        other => Err(FbuildError::DeployFailed(format!(
            "native verify: unsupported before-reset mode '{}'",
            other
        ))),
    }
}

pub(super) fn parse_after_reset(s: &str) -> Result<ResetAfterOperation> {
    match s {
        "hard-reset" | "hard_reset" => Ok(ResetAfterOperation::HardReset),
        "no-reset" | "no_reset" => Ok(ResetAfterOperation::NoReset),
        "no-reset-no-stub" | "no_reset_no_stub" => Ok(ResetAfterOperation::NoResetNoStub),
        "watchdog-reset" | "watchdog_reset" => Ok(ResetAfterOperation::WatchdogReset),
        other => Err(FbuildError::DeployFailed(format!(
            "native verify: unsupported after-reset mode '{}'",
            other
        ))),
    }
}

/// MD5 of a local buffer as the big-endian `u128` that espflash's
/// `checksum_md5` returns, so the two compare with `==`.
pub(super) fn local_md5(bytes: &[u8]) -> u128 {
    let mut hasher = Md5::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let arr: [u8; 16] = digest.into();
    u128::from_be_bytes(arr)
}

/// Best-effort USB VID/PID lookup for the opened port, mirroring
/// espflash's own CLI fallback. Failure → zeros, which just means
/// reset-strategy selection uses generic defaults.
pub(super) fn discover_usb_port_info(port: &str) -> UsbPortInfo {
    let ports = serialport::available_ports().unwrap_or_else(|e| {
        tracing::debug!("native verify: available_ports failed: {}", e);
        Vec::new()
    });
    find_usb_port_info(ports, port).unwrap_or(UsbPortInfo {
        vid: 0,
        pid: 0,
        serial_number: None,
        manufacturer: None,
        product: None,
        interface: None,
    })
}

/// The USB identity of `port` among `ports`.
///
/// The OS lists device nodes (`/dev/ttyACM0`), while the user may name the port
/// by a stable alias such as `/dev/serial/by-id/...`. A missed match is not
/// harmless: espflash then drives a USB-Serial/JTAG chip with the reset sequence
/// for a UART bridge, which can drop the port off the bus just before the
/// esptool fallback opens it (FastLED/fbuild#2642).
pub(super) fn find_usb_port_info(ports: Vec<SerialPortInfo>, port: &str) -> Option<UsbPortInfo> {
    // udev aliases are one relative link, e.g. `../../ttyACM0`.
    let device = std::fs::read_link(port).ok().map(|target| {
        let dir = Path::new(port).parent().unwrap_or(Path::new(""));
        normalize(&dir.join(target))
    });
    ports.into_iter().find_map(|candidate| {
        let named = candidate.port_name == port
            || device.as_deref() == Some(Path::new(&candidate.port_name));
        match candidate.port_type {
            SerialPortType::UsbPort(info) if named => Some(info),
            _ => None,
        }
    })
}

/// An Espressif USB port as the OS lists it.
#[cfg(test)]
pub(super) fn listed_usb_port(name: &str, pid: u16) -> SerialPortInfo {
    SerialPortInfo {
        port_name: name.to_string(),
        port_type: SerialPortType::UsbPort(UsbPortInfo {
            vid: 0x303a,
            pid,
            serial_number: None,
            manufacturer: None,
            product: None,
            interface: None,
        }),
    }
}

/// Render a compact text description of the per-region results that
/// callers can log or return in `VerifyOutcome::Match::stdout`. Keeps
/// the outcome surface identical between the esptool and native paths
/// for anything that reads `stdout` for display.
pub(super) fn render_native_stdout(results: &[RegionVerifyResult]) -> String {
    let mut out = String::new();
    for r in results {
        let name = match r.region {
            FlashRegion::Bootloader => "bootloader",
            FlashRegion::Partitions => "partitions",
            FlashRegion::Firmware => "firmware",
        };
        let verdict = if r.matched {
            "Verification successful (digest matched)."
        } else {
            "Verification failed (digest mismatch)."
        };
        out.push_str(&format!("native verify: {}: {}\n", name, verdict));
    }
    out
}

pub(super) fn region_name(r: FlashRegion) -> &'static str {
    match r {
        FlashRegion::Bootloader => "bootloader",
        FlashRegion::Partitions => "partitions",
        FlashRegion::Firmware => "firmware",
    }
}
