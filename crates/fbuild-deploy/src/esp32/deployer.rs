//! `Esp32Deployer` core: construction, args, verify and write paths, and
//! the [`Deployer`] trait implementation.

use std::path::Path;

use fbuild_core::path::NormalizedPath;

use fbuild_core::Result;
use fbuild_core::subprocess::run_command;

use super::board_port::{BoardPort, PortHost};
#[cfg(feature = "espflash-native")]
use super::parse::parse_hex_offset_u32;
use super::verify::{
    FlashRegion, VerifyOutcome, parse_verify_regions_with_otadata, resolve_boot_app0_region,
};
use crate::{DeployOutcome, Deployer, DeploymentResult};

/// Esptool flash parameters sourced from MCU config JSON.
///
/// All fields correspond to `esptool` section fields in the MCU config.
pub struct EsptoolParams {
    pub flash_mode: String,
    pub flash_freq: String,
    pub flash_size: String,
    pub default_baud: String,
    pub before_reset: String,
    pub after_reset: String,
}

/// ESP32 deployer using `esptool`.
pub struct Esp32Deployer {
    /// MCU chip type for esptool --chip flag (e.g. "esp32c6").
    pub(super) chip: String,
    /// Baud rate for flashing (e.g. "460800").
    pub(super) baud_rate: String,
    /// Flash offsets.
    pub(super) bootloader_offset: String,
    pub(super) partitions_offset: String,
    pub(super) firmware_offset: String,
    /// Flash mode for esptool (e.g. "dio", "qio").
    pub(super) flash_mode: String,
    /// Flash frequency for esptool (e.g. "80m", "40m").
    pub(super) flash_freq: String,
    /// Flash size for esptool (e.g. "4MB", "8MB").
    pub(super) flash_size: String,
    /// Reset mode before flashing.
    pub(super) before_reset: String,
    /// Reset mode after flashing.
    pub(super) after_reset: String,
    pub(super) verbose: bool,
    /// Route `verify-flash` through the native [`espflash`] crate
    /// instead of the Python `esptool` subprocess.
    ///
    /// The daemon sets this from the `FBUILD_USE_ESPFLASH_VERIFY` env
    /// var. When enabled, the deployer still falls back to esptool if
    /// the native path fails on a given board or host.
    ///
    /// Only compiled in when the `espflash-native` cargo feature is
    /// enabled.
    #[cfg(feature = "espflash-native")]
    pub(super) use_native_verify: bool,
    /// Route `write-flash` through the native [`espflash`] crate
    /// instead of the Python `esptool` subprocess (issue #66).
    ///
    /// The daemon sets this from the `FBUILD_USE_ESPFLASH_WRITE` env
    /// var, independently of `use_native_verify`. When enabled, the
    /// deployer still falls back to esptool if the native path fails.
    ///
    /// Feature-gated — see `use_native_verify`.
    #[cfg(feature = "espflash-native")]
    pub(super) use_native_write: bool,
    /// The requesting CLI's PATH. Without a resolved `esptool_path`,
    /// `esptool` is spawned as a bare name (see
    /// [`Esp32Deployer::find_esptool`]), so without this it would resolve
    /// against the long-lived daemon's boot-time PATH
    /// (FastLED/fbuild#1234). `None` keeps legacy daemon-env behavior.
    pub(super) caller_path: Option<String>,
    /// The esptool the build resolved (`FBUILD_ESPTOOL_PATH` or the
    /// provisioned `tool-esptoolpy` package). `None` falls back to a bare
    /// `esptool` PATH lookup (FastLED/fbuild#1616).
    pub(super) esptool_path: Option<NormalizedPath>,
    /// Wall-clock budget for the external `esptool write-flash` child.
    ///
    /// The budget is what turns a wedged external flash tool into a
    /// contained [`fbuild_core::FbuildError::Timeout`] instead of a hung
    /// deploy (FastLED/fbuild#1329). It is a field, not a literal, so the
    /// containment test can drive the timeout path in under a second
    /// rather than waiting two minutes.
    pub(super) flash_timeout: std::time::Duration,
    /// Skip the declared-vs-detected flash-size preflight (`esptool flash-id`)
    /// before writing.
    ///
    /// The escape hatch is documented on the refusal itself, but the daemon
    /// does not inherit the requesting CLI's environment, so reading the env
    /// var here only ever saw the daemon's own boot-time env — a live daemon
    /// made the hatch inert (FastLED/fbuild#2279). The request forwards this
    /// flag explicitly, exactly like `prebuilt_libs` (#2196). The env var is
    /// still honoured as a fallback for in-process callers (e.g. `uploadfs`).
    pub(super) skip_flash_size_preflight: bool,
    /// Boots the application after a write that attached with
    /// `--before no-reset`. A field so tests can observe it without a port.
    pub(super) app_reset: super::write_step::AppReset,
    /// Port enumeration behind [`BoardPort`]. A field so tests can replay a
    /// USB re-enumeration.
    pub(super) port_host: PortHost,
}

/// Default external `esptool write-flash` budget: a full 4 MB flash on a
/// slow USB-CDC stack takes ~40 s with headroom for stub-upload retries.
pub(super) const DEFAULT_FLASH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[cfg(feature = "espflash-native")]
pub(super) use super::native_fallback::{
    native_verify_or_fallback_outcome, native_write_or_fallback_outcome,
};

fn bytes_to_flash_size(bytes: Option<u64>, default: &str) -> String {
    match bytes {
        Some(sz) if sz >= 128 * 1024 * 1024 => "128MB",
        Some(sz) if sz >= 64 * 1024 * 1024 => "64MB",
        Some(sz) if sz >= 32 * 1024 * 1024 => "32MB",
        Some(sz) if sz >= 16 * 1024 * 1024 => "16MB",
        Some(sz) if sz >= 8 * 1024 * 1024 => "8MB",
        Some(sz) if sz >= 4 * 1024 * 1024 => "4MB",
        Some(sz) if sz >= 2 * 1024 * 1024 => "2MB",
        Some(sz) if sz >= 1024 * 1024 => "1MB",
        _ => default,
    }
    .to_string()
}

#[cfg(feature = "espflash-native")]
fn native_write_supported_for_chip(chip: &str) -> bool {
    const NATIVE_WRITE_UNSUPPORTED_CHIPS: &[&str] = &["esp32c6", "esp32s3"];
    !NATIVE_WRITE_UNSUPPORTED_CHIPS
        .iter()
        .any(|unsupported| chip.eq_ignore_ascii_case(unsupported))
}

impl Esp32Deployer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chip: &str,
        baud_rate: &str,
        bootloader_offset: &str,
        partitions_offset: &str,
        firmware_offset: &str,
        esptool_params: &EsptoolParams,
        verbose: bool,
    ) -> Self {
        Self {
            chip: chip.to_string(),
            baud_rate: baud_rate.to_string(),
            bootloader_offset: bootloader_offset.to_string(),
            partitions_offset: partitions_offset.to_string(),
            firmware_offset: firmware_offset.to_string(),
            flash_mode: esptool_params.flash_mode.clone(),
            flash_freq: esptool_params.flash_freq.clone(),
            flash_size: esptool_params.flash_size.clone(),
            before_reset: esptool_params.before_reset.clone(),
            after_reset: esptool_params.after_reset.clone(),
            verbose,
            #[cfg(feature = "espflash-native")]
            use_native_verify: false,
            #[cfg(feature = "espflash-native")]
            use_native_write: false,
            caller_path: None,
            esptool_path: None,
            flash_timeout: DEFAULT_FLASH_TIMEOUT,
            skip_flash_size_preflight: false,
            app_reset: std::sync::Arc::new(super::write_step::boot_application),
            port_host: PortHost::live(),
        }
    }

    /// Opt this deployer into the native espflash-based verify path
    /// (issue #66). Independent of `with_native_write`.
    ///
    /// Only present when the `espflash-native` cargo feature is enabled;
    /// without it the esptool-subprocess path is the only code path.
    #[cfg(feature = "espflash-native")]
    #[must_use]
    pub fn with_native_verify(mut self, enabled: bool) -> Self {
        self.use_native_verify = enabled;
        self
    }

    /// Opt this deployer into the native espflash-based write-flash
    /// path (issue #66). Independent of `with_native_verify`. When
    /// enabled, both [`Deployer::deploy`] and
    /// [`Esp32Deployer::deploy_regions`] route through the in-process
    /// espflash `Flasher`, skipping the ~1.5 s Python/esptool startup
    /// per flash unless they need to fall back.
    ///
    /// Only present when the `espflash-native` cargo feature is enabled.
    #[cfg(feature = "espflash-native")]
    #[must_use]
    pub fn with_native_write(mut self, enabled: bool) -> Self {
        self.use_native_write = enabled && native_write_supported_for_chip(&self.chip);
        if enabled && !self.use_native_write {
            tracing::warn!(
                chip = self.chip.as_str(),
                "native write disabled for this chip; using esptool write-flash"
            );
        }
        self
    }

    /// Create an ESP32 deployer from board config with explicit flash offsets.
    pub fn from_board_config(
        board: &fbuild_config::BoardConfig,
        bootloader_offset: &str,
        partitions_offset: &str,
        firmware_offset: &str,
        esptool_params: &EsptoolParams,
        verbose: bool,
    ) -> Self {
        let baud = board
            .upload_speed
            .as_deref()
            .unwrap_or(&esptool_params.default_baud);
        // Board-level flash_mode overrides MCU default.
        let flash_mode = board
            .flash_mode
            .as_deref()
            .unwrap_or(&esptool_params.flash_mode);
        let params = EsptoolParams {
            flash_mode: flash_mode.to_string(),
            flash_freq: esptool_params.flash_freq.clone(),
            flash_size: bytes_to_flash_size(board.max_flash, &esptool_params.flash_size),
            default_baud: esptool_params.default_baud.clone(),
            before_reset: esptool_params.before_reset.clone(),
            after_reset: esptool_params.after_reset.clone(),
        };
        Self::new(
            &board.mcu,
            baud,
            bootloader_offset,
            partitions_offset,
            firmware_offset,
            &params,
            verbose,
        )
    }

    /// Override the baud rate (e.g. from a CLI `--baud` flag).
    pub fn with_baud_rate(mut self, baud: &str) -> Self {
        self.baud_rate = baud.to_string();
        self
    }

    /// Override the external `esptool write-flash` wall-clock budget.
    ///
    /// Production keeps `DEFAULT_FLASH_TIMEOUT`; the containment tests
    /// lower it so the timeout path is exercised in milliseconds
    /// (FastLED/fbuild#1329).
    #[must_use]
    pub fn with_flash_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.flash_timeout = timeout;
        self
    }

    /// Skip the declared-vs-detected flash-size preflight. Forwarded from the
    /// deploy request so the documented escape hatch works through a live
    /// daemon, whose environment is not the caller's (FastLED/fbuild#2279).
    #[must_use]
    pub fn with_skip_flash_size_preflight(mut self, skip: bool) -> Self {
        self.skip_flash_size_preflight = skip;
        self
    }

    /// Forward the requesting CLI's PATH so the bare-name `esptool` spawn
    /// resolves against the caller's environment instead of the daemon's
    /// boot-time PATH (FastLED/fbuild#1234).
    #[must_use]
    pub fn with_caller_path(mut self, caller_path: Option<String>) -> Self {
        self.caller_path = caller_path;
        self
    }

    /// Use the esptool the build resolved instead of a bare `esptool`
    /// PATH lookup (FastLED/fbuild#1616). `None` keeps the PATH lookup.
    #[must_use]
    pub fn with_esptool_path(mut self, esptool_path: Option<NormalizedPath>) -> Self {
        self.esptool_path = esptool_path;
        self
    }

    /// Resolve the port esptool should flash. An ESP32-S2/S3 running a
    /// TinyUSB CDC app (`ARDUINO_USB_MODE=0`) ignores esptool's DTR/RTS
    /// reset, so it is touched at 1200 bps and the ROM download-mode
    /// port it re-enumerates as is returned. Every other port is
    /// returned unchanged. Errors when the device does not reappear.
    pub async fn enter_download_mode(&self, port: &str) -> Result<String> {
        let chip = self.chip.clone();
        let port = port.to_string();
        tokio::task::spawn_blocking(move || {
            super::native_usb::enter_download_mode_blocking(&chip, &port)
        })
        .await
        .map_err(|e| {
            fbuild_core::FbuildError::DeployFailed(format!("download-mode entry task failed: {e}"))
        })?
    }

    /// The esptool program: the resolved path when one was supplied,
    /// otherwise the bare `esptool` command found on PATH.
    /// Refuse to write an image whose header declares more flash than the
    /// chip reports — that image panics at boot in `spi_flash`
    /// (FastLED/fbuild#1992). Best-effort probe: see
    /// [`super::flash_size::ensure_flash_size_fits`].
    pub(super) async fn ensure_flash_size_fits(
        &self,
        port: &str,
    ) -> Result<super::flash_size::ProbeHandover> {
        super::flash_size::ensure_flash_size_fits(super::flash_size::ProbeRequest {
            esptool: &self.find_esptool(),
            chip: &self.chip,
            port,
            baud: &self.baud_rate,
            flash_size_label: &self.flash_size,
            caller_path: self.caller_path.as_deref(),
            deploy_timeout: self.flash_timeout,
            skip: self.skip_flash_size_preflight,
        })
        .await
    }

    pub(super) fn find_esptool(&self) -> Vec<String> {
        match &self.esptool_path {
            Some(path) => vec![path.to_string_lossy().into_owned()],
            None => vec!["esptool".to_string()],
        }
    }

    /// Build the `esptool verify-flash` command line that this deployer
    /// would run to verify a candidate firmware image is already on the
    /// device. Pure (no I/O) so we can unit-test the argument layout
    /// without touching real hardware.
    ///
    /// `verify-flash` uses the device-side `FLASH_MD5SUM` command (issued
    /// by the stub flasher), so it does NOT read the entire flash region
    /// back over UART — verification of a 2.4 MB ESP32-S3 image takes
    /// ~6 seconds end-to-end vs ~25 seconds for a full re-flash.
    /// See ISSUES.md "Fast deploy via verify-then-skip".
    pub fn build_verify_flash_args(&self, firmware_path: &Path, port: &str) -> Vec<String> {
        let build_dir = firmware_path.parent().unwrap_or_else(|| Path::new("."));
        let bootloader_path = build_dir.join("bootloader.bin");
        let partitions_path = build_dir.join("partitions.bin");

        let mut args = self.find_esptool();
        args.extend([
            "--chip".to_string(),
            self.chip.clone(),
            "--port".to_string(),
            port.to_string(),
            "--baud".to_string(),
            self.baud_rate.clone(),
            "--before".to_string(),
            self.before_reset.clone(),
            "--after".to_string(),
            self.after_reset.clone(),
            "verify-flash".to_string(),
        ]);

        // Verify all three regions in a single esptool invocation so we
        // pay the stub-flasher upload cost (~3s) once, not three times.
        if bootloader_path.exists() {
            args.push(self.bootloader_offset.clone());
            args.push(bootloader_path.to_string_lossy().to_string());
        }
        if partitions_path.exists() {
            args.push(self.partitions_offset.clone());
            args.push(partitions_path.to_string_lossy().to_string());
        }
        if let Some((otadata_off, boot_app0_path)) =
            super::verify::resolve_boot_app0_region(build_dir)
        {
            args.push(format!("0x{otadata_off:x}"));
            args.push(boot_app0_path.as_path().to_string_lossy().to_string());
        }
        args.push(self.firmware_offset.clone());
        args.push(firmware_path.to_string_lossy().to_string());
        args
    }

    /// Run `esptool verify-flash` on bootloader + partitions + firmware
    /// against the live device. Returns `Ok(true)` when every region's
    /// FLASH_MD5SUM matches the local file (i.e. flashing would be a
    /// no-op), `Ok(false)` when at least one region differs, and `Err`
    /// only when esptool itself failed to run (port not found, stub
    /// upload failed, etc.).
    ///
    /// On success the chip is hard-reset by esptool's `--after hard-reset`,
    /// matching the post-flash behavior — so callers can treat a `true`
    /// return as "device is now running the requested firmware" without
    /// any extra reset.
    pub async fn try_verify_deployment(
        &self,
        firmware_path: &Path,
        port: &str,
    ) -> Result<VerifyOutcome> {
        #[cfg(feature = "espflash-native")]
        if self.use_native_verify {
            let native = self.try_verify_deployment_native(firmware_path, port).await;
            if let Some(outcome) = native_verify_or_fallback_outcome(port, native)? {
                return Ok(outcome);
            }
        }

        self.try_verify_deployment_esptool(firmware_path, port)
            .await
    }

    async fn try_verify_deployment_esptool(
        &self,
        firmware_path: &Path,
        port: &str,
    ) -> Result<VerifyOutcome> {
        let args = self.build_verify_flash_args(firmware_path, port);
        let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

        if self.verbose {
            tracing::info!("verify: {}", args.join(" "));
        }
        tracing::info!(
            "verifying {} on {} via esptool ({})",
            firmware_path.display(),
            port,
            self.chip
        );

        let env_overlay =
            fbuild_core::subprocess::bare_name_path_overlay(&args[0], self.caller_path.as_deref());
        let result = run_command(
            &args_ref,
            None,
            env_overlay.as_deref(),
            // Verify is bounded: the slowest case is ~10s for a maximum
            // image. 30s gives plenty of headroom for slow USB-CDC stacks
            // and stub flasher upload retries.
            Some(std::time::Duration::from_secs(30)),
        )
        .await?;

        if result.success() {
            Ok(VerifyOutcome::Match {
                stdout: result.stdout,
                stderr: result.stderr,
            })
        } else {
            // esptool exits non-zero on a digest mismatch *and* on real
            // failures (port unreachable, stub upload error). Distinguish
            // them by looking at stderr — a true digest mismatch always
            // contains the literal "Verification failed" string.
            let combined = format!("{}\n{}", result.stdout, result.stderr);
            if combined.contains("Verification failed") || combined.contains("digest mismatch") {
                let build_dir = firmware_path.parent().unwrap_or_else(|| Path::new("."));
                let otadata_off = resolve_boot_app0_region(build_dir).map(|(off, _)| off);
                let regions = parse_verify_regions_with_otadata(
                    &combined,
                    &self.bootloader_offset,
                    &self.partitions_offset,
                    &self.firmware_offset,
                    otadata_off,
                );
                Ok(VerifyOutcome::Mismatch {
                    stdout: result.stdout,
                    stderr: result.stderr,
                    regions,
                })
            } else {
                Err(fbuild_core::FbuildError::DeployFailed(format!(
                    "esptool verify-flash failed (exit {}): {}",
                    result.exit_code, result.stderr
                )))
            }
        }
    }

    /// Native `verify-flash` via the [`espflash`] crate (issue #66).
    ///
    /// Saves the Python interpreter startup (~1 s) and subprocess spawn
    /// (~0.5 s) that the esptool path pays per invocation. Same three
    /// regions (bootloader / partitions / firmware) and same
    /// [`VerifyOutcome`] semantics as the esptool path, so callers can
    /// swap between the two behind the `use_native_verify` flag without
    /// any result-handling changes.
    #[cfg(feature = "espflash-native")]
    async fn try_verify_deployment_native(
        &self,
        firmware_path: &Path,
        port: &str,
    ) -> Result<VerifyOutcome> {
        let baud: u32 = self.baud_rate.parse().map_err(|e| {
            fbuild_core::FbuildError::DeployFailed(format!(
                "native verify: invalid baud rate '{}': {}",
                self.baud_rate, e
            ))
        })?;
        let boot_off = parse_hex_offset_u32(&self.bootloader_offset)?;
        let parts_off = parse_hex_offset_u32(&self.partitions_offset)?;
        let fw_off = parse_hex_offset_u32(&self.firmware_offset)?;

        let regions = crate::esp32_native::collect_standard_regions(
            firmware_path,
            boot_off,
            parts_off,
            fw_off,
        );

        if self.verbose {
            tracing::info!(
                "native verify: chip={} port={} baud={} regions={}",
                self.chip,
                port,
                baud,
                regions.len()
            );
        }
        tracing::info!(
            "verifying {} on {} via espflash ({})",
            firmware_path.display(),
            port,
            self.chip
        );

        // espflash's Flasher / Connection types are blocking (sync
        // `serialport` under the hood). Offload to a blocking thread so
        // the daemon's tokio runtime keeps draining other I/O while the
        // ~6-10s verify happens.
        //
        // Wall-clock cap (FastLED/fbuild#804): the per-read serialport
        // timeout (3s) only bounds individual UART reads, not the total
        // espflash sequence (handshake + stub upload + baud renegotiate
        // + per-region MD5). On a wedged USB-CDC stack the call could
        // spin for minutes. A 30s outer cap matches the esptool
        // subprocess path's timeout and is the documented "fast skip"
        // budget. The blocking thread cannot be cancelled, so on timeout
        // `run_port_bound` waits for it to release the port before the
        // caller falls back to esptool (FastLED/fbuild#1614).
        let budget = std::time::Duration::from_secs(30);
        if crate::esp32_native::is_native_worker_enabled() {
            return crate::esp32_native::run_verify_in_worker(
                &self.chip,
                port,
                baud,
                &self.before_reset,
                &self.after_reset,
                &regions,
                boot_off,
                parts_off,
                fw_off,
                budget,
            )
            .await;
        }
        let chip = self.chip.clone();
        let port_str = port.to_string();
        let before_reset = self.before_reset.clone();
        let after_reset = self.after_reset.clone();
        crate::esp32_native::run_port_bound(
            "native verify",
            port,
            budget,
            crate::esp32_native::PORT_RELEASE_GRACE,
            move || {
                crate::esp32_native::try_verify_deployment_native(
                    &chip,
                    &port_str,
                    baud,
                    &before_reset,
                    &after_reset,
                    &regions,
                    boot_off,
                    parts_off,
                    fw_off,
                )
            },
        )
        .await
    }

    /// Native `write-flash` via the [`espflash`] crate (issue #66).
    ///
    /// Writes the full three-region set (bootloader + partitions +
    /// firmware where present). Saves the Python interpreter startup
    /// (~1 s) plus subprocess spawn (~0.5 s) vs the esptool path, and
    /// surfaces per-region progress via `tracing` (bridged into the
    /// daemon's existing log broadcaster). Same [`DeploymentResult`]
    /// shape as the esptool path so callers swap behind a single flag.
    #[cfg(feature = "espflash-native")]
    pub(super) async fn try_deploy_native(
        &self,
        firmware_path: &Path,
        port: &str,
    ) -> Result<DeploymentResult> {
        let baud = self.parse_native_baud()?;
        let (boot_off, parts_off, fw_off) = self.parse_native_offsets()?;

        let regions = crate::esp32_native::collect_standard_write_regions(
            firmware_path,
            boot_off,
            parts_off,
            fw_off,
        );

        if self.verbose {
            tracing::info!(
                "native write: chip={} port={} baud={} regions={}",
                self.chip,
                port,
                baud,
                regions.len()
            );
        }
        tracing::info!(
            "flashing {} to {} via espflash ({})",
            firmware_path.display(),
            port,
            self.chip
        );

        // espflash write is blocking (sync serialport + protocol);
        // offload to a blocking thread so the runtime keeps moving.
        //
        // Wall-clock cap (FastLED/fbuild#804): the per-read serialport
        // timeout (10s) only bounds individual UART reads — espflash
        // can retry blocks internally with no overall cap. On a wedged
        // stub flasher mid-write this hangs the daemon's `/api/deploy`
        // handler indefinitely. 180s comfortably covers a worst-case
        // full-image write (~2.4 MB at 460800 baud + erase) while
        // bounding the wedge surface; on timeout `run_port_bound` waits
        // for the uncancellable thread to release the port before we
        // surface the error (FastLED/fbuild#1614).
        let budget = std::time::Duration::from_secs(180);
        if crate::esp32_native::is_native_worker_enabled() {
            return crate::esp32_native::run_write_in_worker(
                "native write",
                &self.chip,
                port,
                baud,
                &self.before_reset,
                &self.after_reset,
                &regions,
                /* selective */ false,
                budget,
            )
            .await;
        }
        let chip = self.chip.clone();
        let port_str = port.to_string();
        let before_reset = self.before_reset.clone();
        let after_reset = self.after_reset.clone();
        crate::esp32_native::run_port_bound(
            "native write",
            port,
            budget,
            crate::esp32_native::PORT_RELEASE_GRACE,
            move || {
                crate::esp32_native::try_write_deployment_native(
                    &chip,
                    &port_str,
                    baud,
                    &before_reset,
                    &after_reset,
                    &regions,
                    /* selective */ false,
                )
            },
        )
        .await
    }

    /// Native `write-flash` for a caller-chosen subset of regions
    /// (issue #66). Used after a verify-mismatch to rewrite only the
    /// regions that actually differ — skipping the ~1s
    /// bootloader/partitions rewrite when only firmware changed.
    #[cfg(feature = "espflash-native")]
    pub(super) async fn try_deploy_regions_native(
        &self,
        firmware_path: &Path,
        port: &str,
        regions: &[FlashRegion],
    ) -> Result<DeploymentResult> {
        let baud = self.parse_native_baud()?;
        let (boot_off, parts_off, fw_off) = self.parse_native_offsets()?;

        let write_regions = crate::esp32_native::collect_selected_write_regions(
            firmware_path,
            boot_off,
            parts_off,
            fw_off,
            regions,
        )?;

        if self.verbose {
            tracing::info!(
                "native write (selective): chip={} port={} baud={} regions={:?}",
                self.chip,
                port,
                baud,
                regions
            );
        }
        tracing::info!(
            "flashing regions {:?} of {} to {} via espflash ({})",
            regions,
            firmware_path.display(),
            port,
            self.chip
        );

        // Same 180s wall-clock cap as the full-flash path
        // (FastLED/fbuild#804). Selective writes are typically faster
        // (firmware-only ≪ 2.4 MB), but the worst case is identical
        // bytes-wise, so reuse the same budget for predictability.
        let budget = std::time::Duration::from_secs(180);
        if crate::esp32_native::is_native_worker_enabled() {
            return crate::esp32_native::run_write_in_worker(
                "native write (selective)",
                &self.chip,
                port,
                baud,
                &self.before_reset,
                &self.after_reset,
                &write_regions,
                /* selective */ true,
                budget,
            )
            .await;
        }
        let chip = self.chip.clone();
        let port_str = port.to_string();
        let before_reset = self.before_reset.clone();
        let after_reset = self.after_reset.clone();
        crate::esp32_native::run_port_bound(
            "native write (selective)",
            port,
            budget,
            crate::esp32_native::PORT_RELEASE_GRACE,
            move || {
                crate::esp32_native::try_write_deployment_native(
                    &chip,
                    &port_str,
                    baud,
                    &before_reset,
                    &after_reset,
                    &write_regions,
                    /* selective */ true,
                )
            },
        )
        .await
    }

    #[cfg(feature = "espflash-native")]
    fn parse_native_baud(&self) -> Result<u32> {
        self.baud_rate.parse().map_err(|e| {
            fbuild_core::FbuildError::DeployFailed(format!(
                "native write: invalid baud rate '{}': {}",
                self.baud_rate, e
            ))
        })
    }

    #[cfg(feature = "espflash-native")]
    fn parse_native_offsets(&self) -> Result<(u32, u32, u32)> {
        let boot = parse_hex_offset_u32(&self.bootloader_offset)?;
        let parts = parse_hex_offset_u32(&self.partitions_offset)?;
        let fw = parse_hex_offset_u32(&self.firmware_offset)?;
        Ok((boot, parts, fw))
    }
}

impl Esp32Deployer {
    /// Build `esptool write-flash` argv for a caller-chosen subset of
    /// regions. Pass `None` for `regions` to flash all three (bootloader +
    /// partitions + firmware) when present on disk — the default deploy
    /// path. Pass `Some(&[...])` to restrict the write to specific regions
    /// (see `deploy_regions`).
    pub fn build_write_flash_args(
        &self,
        firmware_path: &Path,
        port: &str,
        regions: Option<&[FlashRegion]>,
    ) -> Vec<String> {
        self.build_write_flash_args_with_before(firmware_path, port, regions, &self.before_reset)
    }

    /// Same argv as [`Self::build_write_flash_args`] with an explicit
    /// `--before` reset mode, so a write that follows the flash-size
    /// probe can attach to the bootloader the probe left behind
    /// (FastLED/fbuild#2260).
    pub fn build_write_flash_args_with_before(
        &self,
        firmware_path: &Path,
        port: &str,
        regions: Option<&[FlashRegion]>,
        before_reset: &str,
    ) -> Vec<String> {
        let build_dir = firmware_path.parent().unwrap_or_else(|| Path::new("."));
        let bootloader_path = build_dir.join("bootloader.bin");
        let partitions_path = build_dir.join("partitions.bin");

        let mut args = self.find_esptool();
        args.extend([
            "--chip".to_string(),
            self.chip.clone(),
            "--port".to_string(),
            port.to_string(),
            "--baud".to_string(),
            self.baud_rate.clone(),
            "--before".to_string(),
            before_reset.to_string(),
            "--after".to_string(),
            self.after_reset.clone(),
            "write-flash".to_string(),
            "-z".to_string(),
            "--flash-mode".to_string(),
            self.flash_mode.clone(),
            "--flash-freq".to_string(),
            self.flash_freq.clone(),
            "--flash-size".to_string(),
            self.flash_size.clone(),
        ]);

        let include = |r: FlashRegion| regions.is_none_or(|rs| rs.contains(&r));

        if include(FlashRegion::Bootloader) && bootloader_path.exists() {
            args.push(self.bootloader_offset.clone());
            args.push(bootloader_path.to_string_lossy().to_string());
        }
        if include(FlashRegion::Partitions) && partitions_path.exists() {
            args.push(self.partitions_offset.clone());
            args.push(partitions_path.to_string_lossy().to_string());
        }
        if include(FlashRegion::Firmware) {
            if let Some((otadata_off, boot_app0_path)) =
                super::verify::resolve_boot_app0_region(build_dir)
            {
                args.push(format!("0x{otadata_off:x}"));
                args.push(boot_app0_path.as_path().to_string_lossy().to_string());
            }
            args.push(self.firmware_offset.clone());
            args.push(firmware_path.to_string_lossy().to_string());
        }
        args
    }

    /// Flash only the specified regions. Use after `try_verify_deployment`
    /// returns a `Mismatch` with `regions` populated — we skip the ~1s
    /// bootloader/partitions rewrite when only firmware differs (the
    /// overwhelmingly common case for iterative development).
    ///
    /// Returns an error when `regions` is empty; esptool rejects a
    /// write-flash call with no offset/file pair and the message would be
    /// opaque.
    pub async fn deploy_regions(
        &self,
        firmware_path: &Path,
        port: &str,
        regions: &[FlashRegion],
    ) -> Result<DeploymentResult> {
        if regions.is_empty() {
            return Err(fbuild_core::FbuildError::DeployFailed(
                "deploy_regions called with no regions; pass at least one".to_string(),
            ));
        }

        let mut board = BoardPort::identify(self.port_host.clone(), port).await?;
        let handover = self.ensure_flash_size_fits(board.port()).await?;

        // Fail loudly if the caller asked for a region whose file isn't
        // on disk. Without this check `build_write_flash_args` would
        // silently drop the request and esptool would complain with an
        // opaque usage error.
        let build_dir = firmware_path.parent().unwrap_or_else(|| Path::new("."));
        for region in regions {
            let (name, path) = match region {
                FlashRegion::Bootloader => ("bootloader.bin", build_dir.join("bootloader.bin")),
                FlashRegion::Partitions => ("partitions.bin", build_dir.join("partitions.bin")),
                FlashRegion::Firmware => continue,
            };
            if !path.exists() {
                return Err(fbuild_core::FbuildError::DeployFailed(format!(
                    "deploy_regions requested {:?} but {} is missing from {}",
                    region,
                    name,
                    build_dir.display()
                )));
            }
        }

        #[cfg(feature = "espflash-native")]
        if self.use_native_write {
            board.follow().await?;
            let port = board.port();
            let native = self
                .try_deploy_regions_native(firmware_path, port, regions)
                .await;
            if let Some(result) =
                native_write_or_fallback_outcome(port, "selective write-flash", native)?
            {
                return Ok(result);
            }
        }

        let result = self
            .run_write_flash(firmware_path, &mut board, Some(regions), handover)
            .await?;
        let port = board.port();

        if result.success() {
            Ok(DeploymentResult {
                success: true,
                message: format!(
                    "{} region(s) flashed to {} ({})",
                    regions.len(),
                    port,
                    self.chip
                ),
                port: Some(port.to_string()),
                stdout: result.stdout,
                stderr: result.stderr,
                outcome: DeployOutcome::SelectiveFlash {
                    regions: regions.to_vec(),
                },
            })
        } else {
            Ok(DeploymentResult {
                success: false,
                message: format!("esptool failed (exit code {})", result.exit_code),
                port: Some(port.to_string()),
                stdout: result.stdout,
                stderr: result.stderr,
                outcome: DeployOutcome::SelectiveFlash {
                    regions: regions.to_vec(),
                },
            })
        }
    }
}
#[async_trait::async_trait]
impl Deployer for Esp32Deployer {
    async fn deploy(
        &self,
        _project_dir: &Path,
        _env_name: &str,
        firmware_path: &Path,
        port: Option<&str>,
    ) -> Result<DeploymentResult> {
        let port = port.ok_or_else(|| {
            fbuild_core::FbuildError::DeployFailed(
                "serial port required for ESP32 deploy (use --port)".to_string(),
            )
        })?;

        let mut board = BoardPort::identify(self.port_host.clone(), port).await?;
        let handover = self.ensure_flash_size_fits(board.port()).await?;

        #[cfg(feature = "espflash-native")]
        if self.use_native_write {
            board.follow().await?;
            let port = board.port();
            let native = self.try_deploy_native(firmware_path, port).await;
            if let Some(result) = native_write_or_fallback_outcome(port, "write-flash", native)? {
                return Ok(result);
            }
        }

        let result = self
            .run_write_flash(firmware_path, &mut board, None, handover)
            .await?;
        let port = board.port();

        if result.success() {
            Ok(DeploymentResult {
                success: true,
                message: format!("firmware flashed to {} ({})", port, self.chip),
                port: Some(port.to_string()),
                stdout: result.stdout,
                stderr: result.stderr,
                outcome: DeployOutcome::FullFlash,
            })
        } else {
            Ok(DeploymentResult {
                success: false,
                message: format!("esptool failed (exit code {})", result.exit_code),
                port: Some(port.to_string()),
                stdout: result.stdout,
                stderr: result.stderr,
                outcome: DeployOutcome::FullFlash,
            })
        }
    }
}
