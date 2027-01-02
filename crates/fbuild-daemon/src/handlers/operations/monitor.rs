//! `POST /api/monitor` and the shared monitor-loop state machine used
//! by both the standalone monitor handler and the post-deploy monitor
//! attached to `/api/deploy`.

use crate::context::DaemonContext;
use crate::models::{MonitorRequest, OperationResponse};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use fbuild_serial::SerialStreamEvent;
use std::sync::Arc;

/// Outcome of a post-deploy monitor session.
#[derive(Debug)]
pub(crate) enum MonitorOutcome {
    /// halt-on-success pattern matched
    Success(String),
    /// halt-on-error pattern matched
    Error(String),
    /// Timeout reached
    Timeout { expect_found: bool },
    /// ESP ROM download-mode was detected AND the caller opted in to
    /// auto-recovery via `MonitorRequest.auto_recover_from_download_mode`.
    /// The HTTP handler issues an `esp_hard_reset` against the same port,
    /// then folds the recovery outcome back into Success/Error.
    /// See FastLED/fbuild#532.
    RecoverDownloadMode {
        signal: fbuild_serial::boot_mode::BootModeSignal,
    },
}

/// A caller-supplied monitor field that failed validation. HTTP handlers map
/// this to `400 Bad Request` naming the offending field, instead of silently
/// disabling the halt condition or panicking inside the Axum task the way the
/// old infallible constructor did (FastLED/fbuild#2379).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MonitorValidationError {
    /// `timeout_secs` was negative, `NaN`, infinite or too large to be a
    /// `std::time::Duration` (the old code called `from_secs_f64`, which
    /// panics on all of those).
    Timeout { value: String, reason: String },
    /// `halt_on_error` / `halt_on_success` / `expect` did not compile (the old
    /// code called `.ok()` and ran with the condition silently disabled).
    Regex {
        field: &'static str,
        pattern: String,
        reason: String,
    },
}

impl std::fmt::Display for MonitorValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout { value, reason } => write!(
                formatter,
                "invalid monitor timeout_secs {value}: {reason} (expected a finite, \
                 non-negative number of seconds)"
            ),
            Self::Regex {
                field,
                pattern,
                reason,
            } => write!(
                formatter,
                "invalid monitor {field} regex {pattern:?}: {reason}"
            ),
        }
    }
}

impl std::error::Error for MonitorValidationError {}

fn monitor_timeout_duration(
    timeout_secs: Option<f64>,
) -> Result<Option<std::time::Duration>, MonitorValidationError> {
    timeout_secs
        .map(|secs| {
            std::time::Duration::try_from_secs_f64(secs).map_err(|error| {
                MonitorValidationError::Timeout {
                    value: secs.to_string(),
                    reason: error.to_string(),
                }
            })
        })
        .transpose()
}

fn compile_monitor_regex(
    field: &'static str,
    pattern: Option<&str>,
) -> Result<Option<regex::Regex>, MonitorValidationError> {
    pattern
        .map(|pattern| {
            regex::RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
                .map_err(|error| MonitorValidationError::Regex {
                    field,
                    pattern: pattern.to_string(),
                    reason: error.to_string(),
                })
        })
        .transpose()
}

pub(crate) struct MonitorState {
    halt_error_re: Option<regex::Regex>,
    halt_success_re: Option<regex::Regex>,
    expect_re: Option<regex::Regex>,
    start: std::time::Instant,
    timeout_dur: Option<std::time::Duration>,
    expect_found: bool,
    show_timestamp: bool,
    auto_recover_from_download_mode: bool,
}

impl MonitorState {
    /// Fallible constructor (#2379): every caller-supplied field is validated
    /// up front so a malformed request produces a typed error instead of a
    /// silently disabled halt condition or a panic in `from_secs_f64`.
    pub(crate) fn try_new(
        timeout_secs: Option<f64>,
        halt_on_error: Option<&str>,
        halt_on_success: Option<&str>,
        expect: Option<&str>,
        show_timestamp: bool,
        auto_recover_from_download_mode: bool,
    ) -> Result<Self, MonitorValidationError> {
        Self::validate_conditions(timeout_secs, halt_on_error, halt_on_success, expect)?;
        Ok(Self {
            halt_error_re: compile_monitor_regex("halt_on_error", halt_on_error)?,
            halt_success_re: compile_monitor_regex("halt_on_success", halt_on_success)?,
            expect_re: compile_monitor_regex("expect", expect)?,
            start: std::time::Instant::now(),
            timeout_dur: monitor_timeout_duration(timeout_secs)?,
            expect_found: false,
            show_timestamp,
            auto_recover_from_download_mode,
        })
    }

    /// Validate the caller-supplied monitor fields WITHOUT starting the
    /// timeout clock or attaching to a port. `/api/deploy` runs this before it
    /// flashes anything so a malformed post-deploy monitor is rejected up
    /// front, not after the board is already written (#2379).
    pub(crate) fn validate_conditions(
        timeout_secs: Option<f64>,
        halt_on_error: Option<&str>,
        halt_on_success: Option<&str>,
        expect: Option<&str>,
    ) -> Result<(), MonitorValidationError> {
        monitor_timeout_duration(timeout_secs)?;
        compile_monitor_regex("halt_on_error", halt_on_error)?;
        compile_monitor_regex("halt_on_success", halt_on_success)?;
        compile_monitor_regex("expect", expect)?;
        Ok(())
    }

    pub(crate) fn timed_out(&self) -> bool {
        self.timeout_dur
            .is_some_and(|dur| self.start.elapsed() >= dur)
    }

    pub(crate) fn remaining(&self) -> Option<std::time::Duration> {
        self.timeout_dur
            .map(|dur| dur.saturating_sub(self.start.elapsed()))
    }

    pub(crate) fn timeout_outcome(&self) -> MonitorOutcome {
        MonitorOutcome::Timeout {
            expect_found: self.expect_found,
        }
    }

    pub(crate) fn expect_found(&self) -> bool {
        self.expect_found
    }

    #[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
    pub(crate) fn process_line(&mut self, line: &str) -> Option<MonitorOutcome> {
        if self.show_timestamp {
            let total_secs = self.start.elapsed().as_secs_f64();
            let minutes = (total_secs / 60.0) as u64;
            let seconds = total_secs % 60.0;
            tracing::info!("{:02}:{:05.2} {}", minutes, seconds, line);
        } else {
            tracing::info!("{}", line);
        }

        if let Some(ref re) = self.expect_re {
            if re.is_match(line) {
                self.expect_found = true;
            }
        }

        // A board stuck in the ESP ROM serial bootloader ("download mode")
        // never emits application output, so a monitor that keeps waiting for
        // the full timeout looks like a host-side deadlock and returns a bland
        // "completed (timeout)" success while the board is effectively bricked.
        // Halt immediately and surface the exact boot-mode problem so callers
        // (and the post-deploy monitor) fail fast with an actionable message.
        // See FastLED/fbuild#532.
        if let Some(signal) = fbuild_serial::boot_mode::detect_download_mode(line) {
            tracing::warn!("{}", signal.diagnostic());
            if self.auto_recover_from_download_mode {
                // Caller opted in; let the HTTP handler issue the DTR/RTS
                // hard-reset against the owned port and fold the recovery
                // outcome back into Success/Error.
                return Some(MonitorOutcome::RecoverDownloadMode { signal });
            }
            return Some(MonitorOutcome::Error(format!(
                "ESP ROM download-mode detected: {}",
                signal.diagnostic()
            )));
        }

        if let Some(ref re) = self.halt_error_re {
            if re.is_match(line) {
                return Some(MonitorOutcome::Error(format!(
                    "halt-on-error pattern matched: {}",
                    line
                )));
            }
        }

        if let Some(ref re) = self.halt_success_re {
            if re.is_match(line) {
                return Some(MonitorOutcome::Success(format!(
                    "halt-on-success pattern matched: {}",
                    line
                )));
            }
        }

        None
    }
}

/// Run a monitor loop reading lines from broadcast, checking halt conditions
/// using case-insensitive regex (matching Python's re.search behavior).
pub(crate) async fn run_monitor_loop(
    rx: &mut tokio::sync::broadcast::Receiver<SerialStreamEvent>,
    mut state: MonitorState,
) -> MonitorOutcome {
    loop {
        if state.timed_out() {
            return state.timeout_outcome();
        }

        let recv_timeout = state
            .remaining()
            .unwrap_or(std::time::Duration::from_secs(1));

        match tokio::time::timeout(recv_timeout, rx.recv()).await {
            Ok(Ok(SerialStreamEvent::Data(line))) => {
                if let Some(outcome) = state.process_line(&line) {
                    return outcome;
                }
            }
            Ok(Ok(SerialStreamEvent::Preempted { reason, .. })) => {
                return MonitorOutcome::Error(format!("serial monitor preempted: {reason}"));
            }
            Ok(Ok(SerialStreamEvent::PortDisconnected {
                port,
                reason,
                message,
            })) => {
                return MonitorOutcome::Error(format!(
                    "serial port {port} disconnected ({reason}): {message}"
                ));
            }
            Ok(Ok(SerialStreamEvent::PortRenumbered { .. }))
            | Ok(Ok(SerialStreamEvent::PortReattached { .. })) => {}
            Ok(Ok(SerialStreamEvent::PortRebindFailed {
                port,
                new_port,
                reason,
                message,
            })) => {
                return MonitorOutcome::Error(format!(
                    "serial port {port} failed to rebind to {new_port} ({reason}): {message}"
                ));
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                tracing::warn!("monitor lagged, skipped {} messages", n);
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                return state.timeout_outcome();
            }
            Err(_) => {
                // Timeout on recv — check if overall timeout expired
                if state.timed_out() {
                    return state.timeout_outcome();
                }
                // No overall timeout: just keep waiting
            }
        }
    }
}

/// Hard ceiling on a single `/api/monitor` request when the caller did
/// not specify a `timeout`. Without this, a CLI client that disconnects
/// would leave the handler awaiting on a never-firing serial channel
/// indefinitely. 300 s is well above any normal interactive monitor
/// session and well below "the daemon is wedged". See FastLED/fbuild#808.
const MONITOR_DEFAULT_HARD_DEADLINE_SECS: f64 = 300.0;

/// Cap on the `open_port` await inside the handler entry path. USB
/// re-enumeration on Windows can legitimately stall an `open_port` for
/// 10+ seconds; 30 s is a generous ceiling that still beats a stuck
/// serial driver hanging the HTTP response forever. See FastLED/fbuild#808.
const SERIAL_OPEN_PORT_TIMEOUT_SECS: u64 = 30;

/// POST /api/monitor
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
pub async fn monitor(
    State(ctx): State<Arc<DaemonContext>>,
    Json(req): Json<MonitorRequest>,
) -> (StatusCode, Json<OperationResponse>) {
    let request_id = req
        .request_id
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let port = req.port.unwrap_or_else(|| "/dev/ttyUSB0".to_string());
    let baud_rate = req.baud_rate.unwrap_or(115200);

    // Validate the caller-supplied halt conditions and timeout BEFORE we
    // touch the port: a malformed regex or a negative/NaN/Infinity timeout
    // must come back as `400 Bad Request` naming the field, not as a silently
    // disabled halt condition or a panicked Axum task (FastLED/fbuild#2379).
    if let Err(error) = MonitorState::validate_conditions(
        req.timeout,
        req.halt_on_error.as_deref(),
        req.halt_on_success.as_deref(),
        req.expect.as_deref(),
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(OperationResponse::fail(request_id, error.to_string())),
        );
    }

    // Opening the port can reset the board, so it needs the same lease check
    // as the `/ws/serial-monitor` attach (FastLED/fbuild#2817).
    if let Err(error) = ctx
        .admit_device_operation(&port, req.lease_id.as_deref())
        .await
    {
        return (
            StatusCode::CONFLICT,
            Json(OperationResponse::fail(request_id, error.message())),
        );
    }

    // FastLED/fbuild#808 (CRITICAL): wrap `open_port` in a wall-clock
    // timeout. USB re-enumeration / a wedged kernel serial driver can
    // otherwise stall this handler for an unbounded interval.
    let open_result = tokio::time::timeout(
        std::time::Duration::from_secs(SERIAL_OPEN_PORT_TIMEOUT_SECS),
        ctx.serial_manager
            .open_port(&port, baud_rate, &request_id, None, None),
    )
    .await;
    match open_result {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(OperationResponse::fail(
                    request_id,
                    format!("failed to open port: {}", e),
                )),
            );
        }
        Err(_) => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Json(OperationResponse::fail(
                    request_id,
                    if let Some(holder) =
                        crate::handlers::locks::dead_client_holder(&ctx.serial_manager, &port)
                    {
                        format!(
                            "open_port({}) exceeded {}s — {}",
                            port, SERIAL_OPEN_PORT_TIMEOUT_SECS, holder
                        )
                    } else {
                        match fbuild_serial::port_holders::describe_port_holders(&port).await {
                            Some(holder) => format!(
                                "open_port({}) exceeded {}s — {} (timeout cause unknown)",
                                port, SERIAL_OPEN_PORT_TIMEOUT_SECS, holder
                            ),
                            None => format!(
                                "open_port({}) exceeded {}s — serial driver may be wedged",
                                port, SERIAL_OPEN_PORT_TIMEOUT_SECS
                            ),
                        }
                    },
                )),
            );
        }
    }

    // If halt conditions or timeout are set, run a monitor loop
    let has_conditions = req.halt_on_error.is_some()
        || req.halt_on_success.is_some()
        || req.expect.is_some()
        || req.timeout.is_some();

    if has_conditions {
        let mut rx = match ctx.serial_manager.attach_reader(&port, &request_id, None) {
            Some(rx) => rx,
            None => {
                return (
                    StatusCode::OK,
                    Json(OperationResponse::ok(
                        request_id,
                        format!(
                            "monitoring {} at {} baud (no broadcast channel)",
                            port, baud_rate
                        ),
                    )),
                );
            }
        };

        // FastLED/fbuild#808 (CRITICAL): apply a default hard ceiling
        // to monitor sessions that opted out of an explicit timeout.
        // Callers that pass `timeout: None` (the common CLI case) used
        // to hang the handler indefinitely whenever the broadcast
        // channel stayed quiet; the default ceiling ensures the
        // request always returns to the client even when no halt
        // pattern fires. Explicit caller-supplied timeouts are
        // honoured as-is (the user opted in to whatever ceiling they
        // wrote).
        let effective_timeout = req.timeout.or(Some(MONITOR_DEFAULT_HARD_DEADLINE_SECS));
        let state = match MonitorState::try_new(
            effective_timeout,
            req.halt_on_error.as_deref(),
            req.halt_on_success.as_deref(),
            req.expect.as_deref(),
            req.show_timestamp,
            req.auto_recover_from_download_mode,
        ) {
            Ok(state) => state,
            // Unreachable: `validate_conditions` at the top of this handler
            // already rejected every value `try_new` rejects. Release the
            // reader and answer 400 instead of `expect()`-panicking (#2379).
            Err(error) => {
                ctx.serial_manager.detach_reader(&port, &request_id);
                return (
                    StatusCode::BAD_REQUEST,
                    Json(OperationResponse::fail(request_id, error.to_string())),
                );
            }
        };
        let raw_result = run_monitor_loop(&mut rx, state).await;

        // Fold the ESP auto-recovery branch into Success/Error BEFORE we
        // detach the reader and close the port — `esp_hard_reset` borrows
        // the same `serial_handle` we'd be tearing down below. See
        // FastLED/fbuild#532.
        let result = match raw_result {
            MonitorOutcome::RecoverDownloadMode { signal } => {
                tracing::info!(
                    port,
                    "monitor: attempting ESP auto-recovery from ROM download mode"
                );
                match ctx.serial_manager.esp_hard_reset(&port, &request_id).await {
                    Ok(()) => MonitorOutcome::Success(format!(
                        "ESP auto-recovery succeeded after detecting {}: pulsed DTR/RTS \
                         hard-reset; chip should now boot from flash",
                        signal.diagnostic()
                    )),
                    Err(e) => MonitorOutcome::Error(format!(
                        "ESP auto-recovery failed after detecting {}: {}",
                        signal.diagnostic(),
                        e
                    )),
                }
            }
            other => other,
        };

        ctx.serial_manager.detach_reader(&port, &request_id);
        // Delay physical close briefly so close -> immediate reconnect
        // patterns remain logical and don't thrash the USB CDC handle.
        // Mirrors the WebSocket cleanup path. See FastLED/fbuild#592/#632.
        if !ctx.serial_manager.has_clients(&port) {
            ctx.serial_manager.close_port_after_grace_if_idle(
                &port,
                &request_id,
                std::time::Duration::from_secs(2),
            );
        }

        return match result {
            MonitorOutcome::Success(msg) => {
                (StatusCode::OK, Json(OperationResponse::ok(request_id, msg)))
            }
            MonitorOutcome::Error(msg) => (
                StatusCode::OK,
                Json(OperationResponse::fail(request_id, msg)),
            ),
            MonitorOutcome::Timeout { expect_found } => {
                if req.expect.is_some() && !expect_found {
                    (
                        StatusCode::OK,
                        Json(OperationResponse::fail(
                            request_id,
                            "monitor timed out (expected pattern not found)".to_string(),
                        )),
                    )
                } else {
                    (
                        StatusCode::OK,
                        Json(OperationResponse::ok(
                            request_id,
                            "monitor completed (timeout)".to_string(),
                        )),
                    )
                }
            }
            // Unreachable: the fold above folds `RecoverDownloadMode` into
            // Success or Error before this match runs. Defensive arm rather
            // than `unreachable!()` so a future caller that bypasses the fold
            // gets a clean error response instead of a daemon panic.
            MonitorOutcome::RecoverDownloadMode { signal } => (
                StatusCode::OK,
                Json(OperationResponse::fail(
                    request_id,
                    format!(
                        "internal: RecoverDownloadMode escaped the auto-recovery \
                         fold ({})",
                        signal.diagnostic()
                    ),
                )),
            ),
        };
    }

    (
        StatusCode::OK,
        Json(OperationResponse::ok(
            request_id,
            format!("monitoring {} at {} baud", port, baud_rate),
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> MonitorState {
        MonitorState::try_new(
            Some(5.0),
            None,
            Some("READY"),
            Some("BOOT_OK"),
            false,
            false,
        )
        .expect("valid monitor state")
    }

    fn state_with_auto_recover() -> MonitorState {
        MonitorState::try_new(Some(5.0), None, Some("READY"), Some("BOOT_OK"), false, true)
            .expect("valid monitor state")
    }

    #[test]
    fn download_mode_line_halts_with_diagnostic() {
        let mut s = state();
        let outcome = s
            .process_line("rst:0x1 (POWERON),boot:0x23 DOWNLOAD(USB/UART0)")
            .expect("download-mode line must halt the monitor");
        match outcome {
            MonitorOutcome::Error(msg) => {
                assert!(
                    msg.contains("download-mode"),
                    "diagnostic should name the boot-mode problem, got: {msg}"
                );
            }
            other => panic!("expected Error outcome, got {other:?}"),
        }
    }

    #[test]
    fn download_mode_routes_to_recover_when_auto_recover_enabled() {
        let mut s = state_with_auto_recover();
        let outcome = s
            .process_line("waiting for download")
            .expect("download-mode line must halt the monitor");
        match outcome {
            MonitorOutcome::RecoverDownloadMode { signal } => {
                assert_eq!(
                    signal,
                    fbuild_serial::boot_mode::BootModeSignal::WaitingForDownload,
                    "the WaitingForDownload signal should propagate so the HTTP \
                     handler can attribute the recovery in its response"
                );
            }
            other => panic!("expected RecoverDownloadMode outcome, got {other:?}"),
        }
    }

    #[test]
    fn auto_recover_flag_does_not_affect_normal_halt_paths() {
        let mut s = state_with_auto_recover();
        // Application output that is NOT a download-mode signal must still
        // flow through the regular halt-on-success / halt-on-error / expect
        // pipeline; the auto-recover flag only changes the download-mode
        // branch. In `state_with_auto_recover` the halt-on-success regex is
        // "READY" and the expect regex is "BOOT_OK" (matches `state()`).
        assert!(s.process_line("Hello from app_main").is_none());
        assert!(matches!(
            s.process_line("system READY now"),
            Some(MonitorOutcome::Success(_))
        ));
    }

    #[test]
    fn waiting_for_download_halts() {
        let mut s = state();
        assert!(
            matches!(
                s.process_line("waiting for download"),
                Some(MonitorOutcome::Error(_))
            ),
            "`waiting for download` must surface as an error, not a silent wait"
        );
    }

    #[test]
    fn normal_app_output_does_not_halt() {
        let mut s = state();
        assert!(s.process_line("Hello from app_main").is_none());
        assert!(s.process_line("boot:0x13 (SPI_FAST_FLASH_BOOT)").is_none());
    }

    #[test]
    fn halt_on_success_and_expect_still_work() {
        let mut s = state();
        // expect is observed without halting.
        assert!(s.process_line("BOOT_OK reached").is_none());
        assert!(s.expect_found());
        // halt-on-success still terminates the loop.
        match s.process_line("system READY now") {
            Some(MonitorOutcome::Success(msg)) => assert!(msg.contains("READY")),
            other => panic!("expected Success outcome, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn monitor_loop_errors_on_port_disconnected_event() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(4);
        tx.send(SerialStreamEvent::PortDisconnected {
            port: "COM3".to_string(),
            reason: "read_error".to_string(),
            message: "device disconnected".to_string(),
        })
        .unwrap();

        let state = MonitorState::try_new(Some(5.0), None, Some("READY"), None, false, false)
            .expect("valid monitor state");
        let outcome = run_monitor_loop(&mut rx, state).await;

        match outcome {
            MonitorOutcome::Error(msg) => {
                assert!(msg.contains("COM3"));
                assert!(msg.contains("read_error"));
                assert!(msg.contains("device disconnected"));
            }
            other => panic!("expected Error outcome, got {other:?}"),
        }
    }

    #[test]
    fn legacy_constructor_panicked_on_bad_timeouts_and_dropped_bad_regexes() {
        // RED proof for #2379: these are the two calls the pre-fix
        // `MonitorState::new` made for every request.
        let panicked =
            std::panic::catch_unwind(|| std::time::Duration::from_secs_f64(-1.0)).is_err();
        assert!(
            panicked,
            "old code called Duration::from_secs_f64, so a negative timeout panicked"
        );
        // Concatenated at run time so `clippy::invalid_regex` does not flag
        // this deliberate pre-fix reproduction at compile time.
        let unclosed = ["[", "unclosed"].concat();
        let dropped = regex::RegexBuilder::new(&unclosed)
            .case_insensitive(true)
            .build()
            .ok();
        assert!(
            dropped.is_none(),
            "old code called .ok(), so an invalid regex became a silently disabled condition"
        );
    }

    fn monitor_request(value: serde_json::Value) -> MonitorRequest {
        serde_json::from_value(value).expect("valid MonitorRequest")
    }

    #[test]
    fn try_new_rejects_non_finite_and_negative_timeouts() {
        for bad in [
            -1.0_f64,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1.0e300,
        ] {
            let error = MonitorState::try_new(Some(bad), None, None, None, false, false)
                .err()
                .unwrap_or_else(|| panic!("timeout {bad} must be rejected"));
            assert!(
                matches!(error, MonitorValidationError::Timeout { .. }),
                "expected a Timeout error for {bad}, got {error:?}"
            );
            assert!(
                error.to_string().contains("timeout_secs"),
                "error should name the field: {error}"
            );
        }
    }

    #[test]
    fn try_new_accepts_finite_non_negative_timeouts() {
        for good in [0.0_f64, 0.001, 5.0, 300.0] {
            assert!(
                MonitorState::try_new(Some(good), None, None, None, false, false).is_ok(),
                "timeout {good} should be accepted"
            );
        }
        assert!(MonitorState::try_new(None, None, None, None, false, false).is_ok());
    }

    #[test]
    fn try_new_rejects_an_unclosed_regex_and_names_the_field() {
        let error = MonitorState::try_new(Some(5.0), Some("[unclosed"), None, None, false, false)
            .err()
            .expect("an invalid halt_on_error regex must be rejected");
        match &error {
            MonitorValidationError::Regex { field, pattern, .. } => {
                assert_eq!(*field, "halt_on_error");
                assert_eq!(pattern, "[unclosed");
            }
            other => panic!("expected a Regex error, got {other:?}"),
        }
        assert!(error.to_string().contains("halt_on_error"));

        let error = MonitorState::try_new(Some(5.0), None, Some("[unclosed"), None, false, false)
            .err()
            .expect("an invalid halt_on_success regex must be rejected");
        assert!(
            matches!(
                error,
                MonitorValidationError::Regex {
                    field: "halt_on_success",
                    ..
                }
            ),
            "got {error:?}"
        );

        let error = MonitorState::try_new(Some(5.0), None, None, Some("(unclosed"), false, false)
            .err()
            .expect("an invalid expect regex must be rejected");
        assert!(
            matches!(
                error,
                MonitorValidationError::Regex {
                    field: "expect",
                    ..
                }
            ),
            "got {error:?}"
        );
    }

    #[test]
    fn try_new_keeps_case_insensitive_regexes_working() {
        let mut state = MonitorState::try_new(Some(5.0), None, Some("ready"), None, false, false)
            .expect("a valid regex must be accepted");
        match state.process_line("system READY now") {
            Some(MonitorOutcome::Success(message)) => assert!(message.contains("READY")),
            other => panic!("expected Success, got {other:?}"),
        }
    }

    #[test]
    fn validate_conditions_rejects_bad_fields_without_a_state() {
        assert!(
            MonitorState::validate_conditions(Some(0.0), Some("BOOT"), None, Some("ok")).is_ok()
        );
        assert!(MonitorState::validate_conditions(Some(-1.0), None, None, None).is_err());
        assert!(MonitorState::validate_conditions(None, Some("[unclosed"), None, None).is_err());
    }

    #[tokio::test]
    async fn post_monitor_rejects_a_negative_timeout_with_400() {
        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let ctx = std::sync::Arc::new(DaemonContext::new(
            0,
            shutdown_tx,
            "monitor-validation-test".to_string(),
        ));
        let request = monitor_request(serde_json::json!({
            "project_dir": ".",
            "port": "COM2379",
            "timeout": -1.0,
        }));

        let (status, Json(response)) = monitor(State(ctx), Json(request)).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!response.success);
        assert!(
            response.message.contains("timeout_secs"),
            "400 should name the offending field: {}",
            response.message
        );
    }

    #[tokio::test]
    async fn post_monitor_rejects_an_invalid_halt_regex_with_400() {
        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let ctx = std::sync::Arc::new(DaemonContext::new(
            0,
            shutdown_tx,
            "monitor-validation-test".to_string(),
        ));
        let request = monitor_request(serde_json::json!({
            "project_dir": ".",
            "port": "COM2379",
            "timeout": 5.0,
            "halt_on_error": "[unclosed",
        }));

        let (status, Json(response)) = monitor(State(ctx), Json(request)).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!response.success);
        assert!(
            response.message.contains("halt_on_error"),
            "400 should name the offending field: {}",
            response.message
        );
    }
}
