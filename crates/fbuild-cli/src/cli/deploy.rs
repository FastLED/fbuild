//! `fbuild deploy`, `fbuild monitor`, and `fbuild test-emu` handlers,
//! plus the destination/emulator resolution helpers they share.

use super::build::open_in_browser;
use crate::daemon_client::{self, DaemonClient, DeployRequest, OperationResponse, TestEmuRequest};
use crate::output;
use fbuild_serial::{SerialClientMessage, SerialServerMessage};
use futures::{FutureExt, SinkExt, StreamExt};
use std::io::Write;
use std::time::{Duration, Instant};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{self, Message},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliEmulatorKind {
    Qemu,
    Avr8js,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliDeployRoute {
    Device,
    Emulator(CliEmulatorKind),
}

pub fn infer_cli_default_emulator_kind(
    project_dir: &str,
    environment: Option<&str>,
) -> fbuild_core::Result<Option<CliEmulatorKind>> {
    let project_dir = std::path::Path::new(project_dir);
    let config = fbuild_config::PlatformIOConfig::from_path(&project_dir.join("platformio.ini"))
        .map_err(|e| {
            fbuild_core::FbuildError::Other(format!("failed to parse platformio.ini: {}", e))
        })?;
    let env_name = environment
        .map(|s| s.to_string())
        .or_else(|| config.get_default_environment().map(|s| s.to_string()))
        .unwrap_or_else(|| "default".to_string());
    let env_config = config.get_env_config(&env_name).map_err(|e| {
        fbuild_core::FbuildError::Other(format!("invalid environment '{}': {}", env_name, e))
    })?;
    let platform_str = env_config.get("platform").cloned().unwrap_or_default();
    let Some(platform) = fbuild_core::Platform::from_platform_str(&platform_str) else {
        return Ok(None);
    };
    let Some(board_id) = env_config.get("board").cloned() else {
        return Ok(None);
    };
    let board_overrides = config.get_board_overrides(&env_name).unwrap_or_default();
    let board = fbuild_config::BoardConfig::from_board_id_with_override_fallback(
        &board_id,
        &board_overrides,
        Some(project_dir),
    );
    Ok(
        match (platform, board.as_ref().map(|board| board.mcu.as_str())) {
            (fbuild_core::Platform::AtmelAvr, _) | (fbuild_core::Platform::AtmelMegaAvr, _) => {
                Some(CliEmulatorKind::Avr8js)
            }
            (fbuild_core::Platform::Espressif32, Some(mcu))
                if mcu.eq_ignore_ascii_case("esp32s3") =>
            {
                Some(CliEmulatorKind::Qemu)
            }
            _ => None,
        },
    )
}

pub fn resolve_cli_deploy_route(
    to: Option<&str>,
    emulator: Option<&str>,
    target: Option<&str>,
    qemu: bool,
    default_emulator: Option<CliEmulatorKind>,
) -> fbuild_core::Result<CliDeployRoute> {
    if let Some(target) = target {
        return match target {
            "device" => Ok(CliDeployRoute::Device),
            "qemu" => Ok(CliDeployRoute::Emulator(CliEmulatorKind::Qemu)),
            "avr8js" => Ok(CliDeployRoute::Emulator(CliEmulatorKind::Avr8js)),
            other => Err(fbuild_core::FbuildError::Other(format!(
                "unsupported deploy target '{}'",
                other
            ))),
        };
    }

    match to.unwrap_or("device") {
        "device" => {
            if qemu {
                return Err(fbuild_core::FbuildError::Other(
                    "--qemu cannot be combined with --to device".to_string(),
                ));
            }
            if let Some(emulator) = emulator {
                return Err(fbuild_core::FbuildError::Other(format!(
                    "--emulator {} requires --to emu",
                    emulator
                )));
            }
            Ok(CliDeployRoute::Device)
        }
        "emu" | "emulator" => {
            let emulator = if qemu {
                if let Some(explicit) = emulator {
                    if explicit != "qemu" {
                        return Err(fbuild_core::FbuildError::Other(
                            "--qemu cannot be combined with a different --emulator".to_string(),
                        ));
                    }
                }
                "qemu"
            } else {
                match emulator {
                    Some(explicit) => explicit,
                    None => match default_emulator {
                        Some(CliEmulatorKind::Qemu) => "qemu",
                        Some(CliEmulatorKind::Avr8js) => "avr8js",
                        None => {
                            return Err(fbuild_core::FbuildError::Other(
                                "--to emu requires an explicit --emulator for this board"
                                    .to_string(),
                            ));
                        }
                    },
                }
            };
            match emulator {
                "qemu" => Ok(CliDeployRoute::Emulator(CliEmulatorKind::Qemu)),
                "avr8js" => Ok(CliDeployRoute::Emulator(CliEmulatorKind::Avr8js)),
                other => Err(fbuild_core::FbuildError::Other(format!(
                    "unsupported emulator '{}'",
                    other
                ))),
            }
        }
        other => Err(fbuild_core::FbuildError::Other(format!(
            "unsupported deploy destination '{}'",
            other
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_deploy(
    project_dir: String,
    environment: Option<String>,
    port: Option<String>,
    lease_id: Option<String>,
    lease_wait: Option<u64>,
    protocol: Option<String>,
    transport: Option<String>,
    clean: bool,
    clean_all: bool,
    monitor_after: bool,
    verbose: bool,
    timeout: Option<f64>,
    halt_on_error: Option<String>,
    halt_on_success: Option<String>,
    expect: Option<String>,
    no_timestamp: bool,
    skip_build: bool,
    qemu: bool,
    qemu_timeout: u32,
    baud_rate: Option<u32>,
    no_probe_rs: bool,
    skip_flash_size_preflight: bool,
    to: Option<String>,
    emulator: Option<String>,
    target: Option<String>,
    output_dir: Option<String>,
    usb_recovery_policy: fbuild_core::usb::UsbRecoveryPolicy,
    shrink: fbuild_build::shrink::ShrinkMode,
    prebuilt_libs: fbuild_build::prebuilt::PrebuiltPolicy,
) -> fbuild_core::Result<()> {
    // Linux: make attached boards openable without root (FastLED/fbuild#1621).
    super::udev_install::ensure_device_access();
    // A `--port ser=<USB serial>` selector is forwarded as-is: the daemon
    // resolves it right before the port is opened, after the (possibly long)
    // build, so a device that re-enumerates meanwhile is still found (#1428).
    daemon_client::ensure_daemon_running().await?;
    let client = DaemonClient::new();
    daemon_client::warn_if_daemon_identity_mismatch(&client, &project_dir).await;

    let default_emulator = if matches!(to.as_deref(), Some("emu" | "emulator"))
        && emulator.is_none()
        && target.is_none()
        && !qemu
    {
        infer_cli_default_emulator_kind(&project_dir, environment.as_deref())?
    } else {
        None
    };
    let deploy_route = resolve_cli_deploy_route(
        to.as_deref(),
        emulator.as_deref(),
        target.as_deref(),
        qemu,
        default_emulator,
    )?;

    let (caller_pid, caller_cwd) = daemon_client::caller_info();
    let pio_env = daemon_client::capture_pio_env_for_project(&project_dir);
    let req = DeployRequest {
        build_dir_override: daemon_client::capture_build_root(&project_dir),
        project_dir,
        environment,
        port,
        lease_id,
        lease_wait_ms: lease_wait.unwrap_or(0) * 1000,
        protocol,
        transport,
        monitor_after,
        skip_build,
        clean_build: clean || clean_all,
        clean_all,
        verbose,
        monitor_timeout: timeout,
        monitor_halt_on_error: halt_on_error,
        monitor_halt_on_success: halt_on_success,
        monitor_expect: expect,
        monitor_show_timestamp: !no_timestamp,
        baud_rate,
        no_probe_rs,
        skip_flash_size_preflight,
        to,
        emulator,
        target,
        qemu,
        qemu_timeout,
        request_id: None,
        caller_pid,
        caller_cwd,
        src_dir: std::env::var("PLATFORMIO_SRC_DIR")
            .ok()
            .filter(|s| !s.is_empty()),
        caller_path: std::env::var("PATH").ok(),
        output_dir,
        pio_env,
        usb_recovery_policy,
        shrink: Some(shrink.as_str().to_string()),
        prebuilt_libs: Some(prebuilt_libs.as_str().to_string()),
    };

    let resp = client.deploy(&req).await?;
    // Physical deployers also return transport diagnostics in stdout/stderr
    // (for example the RP2040 mass-storage and managed-picotool errors). Keep
    // those visible instead of replaying streams only for emulator routes.
    let message_is_streamed = operation_streams_include_message(&resp);
    print_operation_streams(&resp);
    if !message_is_streamed {
        output::result(&resp.message);
    }
    // FastLED/fbuild#1152: the daemon may attach a typed exact-device USB
    // recovery request. Apply the --admin/--no-admin policy here; with
    // explicit --admin this launches the one-shot elevated helper at most
    // once and then retries/rescans on freshly enumerated transports only.
    let resp = maybe_recover_and_retry(resp, &client, &req, usb_recovery_policy).await?;
    if !resp.success {
        // process::exit skips normal destructor-based stdio flushing. Preserve
        // the daemon's final stdout/stderr when fbuild is piped by automation.
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        std::process::exit(resp.exit_code);
    }
    // Open browser for avr8js only when daemon returned a launch URL (non-headless mode)
    if deploy_route == CliDeployRoute::Emulator(CliEmulatorKind::Avr8js) {
        if let Some(url) = resp.launch_url.as_deref() {
            if let Err(e) = open_in_browser(url).await {
                output::warn(format!("failed to open browser: {}", e));
                output::warn(format!("open this URL manually: {}", url));
            }
        }
    }
    Ok(())
}

/// FastLED/fbuild#1152: consume a typed exact-device recovery request from
/// the daemon's deploy response.
///
/// Policy-gated: only an explicit interactive `--admin` launches the #1148
/// one-shot elevated helper, exactly once. After a successful helper run all
/// prior port/volume facts are discarded: a failed transfer is retried once
/// through a fresh deployment (never rebuilding), while an already-confirmed
/// flash only rescans for the recovered runtime endpoint. Default,
/// `--no-admin`, CI, and non-interactive sessions never elevate.
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
async fn maybe_recover_and_retry(
    resp: OperationResponse,
    client: &DaemonClient,
    req: &DeployRequest,
    policy: fbuild_core::usb::UsbRecoveryPolicy,
) -> fbuild_core::Result<OperationResponse> {
    use super::usb_recovery::{self, RecoveryRunOutcome};

    let Some(request) = resp.usb_recovery.clone() else {
        return Ok(resp);
    };
    output::diagnostic(format!(
        "deploy target {} is a known-unhealthy Windows devnode{}",
        request.instance_id,
        request
            .problem_code
            .map(|code| format!(" (problem code {code})"))
            .unwrap_or_default()
    ));
    let context = usb_recovery::RecoveryLaunchContext {
        is_windows: fbuild_core::platform::host::is_windows(),
        is_ci: std::env::var_os("CI").is_some(),
        is_interactive: std::io::IsTerminal::is_terminal(&std::io::stdin()),
    };
    // One path on every host: `decide_recovery_launch` inside
    // `run_recovery_for_typed_request` refuses every launch off Windows, so
    // the launcher is only ever reached in an interactive Windows session.
    let outcome = {
        let request = request.clone();
        tokio::task::spawn_blocking(move || {
            usb_recovery::run_recovery_for_typed_request(
                policy,
                &request,
                context,
                &mut usb_recovery::WindowsUacLauncher,
            )
        })
        .await
        .map_err(|error| {
            fbuild_core::FbuildError::Other(format!("recovery helper task failed: {error}"))
        })??
    };
    match outcome {
        RecoveryRunOutcome::ManualGuidance => {
            if policy == fbuild_core::usb::UsbRecoveryPolicy::Default {
                output::diagnostic(
                    "rerun with --admin to attempt a scoped one-shot Windows PnP recovery (UAC), or physically re-enter BOOTSEL (hold BOOT, tap RESET) and retry",
                );
            } else {
                output::diagnostic("--no-admin: privileged recovery skipped by request");
            }
            Ok(resp)
        }
        RecoveryRunOutcome::RefuseNonInteractive => {
            output::diagnostic(
                "scoped PnP recovery needs an interactive Windows session; not elevating",
            );
            Ok(resp)
        }
        RecoveryRunOutcome::Cancelled => {
            output::diagnostic("UAC prompt was cancelled; no recovery was attempted");
            Ok(resp)
        }
        RecoveryRunOutcome::Completed(result) => {
            output::result(format!(
                "one-shot PnP recovery {}: {:?} on {} ({:?} -> {:?})",
                if result.success {
                    "succeeded"
                } else {
                    "failed"
                },
                result.operation,
                result
                    .validated_instance_id
                    .as_deref()
                    .unwrap_or("(unvalidated)"),
                result.before,
                result.after,
            ));
            if !result.success {
                output::diagnostic(format!(
                    "recovery helper reported {}; physical BOOTSEL replug remains the fallback",
                    result
                        .error_code
                        .as_deref()
                        .unwrap_or("an unspecified failure")
                ));
                return Ok(resp);
            }
            if !request.flash_completed {
                // The transfer never succeeded: one fresh deployment attempt
                // through freshly enumerated transports, never rebuilding and
                // never re-entering recovery (the retry runs with DenyAdmin).
                output::result("retrying the deployment once on freshly enumerated transports");
                let mut retry_req = req.clone();
                retry_req.usb_recovery_policy = fbuild_core::usb::UsbRecoveryPolicy::DenyAdmin;
                retry_req.skip_build = true;
                retry_req.clean_build = false;
                retry_req.clean_all = false;
                let retry = client.deploy(&retry_req).await?;
                let retry_streamed = operation_streams_include_message(&retry);
                print_operation_streams(&retry);
                if !retry_streamed {
                    output::result(&retry.message);
                }
                return Ok(retry);
            }
            // Flash already confirmed: never reflash for recovery. Rescan for
            // the freshly enumerated, health-eligible, openable endpoint.
            match reacquire_recovered_port(&request).await {
                Some(port) => {
                    output::result(format!(
                        "recovered runtime CDC endpoint {port} after PnP recovery"
                    ));
                    Ok(operational_after_recovery(resp))
                }
                None => {
                    output::diagnostic(
                        "no healthy runtime CDC endpoint appeared after recovery; physical BOOTSEL replug remains the fallback",
                    );
                    Ok(resp)
                }
            }
        }
    }
}

/// The daemon reports a flashed target that failed USB enumeration as a
/// non-success (FastLED/fbuild#1331). Once its runtime endpoint is back, the
/// already-confirmed flash is a successful deployment.
fn operational_after_recovery(mut resp: OperationResponse) -> OperationResponse {
    resp.success = true;
    resp.exit_code = 0;
    resp
}

/// Whether `port` is the board the recovery request was about.
///
/// A location-bound request names the descriptor-failure identity
/// (`VID_0000&PID_0002`), which no recovered board enumerates as. Its physical
/// port is then the only identity that survives (FastLED/fbuild#1331).
fn is_recovered_endpoint(
    request: &fbuild_core::usb::UsbRecoveryRequest,
    port: &fbuild_serial::ports::DetectedPort,
) -> bool {
    use fbuild_core::usb::normalize_physical_location;

    let serialport::SerialPortType::UsbPort(usb) = &port.info.port_type else {
        return false;
    };
    if request.descriptor_failure_at_location {
        let expected = request
            .expected_location_path
            .as_deref()
            .and_then(normalize_physical_location);
        return expected.is_some()
            && port
                .location_paths
                .iter()
                .any(|path| normalize_physical_location(path) == expected);
    }
    match request.expected_serial.as_deref() {
        Some(serial) => usb.serial_number.as_deref() == Some(serial),
        None => (usb.vid, usb.pid) == (request.expected_vid, request.expected_pid),
    }
}

/// Bounded post-recovery rescan (FastLED/fbuild#1152): fresh enumerations
/// only, health-eligible records only, and a bounded open probe before any
/// name is reported. Stale COM names and prior scan facts are never reused.
async fn reacquire_recovered_port(
    request: &fbuild_core::usb::UsbRecoveryRequest,
) -> Option<String> {
    const REACQUIRE_WINDOW: Duration = Duration::from_secs(10);
    const REACQUIRE_POLL: Duration = Duration::from_millis(500);
    let started = Instant::now();
    while started.elapsed() < REACQUIRE_WINDOW {
        let request = request.clone();
        let found = tokio::task::spawn_blocking(move || {
            let ports = fbuild_serial::ports::available_ports().ok()?;
            ports
                .into_iter()
                .filter(|port| !port.health.is_known_unhealthy())
                .filter(|port| is_recovered_endpoint(&request, port))
                .find_map(|port| {
                    serialport::new(&port.info.port_name, 115_200)
                        .timeout(Duration::from_millis(250))
                        .open()
                        .ok()
                        .map(|_| port.info.port_name)
                })
        })
        .await
        .ok()
        .flatten();
        if found.is_some() {
            return found;
        }
        tokio::time::sleep(REACQUIRE_POLL).await;
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub async fn run_test_emu(
    project_dir: String,
    environment: Option<String>,
    verbose: bool,
    timeout: Option<f64>,
    halt_on_error: Option<String>,
    halt_on_success: Option<String>,
    expect: Option<String>,
    no_timestamp: bool,
    emulator: Option<String>,
    shrink: fbuild_build::shrink::ShrinkMode,
    prebuilt_libs: fbuild_build::prebuilt::PrebuiltPolicy,
) -> fbuild_core::Result<()> {
    daemon_client::ensure_daemon_running().await?;
    let client = DaemonClient::new();
    daemon_client::warn_if_daemon_identity_mismatch(&client, &project_dir).await;

    let (caller_pid, caller_cwd) = daemon_client::caller_info();
    let pio_env = daemon_client::capture_pio_env_for_project(&project_dir);
    let req = TestEmuRequest {
        build_dir_override: daemon_client::capture_build_root(&project_dir),
        project_dir,
        environment,
        verbose,
        timeout,
        halt_on_error,
        halt_on_success,
        expect,
        emulator,
        show_timestamp: !no_timestamp,
        request_id: None,
        caller_pid,
        caller_cwd,
        pio_env,
        shrink: Some(shrink.as_str().to_string()),
        prebuilt_libs: Some(prebuilt_libs.as_str().to_string()),
    };

    let resp = client.test_emu(&req).await?;
    let message_is_streamed = operation_streams_include_message(&resp);
    print_operation_streams(&resp);
    if !message_is_streamed {
        output::result(&resp.message);
    }
    if !resp.success {
        // Guarantee a non-zero exit when the daemon reports failure. A
        // structured error response carries `exit_code`, but if the
        // daemon handler or an intermediate proxy returns 0 alongside
        // success=false (issue #130), we must still surface failure to
        // the shell rather than silently exiting 0.
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        let code = if resp.exit_code == 0 {
            1
        } else {
            resp.exit_code
        };
        std::process::exit(code);
    }
    Ok(())
}

pub fn print_operation_streams(resp: &OperationResponse) {
    if let Some(stdout) = resp
        .stdout
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        // result() always appends one '\n'; strip a trailing newline so we don't
        // double up. If there was no trailing newline, result() supplies the one
        // the caller would have added with println!().
        output::result(stdout.trim_end_matches('\n'));
    }
    if let Some(stderr) = resp
        .stderr
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        // This is final operation output returned by the daemon, not transient
        // progress. It must remain visible under the default tracing filter and
        // when the command exits non-zero.
        output::diagnostic(stderr.trim_end_matches('\n'));
    }
}

fn operation_streams_include_message(resp: &OperationResponse) -> bool {
    let message = resp.message.trim();
    !message.is_empty()
        && [resp.stdout.as_deref(), resp.stderr.as_deref()]
            .into_iter()
            .flatten()
            .any(|stream| stream.trim() == message)
}

fn select_monitor_port(
    requested: Option<String>,
    ports: &[fbuild_serial::ports::DetectedPort],
) -> fbuild_core::Result<String> {
    // The selection rules live in `fbuild_serial::port_selector` because
    // `fbuild debug` needs exactly the same answer (FastLED/fbuild#1144).
    fbuild_serial::port_selector::select_attached_port(requested.as_deref(), ports, "monitor")
}

struct MonitorSessionOptions {
    timeout: Option<f64>,
    halt_on_error: Option<String>,
    halt_on_success: Option<String>,
    expect: Option<String>,
    no_timestamp: bool,
    lease_id: Option<String>,
}

struct CompiledMonitorOptions {
    halt_error: Option<regex::Regex>,
    halt_success: Option<regex::Regex>,
    expect_re: Option<regex::Regex>,
    timeout: Option<Duration>,
    no_timestamp: bool,
    lease_id: Option<String>,
}

enum MonitorLineAction {
    Continue,
    HaltSuccess,
    HaltError(String),
}

fn compile_monitor_regex(
    flag: &str,
    pattern: Option<String>,
) -> fbuild_core::Result<Option<regex::Regex>> {
    pattern
        .map(|p| {
            regex::Regex::new(&p).map_err(|e| {
                fbuild_core::FbuildError::ConfigError(format!("invalid {flag} regex '{p}': {e}"))
            })
        })
        .transpose()
}

fn parse_monitor_timeout(timeout: Option<f64>) -> fbuild_core::Result<Option<Duration>> {
    let Some(secs) = timeout else {
        return Ok(None);
    };
    if !secs.is_finite() || secs < 0.0 {
        return Err(fbuild_core::FbuildError::ConfigError(format!(
            "invalid --timeout value {secs}: must be a finite non-negative number"
        )));
    }
    let duration = Duration::try_from_secs_f64(secs).map_err(|e| {
        fbuild_core::FbuildError::ConfigError(format!("invalid --timeout value {secs}: {e}"))
    })?;
    if Instant::now().checked_add(duration).is_none() {
        return Err(fbuild_core::FbuildError::ConfigError(format!(
            "invalid --timeout value {secs}: duration overflows clock"
        )));
    }
    Ok(Some(duration))
}

impl MonitorSessionOptions {
    fn compile(self) -> fbuild_core::Result<CompiledMonitorOptions> {
        Ok(CompiledMonitorOptions {
            halt_error: compile_monitor_regex("--halt-on-error", self.halt_on_error)?,
            halt_success: compile_monitor_regex("--halt-on-success", self.halt_on_success)?,
            expect_re: compile_monitor_regex("--expect", self.expect)?,
            timeout: parse_monitor_timeout(self.timeout)?,
            no_timestamp: self.no_timestamp,
            lease_id: self.lease_id,
        })
    }
}

/// Bound on the graceful close handshake that follows a monitor `Detach`.
const DETACH_CLOSE_TIMEOUT: Duration = Duration::from_millis(250);

/// Hard cap on frames drained at detach time, so a daemon that floods `Data`
/// events cannot keep the CLI spinning as it exits.
const DETACH_DRAIN_LIMIT: usize = 64;

/// Send `Detach` and close the monitor socket so the daemon cannot miss it.
///
/// A bare drop right after the `Detach` frame is a race (FastLED/fbuild#2511):
/// the daemon answers every `Attach` with `Attached`, so at detach time the
/// client usually still holds unread frames. Closing a TCP connection that has
/// unread data is a RESET, and a reset discards the `Detach` frame still sitting
/// in the peer's receive buffer - the daemon then leaks the attach. Drain what
/// is already buffered, then run a BOUNDED close handshake so the peer always
/// observes the detach before the socket dies.
async fn send_monitor_detach<S>(socket: &mut S)
where
    S: futures::Stream<Item = Result<Message, tungstenite::Error>> + SinkExt<Message> + Unpin,
{
    if let Ok(payload) = serde_json::to_string(&SerialClientMessage::Detach) {
        let _ = socket.send(Message::Text(payload.into())).await;
    }
    for _ in 0..DETACH_DRAIN_LIMIT {
        if !matches!(socket.next().now_or_never(), Some(Some(Ok(_)))) {
            break;
        }
    }
    // `SinkExt::close` sends the WebSocket Close frame and flushes it; the
    // inbound side is already drained above, so the teardown is a FIN and not a
    // RESET. Bounded because a dead daemon must not hang the CLI at exit.
    let _ = tokio::time::timeout(DETACH_CLOSE_TIMEOUT, futures::SinkExt::close(&mut *socket)).await;
}

fn handle_monitor_line(
    line: &str,
    started: Instant,
    options: &CompiledMonitorOptions,
    expect_found: &mut bool,
) -> MonitorLineAction {
    if !options.no_timestamp {
        let elapsed = started.elapsed().as_secs_f64();
        println!(
            "{:02}:{:05.2} {}",
            (elapsed / 60.0) as u64,
            elapsed % 60.0,
            line
        );
    } else {
        println!("{line}");
    }
    if options
        .expect_re
        .as_ref()
        .is_some_and(|re| re.is_match(line))
    {
        *expect_found = true;
    }
    if let Some(re) = options.halt_error.as_ref().filter(|re| re.is_match(line)) {
        return MonitorLineAction::HaltError(format!(
            "halt-on-error pattern '{}' matched line: {line}",
            re.as_str()
        ));
    }
    if options
        .halt_success
        .as_ref()
        .is_some_and(|re| re.is_match(line))
    {
        return MonitorLineAction::HaltSuccess;
    }
    MonitorLineAction::Continue
}

#[allow(clippy::too_many_arguments)]
pub async fn run_monitor(
    project_dir: String,
    environment: Option<String>,
    port: Option<String>,
    baud_rate: Option<u32>,
    timeout: Option<f64>,
    halt_on_error: Option<String>,
    halt_on_success: Option<String>,
    expect: Option<String>,
    no_timestamp: bool,
    lease_id: Option<String>,
) -> fbuild_core::Result<()> {
    let compiled = MonitorSessionOptions {
        timeout,
        halt_on_error,
        halt_on_success,
        expect,
        no_timestamp,
        lease_id,
    }
    .compile()?;
    // Linux: make attached boards openable without root (FastLED/fbuild#1621).
    super::udev_install::ensure_device_access();
    let port = fbuild_serial::port_selector::resolve_port_arg(port)?;
    daemon_client::ensure_daemon_running().await?;
    let client = DaemonClient::new();
    daemon_client::warn_if_daemon_identity_mismatch(&client, &project_dir).await;

    let _ = (project_dir, environment);
    let ports = fbuild_serial::ports::available_ports().map_err(|e| {
        fbuild_core::FbuildError::SerialError(format!("failed to enumerate serial ports: {e}"))
    })?;
    let port = select_monitor_port(port, &ports)?;
    let baud_rate = baud_rate.unwrap_or(115200);
    run_monitor_session_compiled(
        &client.websocket_url("/ws/serial-monitor"),
        port,
        baud_rate,
        compiled,
    )
    .await
}

#[cfg(test)]
async fn run_monitor_session(
    ws_url: &str,
    port: String,
    baud_rate: u32,
    options: MonitorSessionOptions,
) -> fbuild_core::Result<()> {
    let compiled = options.compile()?;
    run_monitor_session_compiled(ws_url, port, baud_rate, compiled).await
}

async fn run_monitor_session_compiled(
    ws_url: &str,
    port: String,
    baud_rate: u32,
    options: CompiledMonitorOptions,
) -> fbuild_core::Result<()> {
    let client_id = format!("fbuild-monitor-{}", std::process::id());
    let (mut socket, _) = connect_async(ws_url).await.map_err(|e| {
        fbuild_core::FbuildError::DaemonError(format!("monitor connection failed: {e}"))
    })?;
    let attach = SerialClientMessage::Attach {
        client_id,
        port,
        baud_rate,
        open_if_needed: true,
        pre_acquire_writer: false,
        client_metadata: None,
        lease_id: options.lease_id.clone(),
    };
    socket
        .send(Message::Text(
            serde_json::to_string(&attach)
                .map_err(|e| {
                    fbuild_core::FbuildError::DaemonError(format!("monitor attach failed: {e}"))
                })?
                .into(),
        ))
        .await
        .map_err(|e| {
            fbuild_core::FbuildError::DaemonError(format!("monitor attach failed: {e}"))
        })?;

    let started = Instant::now();
    let deadline = options
        .timeout
        .map(|dur| {
            started.checked_add(dur).ok_or_else(|| {
                fbuild_core::FbuildError::ConfigError(format!(
                    "invalid --timeout value: duration {dur:?} overflows clock"
                ))
            })
        })
        .transpose()?;
    let mut expect_found = false;
    loop {
        let next = async { socket.next().await };
        let message = tokio::select! {
            message = next => message,
            _ = tokio::signal::ctrl_c() => break,
            _ = async {
                if let Some(deadline) = deadline {
                    tokio::time::sleep_until(deadline.into()).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => break,
        };
        let Some(Ok(Message::Text(text))) = message else {
            break;
        };
        let event: SerialServerMessage = serde_json::from_str(&text).map_err(|e| {
            fbuild_core::FbuildError::DaemonError(format!("invalid monitor event: {e}"))
        })?;
        match event {
            SerialServerMessage::Attached {
                success: false,
                message,
                ..
            }
            | SerialServerMessage::Error { message } => {
                return Err(fbuild_core::FbuildError::SerialError(message));
            }
            SerialServerMessage::Attached { success: true, .. } => {}
            SerialServerMessage::Data { lines, .. } => {
                for line in lines {
                    match handle_monitor_line(&line, started, &options, &mut expect_found) {
                        MonitorLineAction::Continue => {}
                        MonitorLineAction::HaltSuccess => {
                            send_monitor_detach(&mut socket).await;
                            return Ok(());
                        }
                        MonitorLineAction::HaltError(reason) => {
                            send_monitor_detach(&mut socket).await;
                            return Err(fbuild_core::FbuildError::SerialError(reason));
                        }
                    }
                }
            }
            SerialServerMessage::PortDisconnected { message, .. }
            | SerialServerMessage::PortRebindFailed { message, .. } => {
                return Err(fbuild_core::FbuildError::SerialError(message));
            }
            _ => {}
        }
    }
    send_monitor_detach(&mut socket).await;
    if options.expect_re.is_some() && !expect_found {
        return Err(fbuild_core::FbuildError::SerialError(
            "monitor timeout reached before --expect matched".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "deploy_monitor_tests.rs"]
mod monitor_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn detected_port(
        name: &str,
        health: fbuild_serial::ports::PortHealth,
    ) -> fbuild_serial::ports::DetectedPort {
        fbuild_serial::ports::DetectedPort {
            info: serialport::SerialPortInfo {
                port_name: name.to_string(),
                port_type: serialport::SerialPortType::Unknown,
            },
            health,
            instance_id: None,
            parent_instance_id: None,
            ancestor_instance_ids: Vec::new(),
            location_paths: Vec::new(),
        }
    }

    fn response(message: &str, stdout: Option<&str>, stderr: Option<&str>) -> OperationResponse {
        OperationResponse {
            usb_recovery: None,
            success: false,
            request_id: "request-1".to_string(),
            message: message.to_string(),
            exit_code: 1,
            output_file: None,
            output_dir: None,
            launch_url: None,
            stdout: stdout.map(str::to_string),
            stderr: stderr.map(str::to_string),
        }
    }

    fn usb_port_at(vid: u16, pid: u16, location: &str) -> fbuild_serial::ports::DetectedPort {
        let mut port = detected_port("COM18", fbuild_serial::ports::PortHealth::HealthyPresent);
        port.info.port_type = serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
            vid,
            pid,
            serial_number: Some("2DCB876B587EA334".to_string()),
            manufacturer: None,
            product: None,
            interface: None,
        });
        port.location_paths = vec![location.to_string()];
        port
    }

    fn recovery_request() -> fbuild_core::usb::UsbRecoveryRequest {
        fbuild_core::usb::UsbRecoveryRequest {
            operation_id: "deploy-1331".to_string(),
            instance_id: "USB\\VID_0000&PID_0002\\6&3AF0F9CE&0&14".to_string(),
            expected_class: "USB".to_string(),
            parent_instance_id: Some("USB\\ROOT_HUB30\\5&23F8E3F5&0&0".to_string()),
            expected_vid: 0,
            expected_pid: 2,
            expected_serial: None,
            descriptor_failure_at_location: true,
            expected_location_path: Some("PCIROOT(0)#PCI(1400)#USBROOT(0)#USB(14)".to_string()),
            problem_code: Some(43),
            flash_completed: true,
        }
    }

    /// The recovered board never enumerates as the failure identity the
    /// request names, so its physical port has to identify it (#1331).
    #[test]
    fn a_descriptor_failure_is_reacquired_at_its_physical_port() {
        let request = recovery_request();
        let here = "PCIROOT(0)#PCI(1400)#USBROOT(0)#USB(14)#USBMI(0)";
        let elsewhere = "PCIROOT(0)#PCI(1400)#USBROOT(0)#USB(3)#USBMI(0)";
        assert!(is_recovered_endpoint(
            &request,
            &usb_port_at(0x2E8A, 0xF00F, here)
        ));
        assert!(!is_recovered_endpoint(
            &request,
            &usb_port_at(0x2E8A, 0xF00F, elsewhere)
        ));
        let unlocated = fbuild_core::usb::UsbRecoveryRequest {
            expected_location_path: None,
            ..request
        };
        assert!(!is_recovered_endpoint(
            &unlocated,
            &usb_port_at(0x2E8A, 0xF00F, "not-a-location")
        ));
    }

    #[test]
    fn a_recovered_endpoint_makes_the_flashed_deploy_succeed() {
        let mut flashed = response(
            "firmware flashed, but the device is not operational",
            None,
            None,
        );
        flashed.exit_code = 3;
        let recovered = operational_after_recovery(flashed);
        assert!(recovered.success);
        assert_eq!(recovered.exit_code, 0);
    }

    #[test]
    fn identical_streamed_error_suppresses_duplicate_result_message() {
        let resp = response(
            "deploy error: transport failed",
            None,
            Some("deploy error: transport failed\n"),
        );
        assert!(operation_streams_include_message(&resp));
    }

    #[test]
    fn distinct_result_message_is_not_suppressed() {
        let resp = response("deploy failed", None, Some("transport detail"));
        assert!(!operation_streams_include_message(&resp));
    }

    #[test]
    fn monitor_selection_never_chooses_a_known_unhealthy_endpoint() {
        let ports = vec![detected_port(
            "COM12",
            fbuild_serial::ports::PortHealth::Phantom {
                problem_code: Some(45),
                status: Some(0),
            },
        )];

        let auto_error = select_monitor_port(None, &ports).unwrap_err().to_string();
        assert!(auto_error.contains("no selectable serial ports"));
        let explicit_error = select_monitor_port(Some("COM12".to_string()), &ports)
            .unwrap_err()
            .to_string();
        assert!(explicit_error.contains("endpoint health is phantom"));
    }
}
