//! ESP32 deployer using esptool.py.
//!
//! Flashes firmware to ESP32 boards via serial port using esptool.
//! Bootloader offset varies by MCU:
//! - `0x1000`: esp32, esp32s2
//! - `0x0`: esp32c2, esp32c3, esp32c5, esp32c6, esp32h2, esp32s3
//! - `0x2000`: esp32p4
//!
//! This file is the module entrypoint; the implementation is split
//! across sibling files to keep each one under the LOC gate:
//!
//! * `deployer` — [`Esp32Deployer`], [`EsptoolParams`], esptool argv,
//!   verify/write paths, and the [`crate::Deployer`] impl.
//! * `board_port` — follows the board by USB serial from one esptool run to
//!   the next, across a re-enumeration.
//! * `verify`   — `FlashRegion`, `RegionVerifyResult`, `VerifyOutcome`,
//!   and the `parse_verify_regions` helper.
//! * `region`   — single file-at-offset flash/verify for `fbuild uploadfs`
//!   ([`RegionFlashResult`]).
//! * `qemu`     — QEMU flash-image assembly and argv builders.
//! * `image`    — ESP image header constants, byte patching, checksum
//!   and SHA-256 trailer repair, and raw binary I/O helpers.
//! * `native_usb` — 1200-bps bootloader entry for S2/S3 TinyUSB CDC apps.
//! * `native_fallback` — which native verify/write failures fall back to
//!   `esptool` and which must surface (`PortStillHeld`, FastLED/fbuild#2709).
//! * `parse`    — Hex offset / flash-size string parsers shared across
//!   the submodules.
//! * `flash_size` — declared-vs-detected flash-size preflight that refuses a
//!   flash whose image header cannot boot on the attached chip
//!   (FastLED/fbuild#1992).
//! * `write_step` — the `write-flash` child, attaching to the bootloader the
//!   flash-size preflight left running instead of resetting the chip a second
//!   time (FastLED/fbuild#2260).
//!
//! All submodules are private; only the types re-exported below form
//! the public API.

mod board_port;
#[cfg(test)]
mod board_port_tests;
mod deployer;
#[cfg(test)]
mod deployer_containment_tests;
mod flash_size;
#[cfg(test)]
mod flash_size_tests;
mod image;
#[cfg(feature = "espflash-native")]
mod native_fallback;
mod native_usb;
#[cfg(test)]
mod otadata_tests;
mod parse;
mod qemu;
mod region;
#[cfg(test)]
mod region_tests;
#[cfg(test)]
mod tests;
mod verify;
mod write_step;

pub use deployer::{Esp32Deployer, EsptoolParams};
pub use qemu::{
    build_qemu_args, build_qemu_esp32s3_args, create_qemu_flash_image,
    resolve_qemu_flash_size_bytes,
};
pub use region::RegionFlashResult;
pub use verify::{
    DEFAULT_OTADATA_OFFSET, FlashRegion, RegionVerifyResult, VerifyOutcome,
    parse_otadata_offset_from_partitions, parse_verify_regions, parse_verify_regions_with_otadata,
    resolve_boot_app0_region,
};
