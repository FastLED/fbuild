//! ESP32 hard-reset DTR/RTS sequence + companion CDC-ACM bridge safety
//! primitive.
//!
//! Most ESP DevKit boards (and the ESP32-S3 USB serial/JTAG bridge) wire DTR
//! and RTS to BOOT (IO0) and EN/RESET via a transistor inverter pair, so the
//! host-side serial line-control bits determine what mode the chip boots
//! into. Without an explicit, well-timed sequence, fbuild can leave the
//! lines asserted in a configuration that puts the chip into ROM download
//! mode — the failure described in FastLED/fbuild#532.
//!
//! Detection of a stuck-in-ROM board already lives in
//! [`crate::boot_mode::detect_download_mode`]. This module supplies the
//! matching *recovery* primitive: a single function that pulses the lines
//! through the canonical hard-reset sequence and brings the chip back to
//! normal firmware boot.
//!
//! Wiring assumed (matches every Espressif DevKit + USB-CDC variant):
//!
//! | DTR | RTS | Effect                            |
//! |-----|-----|-----------------------------------|
//! | low | low | boot from flash (run firmware)    |
//! | low | high| EN low → reset hold               |
//! | high| low | BOOT low → enter ROM bootloader   |
//!
//! Sequence implemented here keeps DTR=low (so BOOT stays high → boot from
//! flash) and pulses RTS to toggle EN, matching `esptool`'s
//! `hard_reset` for classic-hardware UART and USB-CDC bridges.
//!
//! # ⚠️ Do NOT call [`esp_hard_reset_blocking`] for CDC-ACM bridge boards
//!
//! The post-reset idle state this function leaves (DTR=low, RTS=low) is
//! "host not ready" for boards that talk through a USB-VCOM bridge chip —
//! LPC11U35 on LPC845-BRK / LPCXpresso845-MAX / LPC804, FTDI FT232 in CDC
//! mode, some CH340 firmware revisions. The bridge silently drops every
//! byte the target MCU transmits and the device looks dead. FastLED's
//! Python side cost two debugging sessions to this exact failure on the
//! LPC845-BRK; see FastLED/FastLED#3300 and FastLED/FastLED#3339 for the
//! root cause, and FastLED/fbuild#684 for the audit that brought the
//! lesson here.
//!
//! **For the full per-chip DTR/RTS semantics matrix, see
//! `docs/usb-cdc-control-line-matrix.md`** (FastLED/fbuild#689) — it
//! pins down `(BoardFamily, DTR-state, RTS-state) → effect` for every
//! USB CDC chip we ship support for, with datasheet citations.
//!
//! For CDC-ACM bridge boards:
//!
//! - Reset via SWD/CMSIS-DAP (e.g. pyOCD for LPC8xx), not DTR/RTS.
//! - If you must re-use [`esp_hard_reset_blocking`] on a CDC board for
//!   some reason, call [`cdc_vcom_safe_assert`] immediately after to
//!   restore the host-ready idle state.
//! - On a fresh port open for a CDC board, call [`cdc_vcom_safe_assert`]
//!   once after the [`serialport::SerialPort`] is constructed so the
//!   bridge sees DTR=true (host ready) before the target MCU starts
//!   emitting. `manager::open_port` already does this unconditionally
//!   per FastLED/fbuild#532 — safe for ESP (the lines are pulsed below
//!   in [`esp_hard_reset_blocking`] anyway) and required for CDC bridges.

use std::time::Duration;

/// DTR/RTS control surface — exactly what [`esp_hard_reset_blocking`]
/// needs from a serial port. A blanket impl makes every type that
/// implements [`serialport::SerialPort`] usable, and a tiny mock impl
/// makes the sequence unit-testable without real hardware.
pub trait DtrRtsControl {
    fn write_data_terminal_ready(&mut self, level: bool) -> serialport::Result<()>;
    fn write_request_to_send(&mut self, level: bool) -> serialport::Result<()>;
}

impl<T: serialport::SerialPort + ?Sized> DtrRtsControl for T {
    fn write_data_terminal_ready(&mut self, level: bool) -> serialport::Result<()> {
        serialport::SerialPort::write_data_terminal_ready(self, level)
    }
    fn write_request_to_send(&mut self, level: bool) -> serialport::Result<()> {
        serialport::SerialPort::write_request_to_send(self, level)
    }
}

/// Drive a freshly opened port to its idle `(dtr, rts)` state.
///
/// The OS asserts DTR=1, RTS=1 on open. RTS is written first: clearing
/// DTR first would pass through `(DTR=0, RTS=1)`, which the ESP
/// USB-Serial-JTAG reads as "hold the chip in reset" and releases into a
/// reboot (on the ESP32-P4 a full USB re-enumeration). Going via
/// `(DTR=1, RTS=0)` only sets the boot strap (FastLED/fbuild#1617).
/// Failures are logged and ignored — some adapters reject control-line
/// writes but the port is still usable.
pub fn apply_idle_control_lines<P: DtrRtsControl + ?Sized>(port: &mut P, dtr: bool, rts: bool) {
    if let Err(e) = port.write_request_to_send(rts) {
        tracing::warn!("failed to set RTS={rts}: {e}");
    }
    if let Err(e) = port.write_data_terminal_ready(dtr) {
        tracing::warn!("failed to set DTR={dtr}: {e}");
    }
    tracing::debug!("open-time idle lines applied: RTS={rts} then DTR={dtr}");
}

/// Hold time for the RTS=high (EN=low) pulse, in milliseconds.
///
/// Matches `esptool`'s classic-hardware `hard_reset` timing: long enough to
/// let the EN debounce capacitor on a DevKit settle across the chips we've
/// observed, short enough that recovery feels instant to a host caller.
pub const HARD_RESET_PULSE_MS: u64 = 100;

/// Drive the DTR/RTS sequence that takes an ESP out of ROM download mode
/// and into normal firmware boot.
///
/// **For ESP boards only.** See the module-level warning — calling this on
/// a CDC-ACM bridge board (LPC11U35, FTDI CDC, etc.) leaves DTR=low and
/// the bridge silently drops every byte the target transmits.
///
/// Blocking — intended to run inside `tokio::task::spawn_blocking`, matching
/// the rest of `fbuild-serial`'s pattern (see
/// [`crate::manager`] for the precedent: every `serialport` mutation
/// is treated as a synchronous Win32/POSIX call and shipped to the blocking
/// pool to keep the tokio reactor free).
///
/// Sequence (each step is logged at `tracing::debug!`; the completion is
/// logged at `tracing::info!` so a routine log scan can see the recovery
/// happened):
///
/// 1. `RTS = low`, then `DTR = low` — both lines idle, BOOT pin high. The
///    USB-Serial/JTAG block latches "boot into download mode" at
///    `(DTR=1, RTS=0)` and only forgets it at `(0, 0)`. An earlier program can
///    leave it latched (esptool's `--after hard-reset` does when it attached
///    with `--before no-reset`), and going straight from the opened port's
///    `(1, 1)` to the reset then boots ROM download mode instead of flash
///    (FastLED/fbuild#2628). RTS goes first so this step cannot reset the chip.
/// 2. Sleep [`HARD_RESET_PULSE_MS`] ms, the idle time esptool uses.
/// 3. `RTS = high` — EN pin low → reset hold.
/// 4. Sleep [`HARD_RESET_PULSE_MS`] ms.
/// 5. `RTS = low` — EN pin high → release reset → chip boots from flash.
///
/// Errors from the underlying DTR/RTS writes propagate; the most common
/// cause is the port being closed mid-call. A `serialport::Error` from
/// step 1 short-circuits before the reset is asserted.
///
/// # Naming
///
/// Renamed from `hard_reset_blocking` (FastLED/fbuild#684) — the previous
/// name implied generality but the function is specifically the ESP
/// classic-reset sequence. The `esp_` prefix makes the family-scope
/// explicit so a future contributor adding an LPC- or FTDI-CDC-board
/// flow does not accidentally call it.
#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
pub fn esp_hard_reset_blocking<P: DtrRtsControl + ?Sized>(port: &mut P) -> serialport::Result<()> {
    tracing::debug!("esp_reset: RTS=low, DTR=low (idle, BOOT high → boot from flash)");
    port.write_request_to_send(false)?;
    port.write_data_terminal_ready(false)?;
    fbuild_core::time::sleep_blocking(Duration::from_millis(HARD_RESET_PULSE_MS));
    tracing::debug!("esp_reset: RTS=high (EN low → reset hold)");
    port.write_request_to_send(true)?;
    fbuild_core::time::sleep_blocking(Duration::from_millis(HARD_RESET_PULSE_MS));
    tracing::debug!("esp_reset: RTS=low (EN high → release reset)");
    port.write_request_to_send(false)?;
    tracing::info!(
        "esp_reset: ESP hard-reset complete (DTR=low, RTS pulsed {}ms)",
        HARD_RESET_PULSE_MS
    );
    Ok(())
}

/// Assert the universal "host attached, please forward bytes" idle state
/// on a CDC-ACM USB-VCOM bridge — DTR=true, RTS=true.
///
/// Required for: LPC11U35 VCOM bridge on LPC845-BRK / LPCXpresso845-MAX /
/// LPC804, FTDI FT232 in CDC mode, some CH340 firmware revisions, and any
/// board whose USB endpoint is a bridge chip that treats DTR as a host-
/// ready signal. Without this assert, the bridge silently drops every byte
/// the target MCU transmits and the device looks dead.
///
/// Safe to call on ESP boards too — DTR=true / RTS=true is not a reset
/// trigger (the reset sequence is the *pulse* on RTS implemented in
/// [`esp_hard_reset_blocking`]). It does, however, set BOOT=low (DTR=true
/// → BOOT pin low via the inverter pair), which is the "enter ROM
/// bootloader" state on an ESP if the chip is then reset externally. So
/// don't call this on an ESP path that hasn't already completed boot
/// from flash. The actual production caller — `manager::open_port` —
/// asserts these lines unconditionally on every port open per
/// FastLED/fbuild#532; the chip is already running firmware by then.
///
/// Blocking — same calling convention as [`esp_hard_reset_blocking`].
///
/// # References
///
/// - FastLED/FastLED#3300 — root: LPC845-BRK "silence" that turned out
///   to be host-side DTR misconfig.
/// - FastLED/FastLED#3339 — the Python-side fix this primitive mirrors.
/// - FastLED/fbuild#684 — the audit that brought the lesson here.
pub fn cdc_vcom_safe_assert<P: DtrRtsControl + ?Sized>(port: &mut P) -> serialport::Result<()> {
    tracing::debug!("cdc_vcom_safe_assert: DTR=true (host ready for bridge)");
    port.write_data_terminal_ready(true)?;
    tracing::debug!("cdc_vcom_safe_assert: RTS=true (host ready for bridge)");
    port.write_request_to_send(true)?;
    Ok(())
}

/// Outcome of a polymorphic reset attempt.
///
/// FastLED/fbuild#687. `dispatch_reset` returns either `Done` (the
/// reset completed in `fbuild-serial`) or `DelegateToCaller(method)`
/// (the caller has to drive the reset somewhere else — e.g.
/// pyOCD/`probe-rs` for SWD, `serialport::new(...).baud_rate(1200).open()`
/// then close for 1200-bps touch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetDispatchOutcome {
    /// Reset completed by this crate. No further action required.
    Done,
    /// `fbuild-serial` does not own this reset path; the caller must
    /// dispatch the named primitive elsewhere.
    DelegateToCaller(crate::boards::ResetMethod),
}

/// Polymorphic reset entry point — pick the right primitive for the
/// board family and run it.
///
/// FastLED/fbuild#687. Today the only primitive `fbuild-serial` owns
/// is the ESP DTR/RTS pulse ([`esp_hard_reset_blocking`]); the other
/// three primitives (`DtrPulse`, `TouchBaud1200`, `SwdViaCmsisDap`)
/// each get their own follow-up issue. Until those land, the
/// dispatcher returns `DelegateToCaller` so the caller can route the
/// reset elsewhere.
///
/// Acts as the debug-assert that #687 acceptance criterion 3 asks
/// for: a non-ESP family ends at `DelegateToCaller(other)` instead of
/// pulsing DTR=low on an LPC VCOM bridge and silently dropping every
/// target byte (the FastLED/FastLED#3300 trap).
pub fn dispatch_reset<P: DtrRtsControl + ?Sized>(
    family: crate::boards::BoardFamily,
    port: &mut P,
) -> serialport::Result<ResetDispatchOutcome> {
    use crate::boards::ResetMethod::*;
    match family.reset_method() {
        DtrRtsPulse => {
            esp_hard_reset_blocking(port)?;
            Ok(ResetDispatchOutcome::Done)
        }
        other @ (DtrPulse | TouchBaud1200 | SwdViaCmsisDap) => {
            tracing::debug!(
                "dispatch_reset: family={family:?} requires {other:?} \
                 — delegating to caller (not implemented in fbuild-serial)"
            );
            Ok(ResetDispatchOutcome::DelegateToCaller(other))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default)]
    struct RecordedPort {
        events: Vec<(&'static str, bool)>,
        fail_on: Option<&'static str>,
    }

    impl DtrRtsControl for RecordedPort {
        fn write_data_terminal_ready(&mut self, level: bool) -> serialport::Result<()> {
            if self.fail_on == Some("dtr") {
                return Err(serialport::Error::new(
                    serialport::ErrorKind::Io(std::io::ErrorKind::Other),
                    "fake DTR failure",
                ));
            }
            self.events.push(("DTR", level));
            Ok(())
        }
        fn write_request_to_send(&mut self, level: bool) -> serialport::Result<()> {
            if self.fail_on == Some("rts") {
                return Err(serialport::Error::new(
                    serialport::ErrorKind::Io(std::io::ErrorKind::Other),
                    "fake RTS failure",
                ));
            }
            self.events.push(("RTS", level));
            Ok(())
        }
    }

    #[test]
    fn idle_lines_clear_rts_before_dtr() {
        let mut port = RecordedPort::default();
        apply_idle_control_lines(&mut port, false, false);
        assert_eq!(port.events, vec![("RTS", false), ("DTR", false)]);
    }

    #[test]
    fn idle_lines_still_set_dtr_when_rts_write_fails() {
        let mut port = RecordedPort {
            fail_on: Some("rts"),
            ..RecordedPort::default()
        };
        apply_idle_control_lines(&mut port, true, true);
        assert_eq!(port.events, vec![("DTR", true)]);
    }

    #[test]
    fn esp_hard_reset_emits_canonical_sequence() {
        let mut port = RecordedPort::default();
        esp_hard_reset_blocking(&mut port).expect("esp_hard_reset should succeed against the mock");
        assert_eq!(
            port.events,
            vec![
                ("RTS", false), // release both lines first, which clears a
                ("DTR", false), // download strap latched by an earlier user
                ("RTS", true),  // EN low — reset hold
                ("RTS", false), // EN high — release reset
            ]
        );
    }

    #[test]
    fn pulse_holds_for_at_least_the_minimum_duration() {
        let mut port = RecordedPort::default();
        let start = std::time::Instant::now();
        esp_hard_reset_blocking(&mut port).expect("ok");
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(HARD_RESET_PULSE_MS),
            "reset pulse should hold RTS=high for at least {}ms, only slept {:?}",
            HARD_RESET_PULSE_MS,
            elapsed
        );
    }

    #[test]
    fn dtr_failure_short_circuits_before_any_rts_pulse() {
        let mut port = RecordedPort {
            fail_on: Some("dtr"),
            ..RecordedPort::default()
        };
        assert!(esp_hard_reset_blocking(&mut port).is_err());
        // Sequence step 1 failed; we must NOT have pulsed EN, otherwise we
        // would have left the chip in reset.
        assert!(
            !port.events.contains(&("RTS", true)),
            "the reset must not be asserted after a DTR error, got {:?}",
            port.events
        );
    }

    #[test]
    fn rts_failure_surfaces_to_caller() {
        let mut port = RecordedPort {
            fail_on: Some("rts"),
            ..RecordedPort::default()
        };
        assert!(esp_hard_reset_blocking(&mut port).is_err());
    }

    /// FastLED/fbuild#684 mirror of FastLED/FastLED#3339:
    /// `cdc_vcom_safe_assert` must end with both DTR=true and RTS=true so
    /// CDC-ACM bridges (LPC11U35, FTDI CDC) see "host ready" and forward
    /// the target MCU's bytes instead of silently dropping them.
    #[test]
    fn cdc_vcom_safe_assert_sets_both_lines_high() {
        let mut port = RecordedPort::default();
        cdc_vcom_safe_assert(&mut port).expect("cdc_vcom_safe_assert should succeed");
        assert_eq!(
            port.events,
            vec![("DTR", true), ("RTS", true)],
            "CDC-ACM bridges require DTR=true and RTS=true for the bridge \
             to forward bytes from the target MCU"
        );
    }

    #[test]
    fn cdc_vcom_safe_assert_dtr_failure_short_circuits_before_rts() {
        let mut port = RecordedPort {
            fail_on: Some("dtr"),
            ..RecordedPort::default()
        };
        assert!(cdc_vcom_safe_assert(&mut port).is_err());
        assert!(
            port.events.is_empty(),
            "an error on the DTR write must NOT proceed to the RTS write",
        );
    }

    #[test]
    fn cdc_vcom_safe_assert_rts_failure_surfaces() {
        let mut port = RecordedPort {
            fail_on: Some("rts"),
            ..RecordedPort::default()
        };
        assert!(cdc_vcom_safe_assert(&mut port).is_err());
    }

    // ─── FastLED/fbuild#687: dispatch_reset polymorphic routing ───

    /// ESP families route through `esp_hard_reset_blocking` and report
    /// `Done` — the canonical happy path.
    #[test]
    fn dispatch_reset_esp_families_run_inline_and_report_done() {
        for family in [
            crate::boards::BoardFamily::Esp32NativeUsbCdc,
            crate::boards::BoardFamily::Esp32ExternalUart,
        ] {
            let mut port = RecordedPort::default();
            let outcome = dispatch_reset(family, &mut port).expect("dispatch_reset Ok");
            assert_eq!(outcome, ResetDispatchOutcome::Done);
            assert_eq!(
                port.events,
                vec![
                    ("RTS", false),
                    ("DTR", false),
                    ("RTS", true),
                    ("RTS", false)
                ],
                "ESP family {family:?} must emit the canonical reset sequence"
            );
        }
    }

    /// CDC-ACM bridge → DelegateToCaller(SwdViaCmsisDap). MUST NOT
    /// touch DTR/RTS — that's the FastLED/FastLED#3300 silent-byte-
    /// drop trap.
    #[test]
    fn dispatch_reset_cdc_acm_delegates_without_touching_dtr_rts() {
        let mut port = RecordedPort::default();
        let outcome = dispatch_reset(crate::boards::BoardFamily::CdcAcmBridge, &mut port)
            .expect("dispatch_reset Ok");
        assert_eq!(
            outcome,
            ResetDispatchOutcome::DelegateToCaller(crate::boards::ResetMethod::SwdViaCmsisDap)
        );
        assert!(
            port.events.is_empty(),
            "CDC-ACM dispatch must NOT pulse DTR/RTS — that's the #3300 trap"
        );
    }

    /// Teensy / SAMD / RP2040 → DelegateToCaller(TouchBaud1200).
    #[test]
    fn dispatch_reset_1200bps_families_delegate() {
        for family in [
            crate::boards::BoardFamily::Teensy,
            crate::boards::BoardFamily::NativeUsbCdcReset1200Bps,
        ] {
            let mut port = RecordedPort::default();
            let outcome = dispatch_reset(family, &mut port).expect("dispatch_reset Ok");
            assert_eq!(
                outcome,
                ResetDispatchOutcome::DelegateToCaller(crate::boards::ResetMethod::TouchBaud1200),
                "family {family:?} must route to TouchBaud1200"
            );
            assert!(port.events.is_empty(), "no DTR/RTS pulse for {family:?}");
        }
    }

    /// Arduino auto-reset → DelegateToCaller(DtrPulse).
    #[test]
    fn dispatch_reset_arduino_delegates_to_dtr_pulse() {
        let mut port = RecordedPort::default();
        let outcome = dispatch_reset(crate::boards::BoardFamily::ArduinoAutoReset, &mut port)
            .expect("dispatch_reset Ok");
        assert_eq!(
            outcome,
            ResetDispatchOutcome::DelegateToCaller(crate::boards::ResetMethod::DtrPulse)
        );
        assert!(
            port.events.is_empty(),
            "no pulse — caller drives Arduino auto-reset"
        );
    }
}
