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
//!
//! Skipping that reset has a second effect. Opening a serial port on Linux and
//! macOS asserts DTR and RTS, and only the `--before` reset releases DTR
//! again. esptool's `--after hard-reset` then pulses RTS alone, so the lines
//! go (1,1) -> (1,0) and never through DTR=0/RTS=1, the state that resets the
//! chip: it stays in the flasher stub, silent. fbuild therefore boots the
//! application itself after a handover write (FastLED/fbuild#2628). On
//! Windows esptool releases both lines before opening, so its reset works.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use fbuild_core::Result;
use fbuild_core::subprocess::{ToolOutput, run_command};

use super::board_port::BoardPort;
use super::deployer::Esp32Deployer;
use super::flash_size::ProbeHandover;
use super::verify::FlashRegion;

/// Budget for [`AppReset`]: opening the port plus two 100 ms waits.
const APP_RESET_TIMEOUT: Duration = Duration::from_secs(5);

/// Resets the chip on a port into its application.
pub(super) type AppReset = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;

/// The production [`AppReset`]: the sequence `fbuild reset` uses.
pub(super) fn boot_application(port: &str) -> Result<()> {
    crate::reset::reset_device("esp32", port, false).map(|_| ())
}

impl Esp32Deployer {
    /// Run `esptool write-flash` for `regions` (`None` = the default deploy
    /// set), attaching to the bootloader the preflight left behind when it
    /// left one.
    pub(super) async fn run_write_flash(
        &self,
        firmware_path: &Path,
        board: &mut BoardPort,
        regions: Option<&[FlashRegion]>,
        handover: ProbeHandover,
    ) -> Result<ToolOutput> {
        board.follow().await?;
        let before = handover.before_reset(&self.before_reset).to_string();
        let result = self
            .exec_write_flash(firmware_path, board.port(), regions, &before)
            .await?;
        if before == self.before_reset {
            return Ok(result);
        }
        if result.success() {
            return Ok(self.boot_after_handover(board.port(), result).await);
        }
        tracing::warn!(
            port = board.port(),
            "write-flash could not attach to the flash-id handover (exit {}); \
             retrying with --before {}",
            result.exit_code,
            self.before_reset
        );
        board.follow().await?;
        self.exec_write_flash(firmware_path, board.port(), regions, &self.before_reset)
            .await
    }

    /// Start the application esptool's final reset left waiting. The image is
    /// already verified, so a failure here is a warning, not a failed deploy.
    async fn boot_after_handover(&self, port: &str, mut result: ToolOutput) -> ToolOutput {
        // On native USB-OTG esptool resets through the watchdog instead, which
        // does not depend on the control lines.
        if fbuild_core::platform::host::is_windows()
            || self.after_reset != "hard-reset"
            || result.stdout.contains("with a watchdog")
        {
            return result;
        }
        let app_reset = Arc::clone(&self.app_reset);
        let target = port.to_string();
        let reset = tokio::time::timeout(
            APP_RESET_TIMEOUT,
            tokio::task::spawn_blocking(move || app_reset(&target)),
        )
        .await;
        let error = match reset {
            Ok(Ok(Ok(()))) => return result,
            Ok(Ok(Err(error))) => error.to_string(),
            Ok(Err(error)) => error.to_string(),
            Err(_) => format!("no answer within {}s", APP_RESET_TIMEOUT.as_secs()),
        };
        let warning = format!(
            "warning: the firmware was written, but {port} could not be reset to start it \
             ({error}); run `fbuild reset -p {port}`"
        );
        tracing::warn!("{warning}");
        result.stderr.push_str(&warning);
        result.stderr.push('\n');
        result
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
