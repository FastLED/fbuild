//! The `esptool write-flash` step, done in the chip state the flash-size
//! preflight handed over (FastLED/fbuild#2260).
//!
//! The preflight runs `flash-id --after no-reset --baud <deploy baud>`, so on
//! success the chip is still in the ROM/stub flasher and already answers at
//! the baud the write will use. The write can therefore attach with
//! `--before no-reset` and skip the second reset of the pair, which is what
//! costs a USB-JTAG re-enumeration between the two esptool processes — the
//! window where the intermittent ~2.5 s connect settle lived.
//!
//! The optimisation must never make a flashable board fail, so a write that
//! cannot attach to the handover (a chip that dropped off the stub, a port
//! that renumbered) is retried once with the configured `--before` reset —
//! the exact argv a deploy has always used.

use std::path::Path;

use fbuild_core::Result;
use fbuild_core::subprocess::{ToolOutput, run_command};

use super::deployer::Esp32Deployer;
use super::flash_size::ProbeHandover;
use super::verify::FlashRegion;

impl Esp32Deployer {
    /// Run `esptool write-flash` for `regions` (`None` = the default deploy
    /// set), attaching to the bootloader the preflight left behind when it
    /// left one.
    pub(super) async fn run_write_flash(
        &self,
        firmware_path: &Path,
        port: &str,
        regions: Option<&[FlashRegion]>,
        handover: ProbeHandover,
    ) -> Result<ToolOutput> {
        let before = handover.before_reset(&self.before_reset).to_string();
        let result = self
            .exec_write_flash(firmware_path, port, regions, &before)
            .await?;
        if result.success() || before == self.before_reset {
            return Ok(result);
        }
        tracing::warn!(
            port,
            "write-flash could not attach to the flash-id handover (exit {}); \
             retrying with --before {}",
            result.exit_code,
            self.before_reset
        );
        self.exec_write_flash(firmware_path, port, regions, &self.before_reset)
            .await
    }

    /// One `write-flash` invocation. Separate from [`Self::run_write_flash`]
    /// so the retry re-runs the child with the configured reset instead of
    /// reusing the failed argv.
    async fn exec_write_flash(
        &self,
        firmware_path: &Path,
        port: &str,
        regions: Option<&[FlashRegion]>,
        before_reset: &str,
    ) -> Result<ToolOutput> {
        let args =
            self.build_write_flash_args_with_before(firmware_path, port, regions, before_reset);
        let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        if self.verbose {
            tracing::info!("write-flash: {}", args.join(" "));
        }
        tracing::info!(
            "flashing {}{} to {} via esptool ({}, --before {})",
            firmware_path.display(),
            match regions {
                Some(regions) => format!(" ({regions:?})"),
                None => String::new(),
            },
            port,
            self.chip,
            before_reset
        );
        let env_overlay =
            fbuild_core::subprocess::bare_name_path_overlay(&args[0], self.caller_path.as_deref());
        run_command(
            &args_ref,
            None,
            env_overlay.as_deref(),
            Some(self.flash_timeout),
        )
        .await
    }
}
