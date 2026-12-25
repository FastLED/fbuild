//! Device reset via serial port DTR/RTS toggling.
//!
//! Platform-specific reset sequences:
//! - Teensy: Open at 134 baud (magic reboot trigger)
//! - ESP32: DTR/RTS sequence (same as esptool)
//! - AVR/Generic: DTR toggle

use fbuild_core::Result;
use fbuild_serial::esp_reset::DtrRtsControl;
use std::time::Duration;

/// Reset a device on the given serial port using a platform-appropriate sequence.
///
/// `platform` should be one of: "teensy", "esp32", "avr", "generic".
#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
pub fn reset_device(platform: &str, port: &str, verbose: bool) -> Result<bool> {
    if verbose {
        tracing::info!("resetting {} device on {}", platform, port);
    }

    let result = match platform {
        "teensy" => reset_teensy(port, verbose),
        "esp32" => reset_esp32(port, verbose),
        "avr" => reset_avr(port, verbose),
        _ => reset_generic(port, verbose),
    };

    match &result {
        Ok(true) => {
            if verbose {
                tracing::info!("device reset successful");
            }
        }
        Ok(false) => tracing::warn!("device reset reported failure"),
        Err(e) => tracing::error!("device reset error: {}", e),
    }

    result
}

/// Detect platform string from a board identifier (from platformio.ini).
pub fn detect_platform_for_reset(board: &str) -> &'static str {
    let board_lower = board.to_lowercase();
    if board_lower.starts_with("teensy") {
        "teensy"
    } else if board_lower.starts_with("esp32") {
        "esp32"
    } else if board_lower == "uno"
        || board_lower == "nano"
        || board_lower == "mega"
        || board_lower.starts_with("atmega")
        || board_lower.starts_with("arduino")
    {
        "avr"
    } else {
        "generic"
    }
}

/// Teensy reset: open serial at 134 baud (magic reboot baud rate).
fn reset_teensy(port: &str, verbose: bool) -> Result<bool> {
    if verbose {
        tracing::info!("teensy reset: opening {} at 134 baud", port);
    }

    let _serial = serialport::new(port, 134)
        .timeout(Duration::from_secs(2))
        .open()
        .map_err(|e| {
            fbuild_core::FbuildError::SerialError(format!("failed to open {}: {}", port, e))
        })?;

    // Hold open briefly — the Teensy bootloader triggers reboot on 134 baud connection
    fbuild_core::time::sleep_blocking(Duration::from_millis(100));
    // Port drops here, closing the connection

    Ok(true)
}

/// ESP32 reset: canonical hard-reset DTR/RTS sequence (boot from flash).
fn reset_esp32(port: &str, verbose: bool) -> Result<bool> {
    if verbose {
        tracing::info!("esp32 reset: DTR/RTS sequence on {}", port);
    }

    let mut serial = serialport::new(port, 115_200)
        .timeout(Duration::from_secs(2))
        .open()
        .map_err(|e| {
            fbuild_core::FbuildError::SerialError(format!("failed to open {}: {}", port, e))
        })?;

    reset_esp32_lines(&mut *serial)?;

    Ok(true)
}

/// Drive the canonical ESP32 hard-reset sequence on an already-open serial port.
///
/// Delegates to [`fbuild_serial::esp_reset::esp_hard_reset_blocking`], which
/// holds `DTR=false` (`BOOT=high`) across the `RTS=true -> RTS=false` pulse so
/// the chip boots user firmware from flash instead of entering ROM download mode.
fn reset_esp32_lines<P: DtrRtsControl + ?Sized>(serial: &mut P) -> Result<()> {
    fbuild_serial::esp_reset::esp_hard_reset_blocking(serial).map_err(map_serial)
}

/// AVR reset: DTR toggle at 115200 baud.
fn reset_avr(port: &str, verbose: bool) -> Result<bool> {
    if verbose {
        tracing::info!("avr reset: DTR toggle on {}", port);
    }

    let mut serial = serialport::new(port, 115_200)
        .timeout(Duration::from_secs(2))
        .open()
        .map_err(|e| {
            fbuild_core::FbuildError::SerialError(format!("failed to open {}: {}", port, e))
        })?;

    serial
        .write_data_terminal_ready(false)
        .map_err(map_serial)?;
    fbuild_core::time::sleep_blocking(Duration::from_millis(100));
    serial.write_data_terminal_ready(true).map_err(map_serial)?;
    fbuild_core::time::sleep_blocking(Duration::from_millis(100));

    Ok(true)
}

/// Generic reset: same as AVR (DTR toggle).
fn reset_generic(port: &str, verbose: bool) -> Result<bool> {
    if verbose {
        tracing::info!("generic reset: DTR toggle on {}", port);
    }
    reset_avr(port, verbose)
}

fn map_serial(e: serialport::Error) -> fbuild_core::FbuildError {
    fbuild_core::FbuildError::SerialError(format!("serial control error: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct RecordingPort {
        dtr: bool,
        rts: bool,
        events: Vec<(&'static str, bool)>,
        states: Vec<(bool, bool)>,
        fail_on: Option<&'static str>,
    }

    impl RecordingPort {
        fn new_os_open_default() -> Self {
            // OS drivers assert DTR=true, RTS=true when opening a port.
            Self {
                dtr: true,
                rts: true,
                events: Vec::new(),
                states: Vec::new(),
                fail_on: None,
            }
        }
    }

    impl DtrRtsControl for RecordingPort {
        fn write_data_terminal_ready(&mut self, level: bool) -> serialport::Result<()> {
            if self.fail_on == Some("dtr") {
                return Err(serialport::Error::new(
                    serialport::ErrorKind::Io(std::io::ErrorKind::Other),
                    "injected DTR failure",
                ));
            }
            self.dtr = level;
            self.events.push(("DTR", level));
            self.states.push((self.dtr, self.rts));
            Ok(())
        }

        fn write_request_to_send(&mut self, level: bool) -> serialport::Result<()> {
            if self.fail_on == Some("rts") {
                return Err(serialport::Error::new(
                    serialport::ErrorKind::Io(std::io::ErrorKind::Other),
                    "injected RTS failure",
                ));
            }
            self.rts = level;
            self.events.push(("RTS", level));
            self.states.push((self.dtr, self.rts));
            Ok(())
        }
    }

    #[test]
    fn test_detect_platform_for_reset() {
        assert_eq!(detect_platform_for_reset("teensy40"), "teensy");
        assert_eq!(detect_platform_for_reset("teensy41"), "teensy");
        assert_eq!(detect_platform_for_reset("esp32dev"), "esp32");
        assert_eq!(detect_platform_for_reset("esp32-c3"), "esp32");
        assert_eq!(detect_platform_for_reset("uno"), "avr");
        assert_eq!(detect_platform_for_reset("nano"), "avr");
        assert_eq!(detect_platform_for_reset("mega"), "avr");
        assert_eq!(detect_platform_for_reset("atmega328p"), "avr");
        assert_eq!(detect_platform_for_reset("unknown_board"), "generic");
    }

    /// How the USB-Serial/JTAG block boots after `states`, starting from a port
    /// the OS just opened: `(DTR, RTS) = (1, 0)` latches the download strap,
    /// `(0, 0)` clears it, `(0, 1)` resets the chip and samples it. Matches the
    /// ROM boot line an ESP32-C6 prints (FastLED/fbuild#2628).
    fn boots_into_flash(mut strap: bool, states: &[(bool, bool)]) -> Option<bool> {
        let mut boot = None;
        let mut last = (true, true);
        for &state in states {
            match state {
                (true, false) => strap = true,
                (false, false) => strap = false,
                (false, true) if last != state => boot = Some(!strap),
                _ => {}
            }
            last = state;
        }
        boot
    }

    /// esptool's final reset after a `--before no-reset` write leaves the
    /// strap latched, and it survives into the next open when the port does
    /// not drop its lines on close. The reset has to boot flash regardless.
    #[test]
    fn reset_esp32_lines_boots_flash_even_with_the_download_strap_latched() {
        for strap in [false, true] {
            let mut port = RecordingPort::new_os_open_default();
            reset_esp32_lines(&mut port).expect("reset_esp32_lines should succeed");
            assert_eq!(
                boots_into_flash(strap, &port.states),
                Some(true),
                "strap latched before the reset: {strap}; states: {:?}",
                port.states
            );
            assert_eq!(
                (port.dtr, port.rts),
                (false, false),
                "ESP32 reset must finish in the flash-boot idle state"
            );
        }
    }

    #[test]
    fn reset_esp32_lines_propagates_serial_control_errors() {
        let mut dtr_fail_port = RecordingPort {
            fail_on: Some("dtr"),
            ..RecordingPort::new_os_open_default()
        };
        let err = reset_esp32_lines(&mut dtr_fail_port).expect_err("DTR failure must error");
        assert!(
            matches!(err, fbuild_core::FbuildError::SerialError(_)),
            "expected SerialError, got {err:?}"
        );
        assert!(
            !dtr_fail_port.events.contains(&("RTS", true)),
            "DTR failure must short-circuit before pulsing RTS"
        );

        let mut rts_fail_port = RecordingPort {
            fail_on: Some("rts"),
            ..RecordingPort::new_os_open_default()
        };
        let err = reset_esp32_lines(&mut rts_fail_port).expect_err("RTS failure must error");
        assert!(
            matches!(err, fbuild_core::FbuildError::SerialError(_)),
            "expected SerialError, got {err:?}"
        );
    }
}
