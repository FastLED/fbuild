//! Isolated subprocess worker for native `espflash` verify/write operations
//! (FastLED/fbuild#2709).
//!
//! `espflash` drives a synchronous `serialport::TTYPort` and calls
//! `Write::flush()` (`tcdrain(fd)` on Unix) during connect/sync/transfer. On a
//! stalled USB-Serial-JTAG / CDC-ACM port whose RX FIFO is not draining,
//! `tcdrain(fd)` blocks unboundedly in the kernel, ignoring `serialport`'s
//! timeout. Running `espflash` in-process on `spawn_blocking` therefore leaks
//! both the thread and the exclusively-locked serial FD inside `fbuild-daemon`
//! until the daemon exits or the USB cable is unplugged.
//!
//! Mirroring `fbuild_core::platform::process::enable_spawn_helper` (#2209), a
//! daemon binary that wires [`run_native_worker_if_requested`] at startup calls
//! [`enable_native_worker`]. Native verify/write then executes in a short-lived
//! self-spawned child (`current_exe --__fbuild-espflash-worker`) bounded by
//! [`fbuild_core::subprocess::run_command_with_stdin`]. Startup costs ~3-5 ms
//! (before tokio / heap profiler / clap), and on timeout the OS immediately
//! kills the child and closes the serial FD (cancelling in-flight `cdc_acm`
//! URBs and releasing `TIOCEXCL`/`flock` in <1 ms).

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use fbuild_core::subprocess::run_command_with_stdin;
use fbuild_core::{FbuildError, Result};

use crate::esp32::{FlashRegion, RegionVerifyResult, VerifyOutcome};
use crate::{DeployOutcome, DeploymentResult};

use super::types::{NativeVerifyRegion, NativeWriteRegion};
use super::verify::try_verify_deployment_native;
use super::write::try_write_deployment_native;

/// Internal CLI flag that activates the one-shot espflash worker before daemon
/// startup initializes the heap profiler, tokio runtime, or HTTP server.
pub(crate) const WORKER_ARG: &str = "--__fbuild-espflash-worker";

/// Unique stdout line prefix framing the JSON [`WorkerResponse`]. Keeps parsing
/// resilient even if `espflash` prints human-readable lines to stdout.
pub(super) const RESULT_SENTINEL: &str = "__FBUILD_ESPFLASH_WORKER_RESULT__:";

static WORKER_ENABLED: AtomicBool = AtomicBool::new(false);

/// Declare that this executable handles [`WORKER_ARG`] at startup via
/// [`run_native_worker_if_requested`], so native espflash operations run in a
/// killable child process instead of an uncancellable daemon thread.
pub fn enable_native_worker() {
    WORKER_ENABLED.store(true, Ordering::Release);
}

/// Whether this process has opted into isolated espflash worker execution.
pub(crate) fn is_native_worker_enabled() -> bool {
    WORKER_ENABLED.load(Ordering::Acquire)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum WireFlashRegion {
    Bootloader,
    Partitions,
    Firmware,
}

impl From<FlashRegion> for WireFlashRegion {
    fn from(r: FlashRegion) -> Self {
        match r {
            FlashRegion::Bootloader => Self::Bootloader,
            FlashRegion::Partitions => Self::Partitions,
            FlashRegion::Firmware => Self::Firmware,
        }
    }
}

impl From<WireFlashRegion> for FlashRegion {
    fn from(r: WireFlashRegion) -> Self {
        match r {
            WireFlashRegion::Bootloader => Self::Bootloader,
            WireFlashRegion::Partitions => Self::Partitions,
            WireFlashRegion::Firmware => Self::Firmware,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WireRegionSpec {
    pub region: WireFlashRegion,
    pub offset: u32,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WireRegionVerifyResult {
    pub region: WireFlashRegion,
    pub matched: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum WireVerifyOutcome {
    Match {
        stdout: String,
        stderr: String,
    },
    Mismatch {
        stdout: String,
        stderr: String,
        regions: Vec<WireRegionVerifyResult>,
    },
}

impl From<VerifyOutcome> for WireVerifyOutcome {
    fn from(outcome: VerifyOutcome) -> Self {
        match outcome {
            VerifyOutcome::Match { stdout, stderr } => Self::Match { stdout, stderr },
            VerifyOutcome::Mismatch {
                stdout,
                stderr,
                regions,
            } => Self::Mismatch {
                stdout,
                stderr,
                regions: regions
                    .into_iter()
                    .map(|r| WireRegionVerifyResult {
                        region: r.region.into(),
                        matched: r.matched,
                    })
                    .collect(),
            },
        }
    }
}

impl From<WireVerifyOutcome> for VerifyOutcome {
    fn from(outcome: WireVerifyOutcome) -> Self {
        match outcome {
            WireVerifyOutcome::Match { stdout, stderr } => Self::Match { stdout, stderr },
            WireVerifyOutcome::Mismatch {
                stdout,
                stderr,
                regions,
            } => Self::Mismatch {
                stdout,
                stderr,
                regions: regions
                    .into_iter()
                    .map(|r| RegionVerifyResult {
                        region: r.region.into(),
                        matched: r.matched,
                    })
                    .collect(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum WireDeployOutcome {
    FullFlash,
    RamLoad,
    VerifySkip,
    SelectiveFlash { regions: Vec<WireFlashRegion> },
}

impl From<DeployOutcome> for WireDeployOutcome {
    fn from(outcome: DeployOutcome) -> Self {
        match outcome {
            DeployOutcome::FullFlash => Self::FullFlash,
            DeployOutcome::RamLoad => Self::RamLoad,
            DeployOutcome::VerifySkip => Self::VerifySkip,
            DeployOutcome::SelectiveFlash { regions } => Self::SelectiveFlash {
                regions: regions.into_iter().map(Into::into).collect(),
            },
        }
    }
}

impl From<WireDeployOutcome> for DeployOutcome {
    fn from(outcome: WireDeployOutcome) -> Self {
        match outcome {
            WireDeployOutcome::FullFlash => Self::FullFlash,
            WireDeployOutcome::RamLoad => Self::RamLoad,
            WireDeployOutcome::VerifySkip => Self::VerifySkip,
            WireDeployOutcome::SelectiveFlash { regions } => Self::SelectiveFlash {
                regions: regions.into_iter().map(Into::into).collect(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WireDeploymentResult {
    pub success: bool,
    pub message: String,
    pub port: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub outcome: WireDeployOutcome,
}

impl From<DeploymentResult> for WireDeploymentResult {
    fn from(r: DeploymentResult) -> Self {
        Self {
            success: r.success,
            message: r.message,
            port: r.port,
            stdout: r.stdout,
            stderr: r.stderr,
            outcome: r.outcome.into(),
        }
    }
}

impl From<WireDeploymentResult> for DeploymentResult {
    fn from(r: WireDeploymentResult) -> Self {
        Self {
            success: r.success,
            message: r.message,
            port: r.port,
            stdout: r.stdout,
            stderr: r.stderr,
            outcome: r.outcome.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum WorkerRequest {
    Verify {
        chip_name: String,
        port: String,
        baud: u32,
        before_reset: String,
        after_reset: String,
        regions: Vec<WireRegionSpec>,
        bootloader_offset: u32,
        partitions_offset: u32,
        firmware_offset: u32,
    },
    Write {
        chip_name: String,
        port: String,
        baud: u32,
        before_reset: String,
        after_reset: String,
        regions: Vec<WireRegionSpec>,
        selective: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum WorkerResponse {
    Verify(WireVerifyOutcome),
    Write(WireDeploymentResult),
    Error(String),
}

pub(super) fn encode_worker_response(response: &WorkerResponse) -> Result<String> {
    let json = serde_json::to_string(response).map_err(|e| {
        FbuildError::DeployFailed(format!("espflash worker: serialize response: {e}"))
    })?;
    Ok(format!("\n{RESULT_SENTINEL}{json}\n"))
}

pub(super) fn parse_worker_response(stdout: &str) -> Result<WorkerResponse> {
    let payload = stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(RESULT_SENTINEL))
        .ok_or_else(|| {
            FbuildError::DeployFailed(
                "espflash worker exited without emitting a result frame".to_string(),
            )
        })?;
    serde_json::from_str(payload).map_err(|e| {
        FbuildError::DeployFailed(format!("espflash worker: malformed result frame: {e}"))
    })
}

/// If this process was started as the internal espflash worker
/// (`argv[1] == WORKER_ARG`), execute the JSON request from stdin, write the
/// framed JSON response to stdout, and return `Some(exit_code)`.
///
/// Must be called early in `main` / `entry::run` before the tokio runtime or
/// daemon subsystems initialize.
pub fn run_native_worker_if_requested() -> Option<i32> {
    let first_arg = std::env::args_os().nth(1)?;
    if first_arg != WORKER_ARG {
        return None;
    }
    Some(run_worker_stdio())
}

fn run_worker_stdio() -> i32 {
    let mut input = Vec::new();
    let response = match std::io::stdin().read_to_end(&mut input) {
        Ok(_) => match serde_json::from_slice::<WorkerRequest>(&input) {
            Ok(req) => execute_request(req),
            Err(e) => WorkerResponse::Error(format!("espflash worker: invalid request JSON: {e}")),
        },
        Err(e) => WorkerResponse::Error(format!("espflash worker: failed to read stdin: {e}")),
    };
    let ok = !matches!(response, WorkerResponse::Error(_));
    if let Ok(frame) = encode_worker_response(&response) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(frame.as_bytes());
        let _ = out.flush();
    }
    if ok { 0 } else { 1 }
}

fn execute_request(req: WorkerRequest) -> WorkerResponse {
    match req {
        WorkerRequest::Verify {
            chip_name,
            port,
            baud,
            before_reset,
            after_reset,
            regions,
            bootloader_offset,
            partitions_offset,
            firmware_offset,
        } => {
            let native_regions: Vec<NativeVerifyRegion> = regions
                .into_iter()
                .map(|r| NativeVerifyRegion::from_wire(r.region.into(), r.offset, r.path))
                .collect();
            match try_verify_deployment_native(
                &chip_name,
                &port,
                baud,
                &before_reset,
                &after_reset,
                &native_regions,
                bootloader_offset,
                partitions_offset,
                firmware_offset,
            ) {
                Ok(outcome) => WorkerResponse::Verify(outcome.into()),
                Err(e) => WorkerResponse::Error(e.to_string()),
            }
        }
        WorkerRequest::Write {
            chip_name,
            port,
            baud,
            before_reset,
            after_reset,
            regions,
            selective,
        } => {
            let native_regions: Vec<NativeWriteRegion> = regions
                .into_iter()
                .map(|r| NativeWriteRegion::from_wire(r.region.into(), r.offset, r.path))
                .collect();
            match try_write_deployment_native(
                &chip_name,
                &port,
                baud,
                &before_reset,
                &after_reset,
                &native_regions,
                selective,
            ) {
                Ok(result) => WorkerResponse::Write(result.into()),
                Err(e) => WorkerResponse::Error(e.to_string()),
            }
        }
    }
}

pub(super) async fn invoke_worker_with_exe(
    exe: &str,
    what: &str,
    port: &str,
    budget: Duration,
    request: &WorkerRequest,
) -> Result<WorkerResponse> {
    let payload = serde_json::to_vec(request)
        .map_err(|e| FbuildError::DeployFailed(format!("{what}: serialize worker request: {e}")))?;
    let output = match run_command_with_stdin(
        &[exe, WORKER_ARG],
        &payload,
        None,
        None,
        Some(budget),
    )
    .await
    {
        Ok(out) => out,
        Err(FbuildError::Timeout(_)) => {
            return Err(FbuildError::DeployFailed(format!(
                "{what} timed out after {}s on {port} (worker terminated; port released)",
                budget.as_secs()
            )));
        }
        Err(e) => return Err(e),
    };
    if !output.stderr.trim().is_empty() {
        tracing::debug!(port, what, stderr = %output.stderr.trim(), "espflash worker stderr");
    }
    parse_worker_response(&output.stdout)
}

fn current_exe_str(what: &str) -> Result<String> {
    let exe = fbuild_core::platform::executable::current_image()
        .map_err(|e| FbuildError::DeployFailed(format!("{what}: resolve current_image: {e}")))?;
    Ok(exe.as_path().to_string_lossy().into_owned())
}

/// Run native `verify-flash` inside a bounded, killable worker subprocess.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_verify_in_worker(
    chip_name: &str,
    port: &str,
    baud: u32,
    before_reset: &str,
    after_reset: &str,
    regions: &[NativeVerifyRegion],
    bootloader_offset: u32,
    partitions_offset: u32,
    firmware_offset: u32,
    budget: Duration,
) -> Result<VerifyOutcome> {
    let exe = current_exe_str("native verify")?;
    let request = WorkerRequest::Verify {
        chip_name: chip_name.to_string(),
        port: port.to_string(),
        baud,
        before_reset: before_reset.to_string(),
        after_reset: after_reset.to_string(),
        regions: regions
            .iter()
            .map(|r| WireRegionSpec {
                region: r.region.into(),
                offset: r.offset,
                path: r.path.to_string_lossy().into_owned(),
            })
            .collect(),
        bootloader_offset,
        partitions_offset,
        firmware_offset,
    };
    match invoke_worker_with_exe(&exe, "native verify", port, budget, &request).await? {
        WorkerResponse::Verify(outcome) => Ok(outcome.into()),
        WorkerResponse::Error(msg) => Err(FbuildError::DeployFailed(msg)),
        WorkerResponse::Write(_) => Err(FbuildError::DeployFailed(
            "native verify: espflash worker returned unexpected write response".to_string(),
        )),
    }
}

/// Run native `write-flash` inside a bounded, killable worker subprocess.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_write_in_worker(
    what: &str,
    chip_name: &str,
    port: &str,
    baud: u32,
    before_reset: &str,
    after_reset: &str,
    regions: &[NativeWriteRegion],
    selective: bool,
    budget: Duration,
) -> Result<DeploymentResult> {
    let exe = current_exe_str(what)?;
    let request = WorkerRequest::Write {
        chip_name: chip_name.to_string(),
        port: port.to_string(),
        baud,
        before_reset: before_reset.to_string(),
        after_reset: after_reset.to_string(),
        regions: regions
            .iter()
            .map(|r| WireRegionSpec {
                region: r.region.into(),
                offset: r.offset,
                path: r.path.to_string_lossy().into_owned(),
            })
            .collect(),
        selective,
    };
    match invoke_worker_with_exe(&exe, what, port, budget, &request).await? {
        WorkerResponse::Write(result) => Ok(result.into()),
        WorkerResponse::Error(msg) => Err(FbuildError::DeployFailed(msg)),
        WorkerResponse::Verify(_) => Err(FbuildError::DeployFailed(format!(
            "{what}: espflash worker returned unexpected verify response"
        ))),
    }
}
