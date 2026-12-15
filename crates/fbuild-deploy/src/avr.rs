//! AVR deployer using avrdude.
//!
//! Flashes firmware.hex to Arduino boards via serial port.

use std::path::{Path, PathBuf};

use fbuild_core::Result;
use fbuild_core::subprocess::run_command;

use crate::{DeployOutcome, Deployer, DeploymentResult};

/// Serial-bootloader programmer names (`upload.protocol` in the board JSON).
///
/// avrdude's `-c arduino` is STK500v1 and `-c wiring` is STK500v2; both are
/// in-chip bootloaders that erase as they program, so the `-D` flag in
/// [`AvrDeployer::avrdude_args`] applies to exactly this set.
const SERIAL_BOOTLOADER_PROGRAMMERS: [&str; 4] = ["arduino", "wiring", "stk500v1", "stk500v2"];

fn is_serial_bootloader(programmer: &str) -> bool {
    let programmer = programmer.trim().to_ascii_lowercase();
    SERIAL_BOOTLOADER_PROGRAMMERS.contains(&programmer.as_str())
}

/// Avrdude deploy parameters sourced from MCU config JSON.
pub struct AvrdudeParams {
    pub default_programmer: String,
    pub default_baud: String,
    pub timeout_secs: u64,
}

/// AVR deployer using avrdude.
pub struct AvrDeployer {
    /// Path to avrdude binary (if not in PATH).
    avrdude_path: PathBuf,
    /// MCU type for avrdude (-p flag), e.g. "atmega328p".
    mcu: String,
    /// Programmer type (-c flag), e.g. "arduino".
    programmer: String,
    /// Baud rate (-b flag), e.g. "115200".
    baud_rate: String,
    /// Deploy timeout in seconds.
    timeout_secs: u64,
    verbose: bool,
    /// The requesting CLI's PATH. `avrdude_path` falls back to the bare
    /// name `avrdude`, which would otherwise resolve against the
    /// long-lived daemon's boot-time PATH (FastLED/fbuild#1234). `None`
    /// keeps legacy daemon-env behavior.
    caller_path: Option<String>,
    /// Extra `avrdude` flags from the project's `upload_flags` (or the
    /// forwarded `PLATFORMIO_UPLOAD_FLAGS`), appended to the generated
    /// command verbatim (FastLED/fbuild#2335).
    upload_flags: Vec<String>,
}

impl AvrDeployer {
    pub fn new(
        mcu: &str,
        programmer: &str,
        baud_rate: &str,
        timeout_secs: u64,
        avrdude_path: Option<PathBuf>,
        verbose: bool,
    ) -> Self {
        Self {
            avrdude_path: avrdude_path.unwrap_or_else(|| PathBuf::from("avrdude")),
            mcu: mcu.to_string(),
            programmer: programmer.to_string(),
            baud_rate: baud_rate.to_string(),
            timeout_secs,
            verbose,
            caller_path: None,
            upload_flags: Vec::new(),
        }
    }

    /// Create an AVR deployer from board config with avrdude params.
    pub fn from_board_config(
        board: &fbuild_config::BoardConfig,
        avrdude_params: &AvrdudeParams,
        verbose: bool,
    ) -> Self {
        Self::new(
            &board.mcu,
            board
                .upload_protocol
                .as_deref()
                .unwrap_or(&avrdude_params.default_programmer),
            board
                .upload_speed
                .as_deref()
                .unwrap_or(&avrdude_params.default_baud),
            avrdude_params.timeout_secs,
            None,
            verbose,
        )
    }

    /// Override the baud rate (e.g. from a CLI `--baud` flag). Mirrors
    /// `Esp32Deployer::with_baud_rate` so the daemon can apply the user's
    /// CLI override on either platform without branching. See ISSUES.md
    /// "Issue I".
    pub fn with_baud_rate(mut self, baud: &str) -> Self {
        self.baud_rate = baud.to_string();
        self
    }

    /// Append extra `avrdude` flags (the project's `upload_flags` key, or the
    /// forwarded `PLATFORMIO_UPLOAD_FLAGS`) to the generated command.
    /// Additive: no flags keeps the exact argv from FastLED/fbuild#2335.
    pub fn with_upload_flags(mut self, flags: Vec<String>) -> Self {
        self.upload_flags = flags;
        self
    }

    /// The complete `avrdude` argument vector for one flash write.
    ///
    /// Extracted from [`Deployer::deploy`] so the generated command can be
    /// asserted in a test: the `-D` placement below is the whole point of
    /// FastLED/fbuild#2335 and it is invisible to every compile-only gate.
    pub(crate) fn avrdude_args(&self, port: &str, firmware_path: &Path) -> Vec<String> {
        let flash_arg = format!("flash:w:{}:i", firmware_path.display());
        let mut args = vec![
            self.avrdude_path.to_string_lossy().to_string(),
            "-v".to_string(),
            format!("-p{}", self.mcu),
            format!("-c{}", self.programmer),
            format!("-P{}", port),
            format!("-b{}", self.baud_rate),
        ];
        // A serial bootloader erases the pages it programs itself, and answers
        // avrdude's automatic chip erase with "specify the -D option to disable
        // this feature" then "chip erase failed" before any byte is written
        // (FastLED/fbuild#2335, `-c wiring` on a Mega 2560). Arduino IDE and
        // PlatformIO both pass `-D` for these protocols. ISP programmers keep
        // their erase: they have no bootloader to hand the job to.
        if is_serial_bootloader(&self.programmer) {
            args.push("-D".to_string());
        }
        args.extend(self.upload_flags.iter().cloned());
        args.push(format!("-U{}", flash_arg));
        args
    }

    /// Forward the requesting CLI's PATH so a bare-name `avrdude` spawn
    /// resolves against the caller's environment instead of the daemon's
    /// boot-time PATH (FastLED/fbuild#1234). No-op when `avrdude_path`
    /// was resolved to a real path.
    #[must_use]
    pub fn with_caller_path(mut self, caller_path: Option<String>) -> Self {
        self.caller_path = caller_path;
        self
    }
}

#[async_trait::async_trait]
impl Deployer for AvrDeployer {
    async fn deploy(
        &self,
        _project_dir: &Path,
        _env_name: &str,
        firmware_path: &Path,
        port: Option<&str>,
    ) -> Result<DeploymentResult> {
        let port = port.ok_or_else(|| {
            fbuild_core::FbuildError::DeployFailed(
                "serial port required for AVR deploy (use --port)".to_string(),
            )
        })?;

        let args = self.avrdude_args(port, firmware_path);
        let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

        if self.verbose {
            tracing::info!("deploy: {}", args.join(" "));
        }

        tracing::info!(
            "flashing {} to {} via avrdude",
            firmware_path.display(),
            port
        );

        let env_overlay =
            fbuild_core::subprocess::bare_name_path_overlay(&args[0], self.caller_path.as_deref());
        let result = run_command(
            &args_ref,
            None,
            env_overlay.as_deref(),
            Some(std::time::Duration::from_secs(self.timeout_secs)),
        )
        .await?;

        if result.success() {
            Ok(DeploymentResult {
                success: true,
                message: format!("firmware flashed to {}", port),
                port: Some(port.to_string()),
                stdout: result.stdout,
                stderr: result.stderr,
                outcome: DeployOutcome::FullFlash,
            })
        } else {
            // Return a non-success DeploymentResult instead of Err so the
            // daemon handler can forward avrdude's stdout/stderr to the client.
            Ok(DeploymentResult {
                success: false,
                message: format!("avrdude failed (exit code {})", result.exit_code),
                port: Some(port.to_string()),
                stdout: result.stdout,
                stderr: result.stderr,
                outcome: DeployOutcome::FullFlash,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_avr_deployer_creation() {
        let deployer = AvrDeployer::new("atmega328p", "arduino", "115200", 60, None, false);
        assert_eq!(deployer.mcu, "atmega328p");
        assert_eq!(deployer.programmer, "arduino");
        assert_eq!(deployer.baud_rate, "115200");
        assert_eq!(deployer.timeout_secs, 60);
    }

    #[test]
    fn test_avr_deployer_from_board_config() {
        let board = fbuild_test_support::board_for_test("uno");
        let params = AvrdudeParams {
            default_programmer: "arduino".to_string(),
            default_baud: "115200".to_string(),
            timeout_secs: 60,
        };
        let deployer = AvrDeployer::from_board_config(&board, &params, false);
        assert_eq!(deployer.mcu, "atmega328p");
        assert_eq!(deployer.programmer, "arduino");
        assert_eq!(deployer.baud_rate, "115200");
    }

    /// FastLED/fbuild#1234: the caller PATH threaded from the deploy
    /// request must be stored on the deployer; the default `None` keeps
    /// legacy daemon-env behavior for the bare `avrdude` fallback.
    #[test]
    fn with_caller_path_stores_the_requesting_cli_path() {
        let deployer = AvrDeployer::new("atmega328p", "arduino", "115200", 60, None, false);
        assert_eq!(deployer.caller_path, None);
        let deployer = deployer.with_caller_path(Some("/opt/tools/bin".to_string()));
        assert_eq!(deployer.caller_path.as_deref(), Some("/opt/tools/bin"));
    }

    #[test]
    fn with_baud_rate_overrides_board_default() {
        // TDD red→green for ISSUES.md "Issue I": the deploy CLI's `--baud`
        // flag must reach the deployer and override `board.upload_speed`,
        // not just be silently dropped.
        let deployer = AvrDeployer::new("atmega328p", "arduino", "115200", 60, None, false)
            .with_baud_rate("57600");
        assert_eq!(deployer.baud_rate, "57600");
    }

    /// FastLED/fbuild#2335: a Mega 2560 upload through the Wiring (STK500v2)
    /// bootloader must disable avrdude's automatic chip erase. avrdude answers
    /// it with "specify the -D option to disable this feature" and then
    /// "chip erase failed", before a single byte is written. This is the
    /// generated command from the issue report, with `-D` added.
    #[test]
    fn generated_command_disables_chip_erase_for_a_wiring_bootloader() {
        let deployer = AvrDeployer::new("atmega2560", "wiring", "115200", 60, None, false);
        let args = deployer.avrdude_args("COM10", Path::new("firmware.hex"));
        assert_eq!(
            args,
            vec![
                "avrdude",
                "-v",
                "-patmega2560",
                "-cwiring",
                "-PCOM10",
                "-b115200",
                "-D",
                "-Uflash:w:firmware.hex:i",
            ]
        );
    }

    /// FastLED/fbuild#2335 (second half): project `upload_flags` reach the
    /// generated command verbatim, before `-U`, with no other argument
    /// reordered.
    #[test]
    fn generated_command_appends_upload_flags_before_the_write() {
        let deployer = AvrDeployer::new("atmega2560", "wiring", "115200", 60, None, false)
            .with_upload_flags(vec!["-e".to_string(), "-V".to_string()]);
        let args = deployer.avrdude_args("COM10", Path::new("firmware.hex"));
        assert_eq!(
            args,
            vec![
                "avrdude",
                "-v",
                "-patmega2560",
                "-cwiring",
                "-PCOM10",
                "-b115200",
                "-D",
                "-e",
                "-V",
                "-Uflash:w:firmware.hex:i",
            ]
        );
    }

    /// `-c arduino` is STK500v1 — the same in-chip bootloader, same rule.
    #[test]
    fn generated_command_disables_chip_erase_for_the_arduino_bootloader() {
        let deployer = AvrDeployer::new("atmega328p", "arduino", "115200", 60, None, false);
        let args = deployer.avrdude_args("/dev/ttyUSB0", Path::new("f.hex"));
        assert!(
            args.iter().any(|a| a == "-D"),
            "the arduino bootloader needs -D: {args:?}"
        );
    }

    /// An ISP programmer has no bootloader to hand the erase to, so the
    /// automatic chip erase stays: the fix must not change that path.
    #[test]
    fn generated_command_keeps_chip_erase_for_an_isp_programmer() {
        let deployer = AvrDeployer::new("atmega328p", "usbasp", "115200", 60, None, false);
        let args = deployer.avrdude_args("/dev/ttyUSB0", Path::new("f.hex"));
        assert!(
            !args.iter().any(|a| a == "-D"),
            "usbasp keeps the automatic chip erase: {args:?}"
        );
    }

    /// The board JSON spells the protocol in lower case, but a project or a
    /// `--programmer` override can arrive in any case.
    #[test]
    fn bootloader_detection_is_case_insensitive() {
        let deployer = AvrDeployer::new("atmega2560", "Wiring", "115200", 60, None, false);
        let args = deployer.avrdude_args("COM10", Path::new("f.hex"));
        assert!(args.iter().any(|a| a == "-D"), "{args:?}");
        assert!(is_serial_bootloader(" stk500v2 "));
        assert!(is_serial_bootloader("STK500V1"));
        assert!(!is_serial_bootloader("atmelice_isp"));
        assert!(!is_serial_bootloader(""));
    }

    #[tokio::test]
    async fn test_deploy_requires_port() {
        let deployer = AvrDeployer::new("atmega328p", "arduino", "115200", 60, None, false);
        let tmp = tempfile::TempDir::new().unwrap();
        let result = deployer
            .deploy(tmp.path(), "uno", Path::new("firmware.hex"), None)
            .await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("serial port required")
        );
    }
}
