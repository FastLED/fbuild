//! Declared-vs-detected flash-size preflight for `fbuild deploy`
//! (FastLED/fbuild#1992).
//!
//! `fbuild deploy` used to pass the board JSON's `upload.flash_size` straight
//! to `esptool write-flash --flash-size`, which patches the image header. The
//! board JSON describes the board *family*, not the module actually attached
//! (`esp32-c6-devkitc-1` declares 8 MB; the ESP32-C6FH4 module on the desk is
//! a 4 MB part, i.e. `esp32-c6-devkitm-1`). Nothing checked the two against
//! each other, so the write verified, fbuild printed `deploy succeeded`, and
//! the app then panicked at boot:
//!
//! ```text
//! E (142) spi_flash: Detected size(4096k) smaller than the size in the binary
//!   image header(8192k). Probe failed.
//! assert failed: __esp_system_init_fn_init_flash startup_funcs.c_id:118
//! ```
//!
//! esptool itself only warns (`Set flash_size 8MB is larger than the available
//! flash size of 4MB`) and exits 0. This module asks the chip
//! (`esptool flash-id`) before writing and refuses the flash with an
//! actionable message instead of producing a device that cannot boot.
//!
//! The probe is best-effort: an unparseable or failed `flash-id` leaves the
//! deploy unchanged (`Unknown`), because a working deploy must never be
//! blocked by a diagnostic. `FBUILD_SKIP_FLASH_SIZE_PREFLIGHT=1` (or
//! `fbuild deploy --skip-flash-size-preflight`, which forwards the decision
//! through the daemon request) skips it outright.

use std::time::Duration;

use fbuild_core::Result;
use fbuild_core::subprocess::run_command;

use super::parse::{parse_detected_flash_size, parse_flash_size_bytes};

/// Budget for the `esptool flash-id` probe. A stub upload plus a JEDEC read is
/// sub-second over USB-CDC (0.65 s measured on an ESP32-C6FH4); the budget
/// only bounds a wedged serial stack, mirroring `DEFAULT_FLASH_TIMEOUT`.
pub(super) const FLASH_ID_TIMEOUT: Duration = Duration::from_secs(20);

/// Outcome of comparing the declared image-header size with the chip's own
/// flash size.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FlashSizeVerdict {
    /// The declared size fits the chip (equal, or smaller than it).
    Fits,
    /// The image header declares more flash than the chip has: booting it
    /// trips the `spi_flash` probe assert.
    Exceeds { declared: u64, detected: u64 },
    /// One side is unparseable/absent, so no verdict is possible.
    Unknown,
}

pub(super) fn flash_size_verdict(declared: Option<u64>, detected: Option<u64>) -> FlashSizeVerdict {
    match (declared, detected) {
        (Some(declared), Some(detected)) if declared > detected => {
            FlashSizeVerdict::Exceeds { declared, detected }
        }
        (Some(_), Some(_)) => FlashSizeVerdict::Fits,
        _ => FlashSizeVerdict::Unknown,
    }
}

/// Render a byte count the way the board JSONs spell it (`4MB`, `512KB`).
pub(super) fn describe_flash_size(bytes: u64) -> String {
    const MB: u64 = 1024 * 1024;
    const KB: u64 = 1024;
    if bytes >= MB {
        format!("{}MB", bytes / MB)
    } else {
        format!("{}KB", bytes / KB)
    }
}

/// The refusal. It names both numbers, the board-file field to change, and the
/// boot failure being prevented, because the fix is a one-line config edit the
/// user cannot infer from esptool's warning alone.
pub(super) fn mismatch_message(chip: &str, declared: u64, detected: u64) -> String {
    format!(
        "the {chip} on this port reports {} of flash, but the build targets {}. \
         Flashing it would produce a device that panics at boot \
         (`spi_flash: Detected size(Nk) smaller than the size in the binary image header(Mk)`, \
         then `assert failed: __esp_system_init_fn_init_flash`). \
         Set `board_upload.flash_size = {}` in platformio.ini (or select the board JSON that \
         matches the attached module) and rebuild before deploying. \
         Set FBUILD_SKIP_FLASH_SIZE_PREFLIGHT=1 (or pass --skip-flash-size-preflight) \
         to flash anyway.",
        describe_flash_size(detected),
        describe_flash_size(declared),
        describe_flash_size(detected)
    )
}

/// Decide whether the preflight is skipped.
///
/// `explicit` is the caller's forwarded `--skip-flash-size-preflight`. It must
/// be a parameter, not an env read: the preflight runs inside the deployer,
/// which runs inside the daemon, and a long-lived daemon never inherits the
/// requesting CLI's environment — so the documented env hatch was inert for
/// `fbuild deploy` (FastLED/fbuild#2279). The env var stays as the fallback for
/// in-process callers (`uploadfs`).
pub(super) fn preflight_skipped(explicit: bool) -> bool {
    explicit || std::env::var_os("FBUILD_SKIP_FLASH_SIZE_PREFLIGHT").is_some()
}

/// esptool's spelling of "do not reset the chip before talking to it".
pub(super) const NO_RESET: &str = "no-reset";

/// The chip state the flash-size preflight hands to the write that follows.
///
/// `flash-id` runs with `--after no-reset` and at the deploy's own baud rate
/// (FastLED/fbuild#2260), so on success the chip is left in the ROM/stub
/// flasher with a link that already answers at that baud. The `write-flash`
/// that immediately follows can therefore attach with `--before no-reset`
/// instead of resetting the chip a second time: that reset costs a USB-JTAG
/// re-enumeration, which is the window where the intermittent ~2.5 s connect
/// settle lived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ProbeHandover {
    left_in_bootloader: bool,
}

impl ProbeHandover {
    /// Nothing is known about the chip (the preflight was skipped or came
    /// back without a flash size), so the write must reset it as it always
    /// has.
    pub(super) const fn not_probed() -> Self {
        Self {
            left_in_bootloader: false,
        }
    }

    /// The probe ended with `--after no-reset`, so the stub is still running
    /// and the write may skip its own reset.
    const fn in_bootloader() -> Self {
        Self {
            left_in_bootloader: true,
        }
    }

    /// The `--before` value the write should use: the configured reset unless
    /// the probe already left the chip in the bootloader.
    pub(super) fn before_reset<'a>(&self, configured: &'a str) -> &'a str {
        if self.left_in_bootloader {
            NO_RESET
        } else {
            configured
        }
    }
}

/// Build the `esptool flash-id` argv. Pure so the layout is unit-testable
/// without hardware; the leading element is the resolved esptool exactly like
/// the write/verify argv builders.
///
/// `--after no-reset` is deliberate (FastLED/fbuild#2260): this probe runs
/// immediately before the `write-flash` it guards, and that write ends with
/// its own reset. Resetting here buys nothing and costs a USB-JTAG
/// re-enumeration between the two esptool processes — which is where the
/// deploy latency spread (0.6 s of probe time, and the intermittent ~2.5 s
/// connect settle) comes from. Leaving the chip in the bootloader also means
/// `write-flash` attaches to a device that is already enumerating steadily
/// instead of one that is resetting.
pub(super) fn build_flash_id_args(
    esptool: &[String],
    chip: &str,
    port: &str,
    baud: &str,
) -> Vec<String> {
    let mut args = esptool.to_vec();
    args.extend([
        "--chip".to_string(),
        chip.to_string(),
        "--port".to_string(),
        port.to_string(),
        "--baud".to_string(),
        baud.to_string(),
        "--after".to_string(),
        NO_RESET.to_string(),
        "flash-id".to_string(),
    ]);
    args
}

async fn probe_detected_flash_size(
    esptool: &[String],
    chip: &str,
    port: &str,
    baud: &str,
    caller_path: Option<&str>,
    timeout: Duration,
) -> Option<u64> {
    if esptool.is_empty() {
        return None;
    }
    let args = build_flash_id_args(esptool, chip, port, baud);
    let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let env_overlay = fbuild_core::subprocess::bare_name_path_overlay(&args[0], caller_path);
    let result = run_command(&args_ref, None, env_overlay.as_deref(), Some(timeout))
        .await
        .ok()?;
    if !result.success() {
        return None;
    }
    parse_detected_flash_size(&result.stdout).or_else(|| parse_detected_flash_size(&result.stderr))
}

/// Everything the preflight needs to run `esptool flash-id` against one port.
///
/// A struct rather than a parameter list: the probe, the baud it hands the
/// write, and the budget it runs under are one request, and threading eight
/// arguments through the deployer is what `clippy::too_many_arguments` exists
/// to stop.
pub(super) struct ProbeRequest<'a> {
    /// The resolved esptool, exactly as the write argv will spell it.
    pub esptool: &'a [String],
    pub chip: &'a str,
    pub port: &'a str,
    /// The baud the write that follows will use. The probe runs at it too, so
    /// the stub it leaves running answers the write's sync at the same speed.
    pub baud: &'a str,
    /// The board JSON's `upload.flash_size`, i.e. what the image header will
    /// declare.
    pub flash_size_label: &'a str,
    pub caller_path: Option<&'a str>,
    pub deploy_timeout: Duration,
    /// The caller's forwarded `--skip-flash-size-preflight`.
    pub skip: bool,
}

/// Refuse a flash whose image header declares more flash than the chip has.
///
/// Called before every ESP32 write path (native and esptool). `Err` means the
/// image cannot boot on this part, so nothing is written; `Ok` carries the
/// [`ProbeHandover`] describing what state the probe left the chip in.
pub(super) async fn ensure_flash_size_fits(request: ProbeRequest<'_>) -> Result<ProbeHandover> {
    let ProbeRequest {
        esptool,
        chip,
        port,
        baud,
        flash_size_label,
        caller_path,
        deploy_timeout,
        skip,
    } = request;
    if preflight_skipped(skip) {
        tracing::info!("flash-size preflight skipped (--skip-flash-size-preflight)");
        return Ok(ProbeHandover::not_probed());
    }
    // `esptool write-flash --flash-size <label>` patches the image header from
    // this label, so the label is what the chip will be asked to boot.
    let declared = parse_flash_size_bytes(flash_size_label).ok();
    // Never let the diagnostic outlast the flash it is guarding: a wedged
    // serial stack should still reach the flash's own containment budget.
    let probe_budget = FLASH_ID_TIMEOUT.min(deploy_timeout);
    let detected =
        probe_detected_flash_size(esptool, chip, port, baud, caller_path, probe_budget).await;
    match flash_size_verdict(declared, detected) {
        FlashSizeVerdict::Exceeds {
            declared: declared_bytes,
            detected: detected_bytes,
        } => Err(fbuild_core::FbuildError::DeployFailed(mismatch_message(
            chip,
            declared_bytes,
            detected_bytes,
        ))),
        FlashSizeVerdict::Fits => Ok(ProbeHandover::in_bootloader()),
        FlashSizeVerdict::Unknown => {
            tracing::warn!(
                port,
                "flash-id probe gave no flash size; skipping the declared-vs-detected flash check"
            );
            Ok(ProbeHandover::not_probed())
        }
    }
}
