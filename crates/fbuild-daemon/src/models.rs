//! Request/response JSON types matching the Python daemon's API contract.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::device_manager::{LeaseOwner, LeaseOwnerClaim};
pub use crate::lock_models::{
    ClearLocksRequest, ClearLocksResponse, LockStatusResponse, PendingSerialAttachLockInfo,
    PortLockInfo, ProjectLockInfo, SerialClientLockInfo,
};

/// POST /api/build
#[derive(Debug, Deserialize)]
pub struct BuildRequest {
    pub project_dir: String,
    pub environment: Option<String>,
    #[serde(default, alias = "clean")]
    pub clean_build: bool,
    /// Remove matching reusable framework caches as well as project output.
    #[serde(default)]
    pub clean_all: bool,
    /// Remove outputs/cache entries without compiling or linking.
    #[serde(default)]
    pub clean_only: bool,
    #[serde(default)]
    pub verbose: bool,
    pub jobs: Option<usize>,
    pub profile: Option<String>,
    #[serde(default)]
    pub generate_compiledb: bool,
    /// Skip compilation/linking and only generate `compile_commands.json`.
    #[serde(default)]
    pub compiledb_only: bool,
    pub request_id: Option<String>,
    /// PID of the CLI client that sent this request (audit/tracking).
    pub caller_pid: Option<u32>,
    /// Working directory of the CLI client (audit/tracking).
    pub caller_cwd: Option<String>,
    /// When true, return a streaming NDJSON response instead of a single JSON object.
    #[serde(default)]
    pub stream: bool,
    /// When true, run symbol-level memory analysis after linking.
    #[serde(default)]
    pub symbol_analysis: bool,
    /// Optional path to write the symbol analysis report to.
    pub symbol_analysis_path: Option<String>,
    /// Disable elapsed-time prefix on build output lines.
    #[serde(default)]
    pub no_timestamp: bool,
    /// Override for PLATFORMIO_SRC_DIR — the source directory to compile.
    /// Forwarded from the CLI caller's environment since the daemon process
    /// does not inherit the caller's env vars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_dir: Option<String>,
    /// The CLI caller's PATH, forwarded so daemon-side bare-name tool
    /// spawns resolve against the caller's environment (FastLED/fbuild#1219).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_path: Option<String>,
    /// Export a tooling-friendly artifact bundle to this directory after build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    /// Snapshot of `PLATFORMIO_*` env vars from the CLI caller's environment.
    ///
    /// The daemon does not inherit caller env vars, so the CLI forwards them
    /// here per request. Consumed by `fbuild-config::PioEnvOverrides`.
    #[serde(default)]
    pub pio_env: BTreeMap<String, String>,
    /// Optional explicit build-dir root override. Takes precedence over
    /// `FBUILD_BUILD_DIR` and the default `<project>/.fbuild/build`.
    /// `<env>/<profile>` is still appended (unless `flatten_env` is set).
    /// See FastLED/fbuild#432.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_dir_override: Option<String>,
    /// When true, drop the `<env>` segment of the build-dir path.
    /// Useful when the project directory is already named after the env
    /// (e.g. FastLED's `.build/pio/<board>/`). The auto-collapse rule
    /// in [`fbuild_paths::BuildLayout`] does this automatically when the
    /// project basename equals the env name; this flag lets callers force
    /// the same behavior in other shapes.
    #[serde(default)]
    pub flatten_env: bool,
    /// When true, append `-Wl,--noinhibit-exec` to the linker command and
    /// treat post-link "failure" as success when `firmware.elf` was emitted
    /// (so over-budget builds can still be bloat-analyzed).
    /// See FastLED/fbuild#594.
    #[serde(default)]
    pub bloat_analysis: bool,
    /// Resolved `--shrink` mode (`auto`/`off`/`safe`/`aggressive`/`printf`).
    /// Forwarded because the daemon does not inherit the caller's flags.
    /// See FastLED/fbuild#1459.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shrink: Option<String>,
    /// Resolved prebuilt-artifact policy (`disabled`/`libs`/`core`), forwarded
    /// because the daemon does not inherit the caller's flags or environment
    /// (FastLED/fbuild#2196, decision 1). Absent = `libs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prebuilt_libs: Option<String>,
}

/// POST /api/deploy
#[derive(Debug, Serialize, Deserialize)]
pub struct DeployRequest {
    pub project_dir: String,
    pub environment: Option<String>,
    pub port: Option<String>,
    /// Exclusive device-lease id this workflow holds. A deploy that omits it
    /// is refused when another client has leased the resolved port
    /// (FastLED/fbuild#1864).
    #[serde(default)]
    pub lease_id: Option<String>,
    /// Opt-in bounded wait (milliseconds) for a foreign exclusive lease to be
    /// released. `0` (default) keeps fail-fast admission; a queued deploy never
    /// preempts, resets or opens the holder's port (FastLED/fbuild#1864).
    #[serde(default)]
    pub lease_wait_ms: u64,
    /// Explicit deploy protocol, currently `isp` or `wlink` for CH32V.
    #[serde(default)]
    pub protocol: Option<String>,
    /// RP2040 deploy transport, `picotool` (default), `uf2` or `swd`.
    /// The USB transports retry over `swd` when they fail and a debug probe
    /// is attached (FastLED/fbuild#1423).
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub monitor_after: bool,
    #[serde(default)]
    pub skip_build: bool,
    #[serde(default, alias = "clean")]
    pub clean_build: bool,
    /// Remove matching reusable framework caches as well as project output.
    #[serde(default)]
    pub clean_all: bool,
    #[serde(default)]
    pub verbose: bool,
    pub monitor_timeout: Option<f64>,
    pub monitor_halt_on_error: Option<String>,
    pub monitor_halt_on_success: Option<String>,
    pub monitor_expect: Option<String>,
    #[serde(default = "default_true")]
    pub monitor_show_timestamp: bool,
    /// Override the board's default upload baud rate for flashing.
    pub baud_rate: Option<u32>,
    /// Force LPC deploys through lpc21isp instead of the probe-rs SWD fast path.
    #[serde(default)]
    pub no_probe_rs: bool,
    /// Skip the declared-vs-detected flash-size preflight (`esptool flash-id`)
    /// before an ESP32 write. The documented
    /// `FBUILD_SKIP_FLASH_SIZE_PREFLIGHT` env hatch is inert through a live
    /// daemon, which does not inherit the requesting CLI's environment, so the
    /// client forwards the decision explicitly (FastLED/fbuild#2279).
    /// `#[serde(default)]` keeps an older client on the preflight.
    #[serde(default)]
    pub skip_flash_size_preflight: bool,
    /// Deploy destination: "device", "emu", or "emulator".
    pub to: Option<String>,
    /// Emulator backend when deploying to `emu`/`emulator`.
    pub emulator: Option<String>,
    /// Legacy deploy target alias: "device" (default), "qemu", or "avr8js".
    pub target: Option<String>,
    #[serde(default)]
    pub qemu: bool,
    #[serde(default = "default_qemu_timeout")]
    pub qemu_timeout: u32,
    pub request_id: Option<String>,
    pub caller_pid: Option<u32>,
    pub caller_cwd: Option<String>,
    /// Override for PLATFORMIO_SRC_DIR — the source directory to compile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_dir: Option<String>,
    /// The CLI caller's PATH, forwarded so deploy-time bare-name tool
    /// spawns (esptool, avrdude, ...) resolve against the caller's
    /// environment (FastLED/fbuild#1234).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_path: Option<String>,
    /// Export a tooling-friendly artifact bundle to this directory after build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    /// Snapshot of `PLATFORMIO_*` env vars from the CLI caller's environment.
    #[serde(default)]
    pub pio_env: BTreeMap<String, String>,
    /// Optional explicit build-dir root override (see [`BuildRequest::build_dir_override`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_dir_override: Option<String>,
    /// Drop the `<env>` segment of the build-dir path (see [`BuildRequest::flatten_env`]).
    #[serde(default)]
    pub flatten_env: bool,
    /// User permission for the CLI-side one-shot USB recovery helper. The
    /// daemon remains unprivileged and merely carries this typed policy.
    #[serde(default)]
    pub usb_recovery_policy: fbuild_core::usb::UsbRecoveryPolicy,
    /// Resolved `--shrink` mode (`auto`/`off`/`safe`/`aggressive`/`printf`).
    /// Forwarded because the daemon does not inherit the caller's flags.
    /// See FastLED/fbuild#1459, #2326.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shrink: Option<String>,
    /// Resolved prebuilt-artifact policy (`disabled`/`libs`/`core`), forwarded
    /// because the daemon does not inherit the caller's flags or environment
    /// (FastLED/fbuild#2196, #2326). Absent = `libs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prebuilt_libs: Option<String>,
}

fn default_qemu_timeout() -> u32 {
    30
}

/// POST /api/monitor
#[derive(Debug, Deserialize)]
pub struct MonitorRequest {
    pub project_dir: String,
    pub environment: Option<String>,
    pub port: Option<String>,
    pub baud_rate: Option<u32>,
    pub halt_on_error: Option<String>,
    pub halt_on_success: Option<String>,
    pub expect: Option<String>,
    pub timeout: Option<f64>,
    #[serde(default = "default_true")]
    pub show_timestamp: bool,
    pub request_id: Option<String>,
    pub caller_pid: Option<u32>,
    pub caller_cwd: Option<String>,
    /// Attempt one ESP DTR/RTS hard-reset when ROM download-mode is
    /// detected mid-monitor, instead of fast-failing with the diagnostic.
    /// Default `false` preserves the pre-#577 behaviour. See
    /// FastLED/fbuild#532.
    #[serde(default)]
    pub auto_recover_from_download_mode: bool,
    /// Exclusive device-lease id the caller holds. Opening the port can reset
    /// the board, so a monitor without it is refused on a leased port.
    #[serde(default)]
    pub lease_id: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Generic operation response.
#[derive(Debug, Serialize)]
pub struct OperationResponse {
    pub success: bool,
    pub request_id: String,
    pub message: String,
    pub exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_url: Option<String>,
    /// Captured stdout from the deploy/build tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    /// Captured stderr from the deploy/build tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    /// Typed exact-device USB recovery request (FastLED/fbuild#1152).
    ///
    /// Present only when a deploy detected that its exact target is a
    /// known-unhealthy Windows devnode that the scoped one-shot elevated
    /// helper could recover. Diagnostic data for the CLI's `--admin` policy
    /// decision — never an instruction the daemon acts on itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_recovery: Option<fbuild_core::usb::UsbRecoveryRequest>,
}

impl OperationResponse {
    pub fn ok(request_id: String, message: String) -> Self {
        Self {
            success: true,
            request_id,
            message,
            exit_code: 0,
            output_file: None,
            output_dir: None,
            launch_url: None,
            stdout: None,
            stderr: None,
            usb_recovery: None,
        }
    }

    pub fn fail(request_id: String, message: String) -> Self {
        Self {
            success: false,
            request_id,
            message,
            exit_code: 1,
            output_file: None,
            output_dir: None,
            launch_url: None,
            stdout: None,
            stderr: None,
            usb_recovery: None,
        }
    }
}

/// GET /health
#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub uptime_seconds: f64,
    pub version: String,
    /// Compile-time build id (`<commit>[-dirty]`); absent on daemons that
    /// predate FastLED/fbuild#1742.
    pub build_id: String,
    pub pid: u32,
    pub source_mtime: f64,
    /// Path of the running daemon binary; lets a restarting CLI name the image
    /// behind `source_mtime` (FastLED/fbuild#1476).
    pub source_exe: String,
    /// Whether the running-process broker launched this daemon.
    pub launched_by_broker: bool,
}

/// GET /api/daemon/image-hash, requested only after an mtime mismatch.
#[derive(Debug, Serialize)]
pub struct ImageHashResponse {
    pub pid: u32,
    pub blake3: String,
}

/// GET /api/daemon/info
#[derive(Debug, Serialize)]
pub struct DaemonInfoResponse {
    pub status: String,
    pub uptime_seconds: f64,
    pub version: String,
    /// Compile-time build id (`<commit>[-dirty]`, FastLED/fbuild#1742).
    pub build_id: String,
    pub pid: u32,
    /// Resident set size of the daemon in bytes (FastLED/fbuild#1785).
    /// Absent on hosts that cannot report it -- never a bogus zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rss_bytes: Option<u64>,
    /// Peak resident set size so far, which is what a wedged daemon is
    /// judged by (FastLED/fbuild#1785).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_rss_bytes: Option<u64>,
    pub port: u16,
    pub started_at: f64,
    pub dev_mode: bool,
    pub host: String,
    pub operation_in_progress: bool,
    pub daemon_state: fbuild_core::DaemonState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_operation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dependency_install: Option<fbuild_core::install_status::InstallStatus>,
    pub client_count: usize,
    pub cache_dir: String,
    pub cache_identity: String,
    pub cache_schema_version: u32,
    pub daemon_dir: String,
    /// Windows policy captured at daemon startup. Optional for compatibility
    /// with clients and daemons that predate the long-path preflight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_path_support: Option<fbuild_paths::long_paths::Observation>,
    /// Monotonic work-progress counter the CLI's liveness watchdog samples:
    /// it keeps waiting on a long operation while this advances, and calls
    /// the daemon hung only after a load-scaled window with no change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_seq: Option<u64>,
    pub source_mtime: f64,
    pub spawner_cwd: String,
    /// MCP (Model Context Protocol) server URL.
    pub mcp_url: String,
    /// Watch-set fingerprint cache counters (#123). Surfaced on
    /// `/api/daemon/info` so operators can validate the cache is
    /// serving hits in the field without scraping tracing logs.
    /// Skipped on older daemons that predate the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch_set_cache: Option<crate::watch_set_cache::WatchSetCacheStats>,
}

/// GET / (root endpoint)
#[derive(Debug, Serialize)]
pub struct RootResponse {
    pub message: String,
    pub version: String,
    pub health: String,
}

/// Response body for `POST /api/daemon/heap-dump` (FastLED/fbuild#1361).
#[derive(Debug, Serialize, Deserialize)]
pub struct HeapDumpResponse {
    /// Where the pprof snapshot was written, absent when the dump failed.
    pub path: Option<String>,
    /// Sampled live allocations at the moment of the dump.
    pub live_samples: usize,
    /// False when this request started profiling, which means the snapshot
    /// only covers allocations made after it — not memory already held.
    pub profiling_was_already_running: bool,
    /// Human-readable outcome, including the caveat above when it applies.
    pub message: String,
}

/// POST /api/daemon/shutdown
#[derive(Debug, Serialize)]
pub struct ShutdownResponse {
    pub message: String,
}

/// Query params for shutdown endpoint.
#[derive(Debug, Deserialize)]
pub struct ShutdownParams {
    pub force: Option<bool>,
}

/// Device information returned by device list.
#[derive(Debug, Serialize)]
pub struct DeviceInfo {
    pub port: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vid: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u16>,
    /// Human-readable USB vendor name resolved via `fbuild_core::usb`. Only
    /// emitted when the device has a USB VID (bluetooth/PCI/unknown serials
    /// omit this).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_name: Option<String>,
    /// Human-readable USB product name (same provenance as `vendor_name`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
    /// `true` for CDC-ACM, `false` for a USB-serial bridge, `null` if
    /// the host could not classify this port.
    pub is_cdc: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_port: Option<String>,
    pub description: String,
    pub available_for_exclusive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclusive_lease: Option<DeviceLeaseInfo>,
    pub monitor_count: usize,
}

/// POST /api/devices/list response.
#[derive(Debug, Serialize)]
pub struct DeviceListResponse {
    pub success: bool,
    pub devices: Vec<DeviceInfo>,
}

/// POST /api/install-deps request.
#[derive(Debug, Deserialize)]
pub struct InstallDepsRequest {
    pub project_dir: String,
    pub environment: Option<String>,
    pub request_id: Option<String>,
    pub caller_pid: Option<u32>,
    pub caller_cwd: Option<String>,
}

/// POST /api/devices/{port}/lease request.
#[derive(Debug, Deserialize)]
pub struct DeviceLeaseRequest {
    /// "exclusive" or "monitor"
    #[serde(default = "default_exclusive")]
    pub lease_type: String,
    /// Description of why the lease is needed
    #[serde(default)]
    pub description: String,
    /// Client identifier (auto-generated if omitted)
    pub client_id: Option<String>,
    /// Follow a USB device by serial number across port renumbering.
    #[serde(default)]
    pub track_serial: bool,
    /// Optional lifetime for an exclusive lease, in seconds.
    pub ttl_seconds: Option<std::num::NonZeroU32>,
    /// The process the lease belongs to. Required for an exclusive lease; the
    /// lease ends when this process exits (FastLED/fbuild#2817).
    #[serde(default)]
    pub owner: Option<LeaseOwnerClaim>,
}

fn default_exclusive() -> String {
    "exclusive".to_string()
}

/// POST /api/devices/{port}/lease response.
#[derive(Debug, Serialize)]
pub struct DeviceLeaseResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_type: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<DeviceLeaseConflict>,
}

/// Public lease attribution record.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceLeaseInfo {
    pub lease_id: String,
    pub client_id: String,
    pub lease_type: String,
    pub description: String,
    pub acquired_at: f64,
    pub track_serial: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<f64>,
    /// Absent on a lease granted before leases recorded their owner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<LeaseOwner>,
}

/// Structured details for an exclusive lease conflict.
#[derive(Debug, Serialize)]
pub struct DeviceLeaseConflict {
    pub port: String,
    pub device_id: String,
    pub description: String,
    pub holder: DeviceLeaseInfo,
}

/// POST /api/devices/{port}/admit request: may this caller open the port?
#[derive(Debug, Deserialize)]
pub struct DeviceAdmitRequest {
    pub lease_id: Option<String>,
}

/// POST /api/devices/{port}/admit response.
#[derive(Debug, Serialize)]
pub struct DeviceAdmitResponse {
    pub success: bool,
    pub message: String,
}

/// POST /api/devices/policy request.
#[derive(Debug, Deserialize)]
pub struct DevicePolicyRequest {
    pub require_lease: bool,
}

/// GET and POST /api/devices/policy response.
#[derive(Debug, Serialize)]
pub struct DevicePolicyResponse {
    pub success: bool,
    /// The rule in force after the request.
    pub require_lease: bool,
    pub message: String,
}

/// POST /api/devices/{port}/release request.
#[derive(Debug, Deserialize)]
pub struct DeviceReleaseRequest {
    /// Specific lease ID to release, whoever owns it. If omitted, releases the
    /// leases on the device that belong to `owner`.
    pub lease_id: Option<String>,
    /// The process whose leases to release.
    #[serde(default)]
    pub owner: Option<LeaseOwnerClaim>,
    /// Without a lease ID, also release leases that belong to other owners.
    #[serde(default)]
    pub force: bool,
}

/// POST /api/devices/{port}/release response.
#[derive(Debug, Serialize)]
pub struct DeviceReleaseResponse {
    pub success: bool,
    pub released_count: usize,
    pub message: String,
}

/// POST /api/devices/{port}/preempt request.
#[derive(Debug, Deserialize)]
pub struct DevicePreemptRequest {
    /// Mandatory reason for preemption.
    pub reason: String,
    /// Client identifier (auto-generated if omitted)
    pub client_id: Option<String>,
    /// Description of the new lease (the reason if omitted).
    #[serde(default)]
    pub description: String,
    /// Optional lifetime of the new lease, in seconds.
    pub ttl_seconds: Option<std::num::NonZeroU32>,
    /// The process the new lease belongs to (required).
    #[serde(default)]
    pub owner: Option<LeaseOwnerClaim>,
}

/// POST /api/devices/{port}/preempt response.
#[derive(Debug, Serialize)]
pub struct DevicePreemptResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preempted_client_id: Option<String>,
    /// The lease that was taken over, so the caller can tell its holder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preempted: Option<DeviceLeaseInfo>,
    pub message: String,
}

/// GET /api/devices/{port}/status response.
#[derive(Debug, Serialize)]
pub struct DeviceStatusResponse {
    pub success: bool,
    pub port: String,
    pub device_id: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vid: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u16>,
    /// Human-readable USB vendor name (only present for USB ports).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_name: Option<String>,
    /// Human-readable USB product name (only present for USB ports).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
    /// `true` for CDC-ACM, `false` for a USB-serial bridge, `null` if
    /// the host could not classify this port.
    pub is_cdc: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_port: Option<String>,
    pub is_connected: bool,
    pub available_for_exclusive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclusive_holder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclusive_lease: Option<DeviceLeaseInfo>,
    pub monitor_count: usize,
    pub monitor_leases: Vec<DeviceLeaseInfo>,
}

/// POST /api/test-emu — build firmware then run it in an emulator.
#[derive(Debug, Serialize, Deserialize)]
pub struct TestEmuRequest {
    pub project_dir: String,
    pub environment: Option<String>,
    #[serde(default)]
    pub verbose: bool,
    pub timeout: Option<f64>,
    pub halt_on_error: Option<String>,
    pub halt_on_success: Option<String>,
    pub expect: Option<String>,
    /// Explicit emulator backend: "qemu" or "avr8js". Auto-detected if omitted.
    pub emulator: Option<String>,
    #[serde(default = "default_true")]
    pub show_timestamp: bool,
    pub request_id: Option<String>,
    pub caller_pid: Option<u32>,
    pub caller_cwd: Option<String>,
    /// Snapshot of `PLATFORMIO_*` env vars from the CLI caller's environment.
    #[serde(default)]
    pub pio_env: BTreeMap<String, String>,
    /// Optional explicit build-dir root override (see [`BuildRequest::build_dir_override`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_dir_override: Option<String>,
    /// Drop the `<env>` segment of the build-dir path (see [`BuildRequest::flatten_env`]).
    #[serde(default)]
    pub flatten_env: bool,
    /// Resolved `--shrink` mode (`auto`/`off`/`safe`/`aggressive`/`printf`).
    /// Forwarded because the daemon does not inherit the caller's flags.
    /// See FastLED/fbuild#1459, #2326.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shrink: Option<String>,
    /// Resolved prebuilt-artifact policy (`disabled`/`libs`/`core`), forwarded
    /// because the daemon does not inherit the caller's flags or environment
    /// (FastLED/fbuild#2196, #2326). Absent = `libs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prebuilt_libs: Option<String>,
}

/// GET /api/cache/stats response.
#[derive(Debug, Default, Serialize)]
pub struct CacheStatsResponse {
    pub success: bool,
    pub archive_bytes: u64,
    pub installed_bytes: u64,
    pub total_bytes: u64,
    pub entry_count: i64,
    pub high_watermark: u64,
    pub low_watermark: u64,
    pub archive_budget: u64,
    pub installed_budget: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// POST /api/cache/gc response.
#[derive(Debug, Default, Serialize)]
pub struct GcResponse {
    pub success: bool,
    pub installed_evicted: u64,
    pub installed_bytes_freed: u64,
    pub archives_evicted: u64,
    pub archive_bytes_freed: u64,
    pub total_bytes_freed: u64,
    pub orphan_files_removed: usize,
    pub orphan_rows_cleaned: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// POST /api/reset request.
#[derive(Debug, Deserialize)]
pub struct ResetRequest {
    /// Serial port (e.g. "COM3", "/dev/ttyUSB0").
    pub port: String,
    /// Exclusive device-lease id the caller holds; a reset that omits it is
    /// refused while another client has leased the port (FastLED/fbuild#1864).
    #[serde(default)]
    pub lease_id: Option<String>,
    /// Board identifier from platformio.ini (e.g. "esp32dev", "teensy40", "uno").
    /// Used to determine platform-specific reset sequence.
    /// If omitted, "generic" DTR toggle is used.
    pub board: Option<String>,
    #[serde(default)]
    pub verbose: bool,
    pub request_id: Option<String>,
    pub caller_pid: Option<u32>,
    pub caller_cwd: Option<String>,
}

/// GET /api/ide/boards query params (FastLED/fbuild#1076 Phase 2).
#[derive(Debug, Deserialize)]
pub struct IdeBoardsQuery {
    /// Case-insensitive substring filter on board id/name. `None` or an
    /// empty string returns every board.
    pub query: Option<String>,
}

/// GET /api/ide/boards response.
#[derive(Debug, Serialize)]
pub struct IdeBoardsResponse {
    pub success: bool,
    pub boards: Vec<fbuild_config::BoardSummary>,
}

/// GET /api/ide/libraries query params (FastLED/fbuild#1076 Phase 2).
#[derive(Debug, Deserialize)]
pub struct IdeLibrariesQuery {
    /// Absolute path to the project directory (must contain `platformio.ini`).
    pub project: Option<String>,
    /// Environment name within `platformio.ini`. Falls back to the config's
    /// default environment when omitted.
    pub env: Option<String>,
}

/// One `lib_deps` entry, classified, plus best-effort install state.
#[derive(Debug, Clone, Serialize)]
pub struct IdeLibraryEntry {
    /// The exact `lib_deps` string as it appears in `platformio.ini`.
    pub raw: String,
    /// Best-effort human-facing name (see `fbuild_config::classify_lib_dep`).
    pub name: String,
    /// Source classification: `registry`, `github`, `git`, `http-archive`,
    /// `symlink`, `file`, or `local-path`.
    pub source_type: fbuild_config::SourceType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_spec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    /// Best-effort: `true` when a same-named directory was found under the
    /// project's resolved `libs/` build directory for this environment. See
    /// `install_state_note` on the response for the caveats.
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_path: Option<String>,
}

/// GET /api/ide/libraries response.
#[derive(Debug, Serialize)]
pub struct IdeLibrariesResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    pub libraries: Vec<IdeLibraryEntry>,
    /// Explains what "installed" does and does not mean here — the install
    /// dir is only populated by a prior successful build, and is only
    /// checked for the `release` build profile. Always present so callers
    /// don't have to guess at the detection's reliability.
    pub install_state_note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixture cache path, assembled from the canonical segment rather than
    /// typed out — a fixture that spells the layout by hand goes on passing
    /// after the layout changes (FastLED/fbuild#1349).
    fn fixture_cache_dir() -> String {
        format!("/home/user/{}/prod/cache", fbuild_paths::FBUILD_DIR_NAME)
    }

    // --- DeployRequest lease-wait plumbing ---

    #[test]
    fn deploy_request_defaults_to_fail_fast_admission() {
        // Older clients never send the field: the daemon must keep refusing a
        // foreign lease immediately instead of queueing (FastLED/fbuild#1864).
        let json = r#"{"project_dir": "/tmp/p"}"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.lease_wait_ms, 0);
        assert!(req.lease_id.is_none());
    }

    #[test]
    fn deploy_request_carries_the_opt_in_bounded_wait() {
        let json = r#"{"project_dir": "/tmp/p", "lease_id": "lease-1", "lease_wait_ms": 45000}"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.lease_wait_ms, 45_000);
        assert_eq!(req.lease_id.as_deref(), Some("lease-1"));
    }

    // --- BuildRequest deserialization ---

    #[test]
    fn build_request_clean_build_field() {
        let json = r#"{"project_dir": "/tmp/p", "clean_build": true, "clean_all": true}"#;
        let req: BuildRequest = serde_json::from_str(json).unwrap();
        assert!(req.clean_build);
        assert!(req.clean_all);
        assert_eq!(req.project_dir, "/tmp/p");
    }

    #[test]
    fn build_request_clean_alias() {
        let json = r#"{"project_dir": "/tmp/p", "clean": true}"#;
        let req: BuildRequest = serde_json::from_str(json).unwrap();
        assert!(req.clean_build);
    }

    #[test]
    fn build_request_defaults() {
        let json = r#"{"project_dir": "/tmp/p"}"#;
        let req: BuildRequest = serde_json::from_str(json).unwrap();
        assert!(!req.clean_build);
        assert!(!req.clean_all);
        assert!(!req.clean_only);
        assert!(!req.verbose);
        assert!(req.environment.is_none());
        assert!(req.jobs.is_none());
        assert!(req.profile.is_none());
        assert!(req.request_id.is_none());
        assert!(req.src_dir.is_none());
    }

    #[test]
    fn build_request_src_dir_override() {
        let json = r#"{"project_dir": "/tmp/p", "src_dir": "examples/AutoResearch"}"#;
        let req: BuildRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.src_dir.unwrap(), "examples/AutoResearch");
    }

    /// FastLED/fbuild#1219: `caller_path` is optional on the wire — requests
    /// from older CLIs that omit it must deserialize to `None` (legacy
    /// daemon-env behavior), and the forwarded value must round-trip.
    #[test]
    fn build_request_caller_path_defaults_to_none() {
        let json = r#"{"project_dir": "/tmp/p"}"#;
        let req: BuildRequest = serde_json::from_str(json).unwrap();
        assert!(req.caller_path.is_none());
    }

    #[test]
    fn build_request_caller_path_forwarded() {
        let json = r#"{"project_dir": "/tmp/p", "caller_path": "/usr/bin:/opt/tools/bin"}"#;
        let req: BuildRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.caller_path.unwrap(), "/usr/bin:/opt/tools/bin");
    }

    /// FastLED/fbuild#1234: `caller_path` is optional on the wire — deploy
    /// requests from older CLIs that omit it must deserialize to `None`
    /// (legacy daemon-env behavior), and the forwarded value must round-trip.
    #[test]
    fn deploy_request_caller_path_defaults_to_none() {
        let json = r#"{"project_dir": "/tmp/p"}"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        assert!(req.caller_path.is_none());
    }

    #[test]
    fn deploy_request_caller_path_forwarded() {
        let json = r#"{"project_dir": "/tmp/p", "caller_path": "/usr/bin:/opt/tools/bin"}"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.caller_path.unwrap(), "/usr/bin:/opt/tools/bin");
    }

    #[test]
    fn build_request_with_request_id() {
        let json = r#"{"project_dir": "/tmp/p", "request_id": "abc-123"}"#;
        let req: BuildRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.request_id.unwrap(), "abc-123");
    }

    // --- DeployRequest deserialization ---

    #[test]
    fn deploy_request_all_fields() {
        let json = r#"{
            "project_dir": "/tmp/p",
            "port": "COM3",
            "monitor_after": true,
            "skip_build": true,
            "clean_build": true,
            "clean_all": true,
            "verbose": true,
            "monitor_timeout": 30.0,
            "monitor_halt_on_error": "FAIL",
            "monitor_halt_on_success": "PASS",
            "monitor_expect": "ready",
            "monitor_show_timestamp": false,
            "no_probe_rs": true,
            "skip_flash_size_preflight": true,
            "request_id": "deploy-1"
        }"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.project_dir, "/tmp/p");
        assert_eq!(req.port.unwrap(), "COM3");
        assert!(req.monitor_after);
        assert!(req.skip_build);
        assert!(req.clean_build);
        assert!(req.clean_all);
        assert!(req.verbose);
        assert_eq!(req.monitor_timeout.unwrap(), 30.0);
        assert_eq!(req.monitor_halt_on_error.unwrap(), "FAIL");
        assert_eq!(req.monitor_halt_on_success.unwrap(), "PASS");
        assert_eq!(req.monitor_expect.unwrap(), "ready");
        assert!(!req.monitor_show_timestamp);
        assert!(req.no_probe_rs);
        assert!(req.skip_flash_size_preflight);
        assert_eq!(req.request_id.unwrap(), "deploy-1");
    }

    #[test]
    fn deploy_request_clean_alias() {
        let json = r#"{"project_dir": "/tmp/p", "clean": true}"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        assert!(req.clean_build);
    }

    #[test]
    fn deploy_request_defaults() {
        let json = r#"{"project_dir": "/tmp/p"}"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        assert!(!req.monitor_after);
        assert!(!req.skip_build);
        assert!(!req.clean_build);
        assert!(!req.clean_all);
        assert!(!req.verbose);
        assert!(req.monitor_timeout.is_none());
        assert!(req.monitor_halt_on_error.is_none());
        assert!(req.monitor_show_timestamp);
        assert!(req.to.is_none());
        assert!(req.emulator.is_none());
        assert!(!req.no_probe_rs);
        // An older client that never heard of the flag keeps the preflight
        // (FastLED/fbuild#2279).
        assert!(!req.skip_flash_size_preflight);
        assert!(!req.qemu);
        assert_eq!(req.qemu_timeout, 30);
        assert!(req.src_dir.is_none());
    }

    #[test]
    fn deploy_request_emulator_destination_fields() {
        let json = r#"{"project_dir": "/tmp/p", "to": "emu", "emulator": "avr8js"}"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.to.as_deref(), Some("emu"));
        assert_eq!(req.emulator.as_deref(), Some("avr8js"));
    }

    #[test]
    fn deploy_request_src_dir_override() {
        let json = r#"{"project_dir": "/tmp/p", "src_dir": "examples/AutoResearch"}"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.src_dir.unwrap(), "examples/AutoResearch");
    }

    // --- MonitorRequest deserialization ---

    #[test]
    fn monitor_request_all_fields() {
        let json = r#"{
            "project_dir": "/tmp/p",
            "port": "/dev/ttyUSB0",
            "baud_rate": 115200,
            "halt_on_error": "error",
            "halt_on_success": "ok",
            "expect": "boot",
            "timeout": 60.0,
            "request_id": "mon-1"
        }"#;
        let req: MonitorRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.port.unwrap(), "/dev/ttyUSB0");
        assert_eq!(req.baud_rate.unwrap(), 115200);
        assert_eq!(req.halt_on_error.unwrap(), "error");
        assert_eq!(req.halt_on_success.unwrap(), "ok");
        assert_eq!(req.expect.unwrap(), "boot");
        assert_eq!(req.timeout.unwrap(), 60.0);
        assert_eq!(req.request_id.unwrap(), "mon-1");
    }

    // --- OperationResponse serialization ---

    #[test]
    fn operation_response_ok_helper() {
        let resp = OperationResponse::ok("id-1".into(), "done".into());
        assert!(resp.success);
        assert_eq!(resp.exit_code, 0);
        assert!(resp.output_file.is_none());
    }

    #[test]
    fn operation_response_fail_helper() {
        let resp = OperationResponse::fail("id-2".into(), "broke".into());
        assert!(!resp.success);
        assert_eq!(resp.exit_code, 1);
    }

    #[test]
    fn operation_response_output_file_skipped_when_none() {
        let resp = OperationResponse::ok("id".into(), "ok".into());
        let json = serde_json::to_string(&resp).unwrap();
        assert!(!json.contains("output_file"));
    }

    #[test]
    fn operation_response_output_file_present_when_some() {
        let mut resp = OperationResponse::ok("id".into(), "ok".into());
        resp.output_file = Some("/tmp/fw.bin".into());
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("output_file"));
        assert!(json.contains("/tmp/fw.bin"));
    }

    /// ISSUES.md "Issue H": the success path of `/api/deploy` must
    /// forward esptool/avrdude `stdout` and `stderr` when present, so
    /// AI agents and CLI consumers can read flash progress, chip
    /// detection output, and similar diagnostics. The model layer must
    /// serialize them when set, and skip them when None (so quiet
    /// builds don't bloat the JSON).
    #[test]
    fn operation_response_stdout_stderr_round_trip_on_success() {
        let mut resp = OperationResponse::ok("id".into(), "deploy succeeded".into());
        resp.stdout = Some("Connecting....\nWriting at 0x10000... (12 %)".into());
        resp.stderr = Some("esptool.py v4.6.2".into());

        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"stdout\""));
        assert!(json.contains("Connecting"));
        assert!(json.contains("\"stderr\""));
        assert!(json.contains("esptool.py"));
        // Success path is still success.
        assert!(json.contains("\"success\":true"));
    }

    #[test]
    fn operation_response_stdout_stderr_skipped_when_none() {
        let resp = OperationResponse::ok("id".into(), "ok".into());
        let json = serde_json::to_string(&resp).unwrap();
        assert!(!json.contains("stdout"));
        assert!(!json.contains("stderr"));
    }

    // --- HealthResponse serialization ---

    #[test]
    fn health_response_uses_uptime_seconds() {
        let resp = HealthResponse {
            status: "healthy".into(),
            uptime_seconds: 42.5,
            version: "2.0.0".into(),
            build_id: "test".into(),
            pid: 1234,
            source_mtime: 1700000000.0,
            source_exe: "/opt/fbuild/fbuild-daemon".into(),
            launched_by_broker: false,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"source_exe\":\"/opt/fbuild/fbuild-daemon\""));
        assert!(json.contains("\"launched_by_broker\":false"));
        assert!(json.contains("uptime_seconds"));
        assert!(!json.contains("uptime_secs"));
        assert!(json.contains("\"healthy\""));
    }

    // --- DaemonInfoResponse serialization ---

    #[test]
    fn daemon_info_response_has_new_fields() {
        let resp = DaemonInfoResponse {
            status: "running".into(),
            uptime_seconds: 10.0,
            version: "2.0.0".into(),
            build_id: "test".into(),
            pid: 5678,
            rss_bytes: Some(4096),
            peak_rss_bytes: Some(8192),
            port: 8765,
            started_at: 1700000000.0,
            dev_mode: false,
            host: "127.0.0.1".into(),
            operation_in_progress: false,
            daemon_state: fbuild_core::DaemonState::Idle,
            current_operation: None,
            dependency_install: None,
            client_count: 3,
            cache_dir: fixture_cache_dir(),
            cache_identity: format!(
                "mode=prod;trust=local-shared;schema=1;cache={}",
                fixture_cache_dir()
            ),
            cache_schema_version: 1,
            daemon_dir: format!("/home/user/{}/prod/daemon", fbuild_paths::FBUILD_DIR_NAME),
            source_mtime: 1700000000.0,
            spawner_cwd: "/home/user/project".into(),
            mcp_url: "http://127.0.0.1:8765/mcp".into(),
            watch_set_cache: None,
            long_path_support: None,
            progress_seq: None,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"started_at\""));
        assert!(json.contains("\"dev_mode\""));
        assert!(json.contains("\"host\""));
        assert!(json.contains("\"127.0.0.1\""));
        assert!(json.contains("uptime_seconds"));
        assert!(json.contains("\"operation_in_progress\""));
        assert!(json.contains("\"daemon_state\""));
        assert!(json.contains("\"idle\""));
        assert!(json.contains("\"client_count\":3"));
        assert!(json.contains("\"cache_dir\""));
        assert!(json.contains("\"cache_identity\""));
        assert!(json.contains("\"cache_schema_version\":1"));
        assert!(json.contains("\"daemon_dir\""));
        assert!(json.contains("\"source_mtime\""));
        assert!(json.contains("\"spawner_cwd\""));
        assert!(json.contains("\"mcp_url\""));
        // FastLED/fbuild#1785: the daemon reports its own memory.
        assert!(json.contains("\"rss_bytes\":4096"));
        assert!(json.contains("\"peak_rss_bytes\":8192"));
    }

    #[test]
    fn daemon_info_response_current_operation_skipped_when_none() {
        let resp = DaemonInfoResponse {
            status: "running".into(),
            uptime_seconds: 10.0,
            version: "2.0.0".into(),
            build_id: "test".into(),
            pid: 5678,
            rss_bytes: None,
            peak_rss_bytes: None,
            port: 8765,
            started_at: 1700000000.0,
            dev_mode: false,
            host: "127.0.0.1".into(),
            operation_in_progress: false,
            daemon_state: fbuild_core::DaemonState::Idle,
            current_operation: None,
            dependency_install: None,
            client_count: 0,
            cache_dir: "/tmp/cache".into(),
            cache_identity: "mode=prod;trust=local-shared;schema=1;cache=/tmp/cache".into(),
            cache_schema_version: 1,
            daemon_dir: "/tmp/daemon".into(),
            source_mtime: 0.0,
            spawner_cwd: "unknown".into(),
            mcp_url: "http://127.0.0.1:8765/mcp".into(),
            watch_set_cache: None,
            long_path_support: None,
            progress_seq: None,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(!json.contains("current_operation"));
    }

    #[test]
    fn daemon_info_response_current_operation_present_when_some() {
        let resp = DaemonInfoResponse {
            status: "running".into(),
            uptime_seconds: 10.0,
            version: "2.0.0".into(),
            build_id: "test".into(),
            pid: 5678,
            rss_bytes: None,
            peak_rss_bytes: None,
            port: 8765,
            started_at: 1700000000.0,
            dev_mode: false,
            host: "127.0.0.1".into(),
            operation_in_progress: true,
            daemon_state: fbuild_core::DaemonState::Building,
            current_operation: Some("Building /tmp/myproject".into()),
            dependency_install: Some(fbuild_core::install_status::status(
                "zccache",
                Some("1.12.9"),
                fbuild_core::install_status::InstallPhase::WaitingForLock,
                fbuild_core::install_status::InstallRole::Waiter,
                "waiting for managed zccache",
                Some(".zccache-1.12.9.install.lock"),
            )),
            client_count: 1,
            cache_dir: "/tmp/cache".into(),
            cache_identity: "mode=prod;trust=local-shared;schema=1;cache=/tmp/cache".into(),
            cache_schema_version: 1,
            daemon_dir: "/tmp/daemon".into(),
            source_mtime: 0.0,
            spawner_cwd: "unknown".into(),
            mcp_url: "http://127.0.0.1:8765/mcp".into(),
            watch_set_cache: None,
            long_path_support: None,
            progress_seq: None,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"current_operation\""));
        assert!(json.contains("Building /tmp/myproject"));
        assert!(json.contains("\"building\""));
        assert!(json.contains("\"dependency_install\""));
        assert!(json.contains("\"waiting_for_lock\""));
    }

    // --- DeviceListResponse ---

    #[test]
    fn device_list_response_has_success() {
        let resp = DeviceListResponse {
            success: true,
            devices: vec![],
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"success\":true"));
    }

    // --- ShutdownParams ---

    #[test]
    fn shutdown_params_force_true() {
        let json = r#"{"force": true}"#;
        let params: ShutdownParams = serde_json::from_str(json).unwrap();
        assert_eq!(params.force, Some(true));
    }

    #[test]
    fn shutdown_params_empty() {
        let json = "{}";
        let params: ShutdownParams = serde_json::from_str(json).unwrap();
        assert!(params.force.is_none());
    }

    // --- ResetRequest deserialization ---

    #[test]
    fn reset_request_minimal() {
        let json = r#"{"port": "COM3"}"#;
        let req: ResetRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.port, "COM3");
        assert!(req.board.is_none());
        assert!(!req.verbose);
        assert!(req.request_id.is_none());
    }

    #[test]
    fn reset_request_all_fields() {
        let json = r#"{"port": "/dev/ttyUSB0", "board": "esp32dev", "verbose": true, "request_id": "rst-1"}"#;
        let req: ResetRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.port, "/dev/ttyUSB0");
        assert_eq!(req.board.unwrap(), "esp32dev");
        assert!(req.verbose);
        assert_eq!(req.request_id.unwrap(), "rst-1");
    }

    // --- TestEmuRequest deserialization ---

    #[test]
    fn test_emu_request_minimal() {
        let json = r#"{"project_dir": "/tmp/p"}"#;
        let req: TestEmuRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.project_dir, "/tmp/p");
        assert!(req.environment.is_none());
        assert!(!req.verbose);
        assert!(req.timeout.is_none());
        assert!(req.halt_on_error.is_none());
        assert!(req.halt_on_success.is_none());
        assert!(req.expect.is_none());
        assert!(req.emulator.is_none());
        assert!(req.show_timestamp); // default true
        assert!(req.request_id.is_none());
    }

    #[test]
    fn test_emu_request_all_fields() {
        let json = r#"{
            "project_dir": "/tmp/p",
            "environment": "uno",
            "verbose": true,
            "timeout": 10.0,
            "halt_on_error": "FAIL",
            "halt_on_success": "PASS",
            "expect": "ready",
            "emulator": "avr8js",
            "show_timestamp": false,
            "request_id": "test-1"
        }"#;
        let req: TestEmuRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.project_dir, "/tmp/p");
        assert_eq!(req.environment.unwrap(), "uno");
        assert!(req.verbose);
        assert_eq!(req.timeout.unwrap(), 10.0);
        assert_eq!(req.halt_on_error.unwrap(), "FAIL");
        assert_eq!(req.halt_on_success.unwrap(), "PASS");
        assert_eq!(req.expect.unwrap(), "ready");
        assert_eq!(req.emulator.unwrap(), "avr8js");
        assert!(!req.show_timestamp);
        assert_eq!(req.request_id.unwrap(), "test-1");
    }

    /// Decision 1's new field is `#[serde(default)]`: an older CLI that never
    /// sends `prebuilt_libs` must keep building with the default policy rather
    /// than be rejected (FastLED/fbuild#2196).
    #[test]
    fn build_request_without_prebuilt_libs_deserializes_to_none() {
        let json = r#"{
            "project_dir": "/tmp/p",
            "environment": "uno",
            "jobs": null,
            "profile": null,
            "request_id": null,
            "caller_pid": null,
            "caller_cwd": null,
            "symbol_analysis_path": null
        }"#;
        let req: BuildRequest = serde_json::from_str(json).unwrap();
        assert!(req.prebuilt_libs.is_none());
        assert_eq!(
            req.prebuilt_libs
                .as_deref()
                .and_then(fbuild_build::prebuilt::PrebuiltPolicy::parse)
                .unwrap_or_default(),
            fbuild_build::prebuilt::PrebuiltPolicy::Libs
        );
    }

    /// The daemon takes the verdict from the REQUEST, never from its own
    /// environment: the spelling is the policy's own stable string.
    #[test]
    fn build_request_carries_the_resolved_policy_spelling() {
        let json = r#"{
            "project_dir": "/tmp/p",
            "environment": "uno",
            "jobs": null,
            "profile": null,
            "request_id": null,
            "caller_pid": null,
            "caller_cwd": null,
            "symbol_analysis_path": null,
            "prebuilt_libs": "disabled"
        }"#;
        let req: BuildRequest = serde_json::from_str(json).unwrap();
        assert_eq!(
            req.prebuilt_libs
                .as_deref()
                .and_then(fbuild_build::prebuilt::PrebuiltPolicy::parse),
            Some(fbuild_build::prebuilt::PrebuiltPolicy::Disabled)
        );
    }

    #[test]
    fn deploy_request_shrink_and_prebuilt_libs_round_trip() {
        let json = r#"{
            "project_dir": "/tmp/p",
            "shrink": "printf",
            "prebuilt_libs": "disabled"
        }"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.shrink.as_deref(), Some("printf"));
        assert_eq!(req.prebuilt_libs.as_deref(), Some("disabled"));

        let wire = serde_json::to_string(&req).unwrap();
        let round_tripped: DeployRequest = serde_json::from_str(&wire).unwrap();
        assert_eq!(round_tripped.shrink.as_deref(), Some("printf"));
        assert_eq!(round_tripped.prebuilt_libs.as_deref(), Some("disabled"));
    }

    #[test]
    fn deploy_request_without_shrink_and_prebuilt_libs_deserializes_to_none() {
        let json = r#"{"project_dir": "/tmp/p"}"#;
        let req: DeployRequest = serde_json::from_str(json).unwrap();
        assert!(req.shrink.is_none());
        assert!(req.prebuilt_libs.is_none());
        let wire = serde_json::to_string(&req).unwrap();
        assert!(!wire.contains("\"shrink\""));
        assert!(!wire.contains("\"prebuilt_libs\""));
    }

    #[test]
    fn test_emu_request_shrink_and_prebuilt_libs_round_trip() {
        let json = r#"{
            "project_dir": "/tmp/p",
            "shrink": "safe",
            "prebuilt_libs": "core"
        }"#;
        let req: TestEmuRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.shrink.as_deref(), Some("safe"));
        assert_eq!(req.prebuilt_libs.as_deref(), Some("core"));

        let wire = serde_json::to_string(&req).unwrap();
        let round_tripped: TestEmuRequest = serde_json::from_str(&wire).unwrap();
        assert_eq!(round_tripped.shrink.as_deref(), Some("safe"));
        assert_eq!(round_tripped.prebuilt_libs.as_deref(), Some("core"));
    }

    #[test]
    fn test_emu_request_without_shrink_and_prebuilt_libs_deserializes_to_none() {
        let json = r#"{"project_dir": "/tmp/p"}"#;
        let req: TestEmuRequest = serde_json::from_str(json).unwrap();
        assert!(req.shrink.is_none());
        assert!(req.prebuilt_libs.is_none());
        let wire = serde_json::to_string(&req).unwrap();
        assert!(!wire.contains("\"shrink\""));
        assert!(!wire.contains("\"prebuilt_libs\""));
    }
}
