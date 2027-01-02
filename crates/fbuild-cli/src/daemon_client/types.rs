use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize)]
pub struct BuildRequest {
    /// Selected by this invocation so a persistent daemon cannot reuse an old override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_dir_override: Option<String>,
    pub project_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    pub clean_build: bool,
    #[serde(default)]
    pub clean_all: bool,
    #[serde(default)]
    pub clean_only: bool,
    pub verbose: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jobs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default)]
    pub generate_compiledb: bool,
    #[serde(default)]
    pub compiledb_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_cwd: Option<String>,
    /// When true, request a streaming NDJSON response.
    #[serde(default)]
    pub stream: bool,
    /// When true, run symbol-level memory analysis after linking.
    #[serde(default)]
    pub symbol_analysis: bool,
    /// Optional path to write the symbol analysis report to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol_analysis_path: Option<String>,
    /// Disable elapsed-time prefix on build output lines.
    #[serde(default)]
    pub no_timestamp: bool,
    /// Override for PLATFORMIO_SRC_DIR - forwarded from caller's environment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src_dir: Option<String>,
    /// The CLI caller's PATH, forwarded so daemon-side bare-name tool
    /// spawns resolve against the caller's environment (FastLED/fbuild#1219).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_path: Option<String>,
    /// Export a tooling-friendly artifact bundle to this directory after build.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    /// Snapshot of all `PLATFORMIO_*` env vars from the caller's environment.
    /// The daemon does not inherit caller env vars, so they are forwarded here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pio_env: BTreeMap<String, String>,
    /// When true, append `-Wl,--noinhibit-exec` to the linker command and
    /// treat post-link "failure" as success when `firmware.elf` was emitted
    /// (so over-budget builds can still be bloat-analyzed).
    /// See FastLED/fbuild#594.
    #[serde(default)]
    pub bloat_analysis: bool,
    /// Resolved `--shrink` mode forwarded to the daemon (FastLED/fbuild#1459).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shrink: Option<String>,
    /// Resolved prebuilt-artifact policy (`disabled`/`libs`/`core`), forwarded
    /// because the daemon does not inherit the caller's flags or environment
    /// (FastLED/fbuild#2196, decision 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prebuilt_libs: Option<String>,
}

/// `POST /api/install-deps` request. Mirrors
/// `fbuild_daemon::models::InstallDepsRequest` field-for-field.
#[derive(Clone, Debug, Serialize)]
pub struct InstallDepsRequest {
    pub project_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_cwd: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeployRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_dir_override: Option<String>,
    pub project_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    /// Exclusive device-lease id this workflow holds
    /// (`fbuild device lease ...`). Forwarded so the daemon admits the
    /// deploy on a board leased to this workflow (FastLED/fbuild#1864).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
    /// Opt-in bounded wait for a foreign exclusive lease, in milliseconds.
    #[serde(default)]
    pub lease_wait_ms: u64,
    /// Explicit deploy protocol, currently `isp` or `wlink` for CH32V.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    /// RP2040 deploy transport, `picotool` (default), `uf2` or `swd`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    pub monitor_after: bool,
    pub skip_build: bool,
    pub clean_build: bool,
    #[serde(default)]
    pub clean_all: bool,
    pub verbose: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_timeout: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_halt_on_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_halt_on_success: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_expect: Option<String>,
    pub monitor_show_timestamp: bool,
    /// Override the board's default upload baud rate for flashing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baud_rate: Option<u32>,
    /// Force LPC deploys through lpc21isp instead of the probe-rs SWD fast path.
    #[serde(default)]
    pub no_probe_rs: bool,
    /// Skip the declared-vs-detected flash-size preflight before an ESP32
    /// write (the `FBUILD_SKIP_FLASH_SIZE_PREFLIGHT` hatch, forwarded instead
    /// of read from the daemon's environment; FastLED/fbuild#2279).
    #[serde(default)]
    pub skip_flash_size_preflight: bool,
    /// Deploy destination: "device", "emu", or "emulator".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Emulator backend when deploying to `emu`/`emulator`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emulator: Option<String>,
    /// Legacy deploy target alias: "device", "qemu", or "avr8js".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default)]
    pub qemu: bool,
    #[serde(default)]
    pub qemu_timeout: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_cwd: Option<String>,
    /// Override for PLATFORMIO_SRC_DIR - forwarded from caller's environment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src_dir: Option<String>,
    /// The CLI caller's PATH, forwarded so deploy-time bare-name tool
    /// spawns resolve against the caller's environment (FastLED/fbuild#1234).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_path: Option<String>,
    /// Export a tooling-friendly artifact bundle to this directory after build.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    /// Snapshot of all `PLATFORMIO_*` env vars from the caller's environment.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pio_env: BTreeMap<String, String>,
    /// Explicit user policy for a typed USB recovery response. The default is
    /// intentionally non-elevating; #1147 is the first daemon consumer.
    #[serde(default, skip_serializing_if = "is_default_usb_recovery_policy")]
    pub usb_recovery_policy: fbuild_core::usb::UsbRecoveryPolicy,
    /// Resolved `--shrink` mode forwarded to the daemon (FastLED/fbuild#1459, #2326).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shrink: Option<String>,
    /// Resolved prebuilt-artifact policy (`disabled`/`libs`/`core`), forwarded
    /// because the daemon does not inherit the caller's flags or environment
    /// (FastLED/fbuild#2196, #2326).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prebuilt_libs: Option<String>,
}

fn is_default_usb_recovery_policy(policy: &fbuild_core::usb::UsbRecoveryPolicy) -> bool {
    *policy == fbuild_core::usb::UsbRecoveryPolicy::Default
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TestEmuRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_dir_override: Option<String>,
    pub project_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    pub verbose: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub halt_on_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub halt_on_success: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expect: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emulator: Option<String>,
    pub show_timestamp: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pio_env: BTreeMap<String, String>,
    /// Resolved `--shrink` mode forwarded to the daemon (FastLED/fbuild#1459, #2326).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shrink: Option<String>,
    /// Resolved prebuilt-artifact policy (`disabled`/`libs`/`core`), forwarded
    /// because the daemon does not inherit the caller's flags or environment
    /// (FastLED/fbuild#2196, #2326).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prebuilt_libs: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct OperationResponse {
    pub success: bool,
    #[allow(dead_code)]
    pub request_id: String,
    pub message: String,
    pub exit_code: i32,
    #[allow(dead_code)]
    pub output_file: Option<String>,
    #[allow(dead_code)]
    pub output_dir: Option<String>,
    #[allow(dead_code)]
    pub launch_url: Option<String>,
    #[serde(default)]
    pub stdout: Option<String>,
    #[serde(default)]
    pub stderr: Option<String>,
    /// Typed exact-device USB recovery request from the daemon
    /// (FastLED/fbuild#1152). `serde(default)` keeps older daemons
    /// compatible; the CLI's `--admin`/`--no-admin` policy decides whether
    /// the one-shot elevated helper is ever launched.
    #[serde(default)]
    pub usb_recovery: Option<fbuild_core::usb::UsbRecoveryRequest>,
}

/// NDJSON event from a streaming build response.
#[derive(Debug, Deserialize)]
pub(super) struct StreamEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub message: Option<String>,
    pub success: Option<bool>,
    pub request_id: Option<String>,
    pub exit_code: Option<i32>,
    pub output_file: Option<String>,
    pub output_dir: Option<String>,
    pub current_operation: Option<String>,
    pub operation_in_progress: Option<bool>,
    pub dependency_install: Option<fbuild_core::install_status::InstallStatus>,
}

#[derive(Debug, Deserialize)]
pub struct DaemonInfoResponse {
    #[allow(dead_code)]
    pub status: String,
    pub uptime_seconds: f64,
    pub version: String,
    /// Compile-time build id; absent on daemons that predate
    /// FastLED/fbuild#1742.
    #[serde(default)]
    pub build_id: String,
    pub pid: u32,
    /// Resident set size in bytes, absent on daemons that predate
    /// FastLED/fbuild#1785 or hosts that cannot report it.
    #[serde(default)]
    pub rss_bytes: Option<u64>,
    /// Peak resident set size in bytes (FastLED/fbuild#1785).
    #[serde(default)]
    pub peak_rss_bytes: Option<u64>,
    pub port: u16,
    pub dev_mode: bool,
    #[serde(default)]
    pub operation_in_progress: bool,
    #[serde(default)]
    pub daemon_state: fbuild_core::DaemonState,
    pub current_operation: Option<String>,
    #[serde(default)]
    pub dependency_install: Option<fbuild_core::install_status::InstallStatus>,
    #[serde(default)]
    pub client_count: usize,
    pub cache_identity: Option<String>,
    /// Registry observation captured before this daemon initialized caches.
    #[serde(default)]
    pub long_path_support: Option<fbuild_paths::long_paths::Observation>,
    #[serde(default)]
    pub cache_schema_version: Option<u32>,
    #[serde(default)]
    pub spawner_cwd: Option<String>,
    #[serde(default)]
    pub source_mtime: Option<f64>,
    /// Monotonic work-progress counter for the liveness watchdog; absent on
    /// daemons that predate it.
    #[serde(default)]
    pub progress_seq: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct LockStatusResponse {
    #[allow(dead_code)]
    pub success: bool,
    pub port_locks: Vec<PortLockInfo>,
    pub project_locks: Vec<ProjectLockInfo>,
    #[serde(default)]
    pub pending_serial_attaches: Vec<PendingSerialAttachInfo>,
    pub stale_locks: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct PortLockInfo {
    pub port: String,
    pub is_held: bool,
    #[allow(dead_code)]
    pub holder_description: Option<String>,
    pub is_open: bool,
    #[serde(default)]
    pub owner_client_id: Option<String>,
    pub writer_client_id: Option<String>,
    pub reader_count: usize,
    #[serde(default)]
    #[allow(dead_code)]
    pub reader_client_ids: Vec<String>,
    #[serde(default)]
    pub baud_rate: u32,
    #[serde(default)]
    #[allow(dead_code)]
    pub started_at: f64,
    #[serde(default)]
    pub session_age_seconds: f64,
    #[serde(default)]
    #[allow(dead_code)]
    pub last_activity_at: f64,
    #[serde(default)]
    pub last_activity_age_seconds: f64,
    #[serde(default)]
    #[allow(dead_code)]
    pub last_read_at: Option<f64>,
    #[serde(default)]
    pub last_read_age_seconds: Option<f64>,
    #[serde(default)]
    #[allow(dead_code)]
    pub last_write_at: Option<f64>,
    #[serde(default)]
    pub last_write_age_seconds: Option<f64>,
    #[serde(default)]
    pub total_bytes_read: u64,
    #[serde(default)]
    pub total_bytes_written: u64,
    #[serde(default)]
    pub clients: Vec<SerialClientLockInfo>,
}

#[derive(Debug, Deserialize)]
pub struct SerialClientLockInfo {
    pub client_id: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub process_alive: Option<bool>,
    #[serde(default)]
    pub exe: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub argv: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct PendingSerialAttachInfo {
    pub id: u64,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub port: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub started_at: f64,
    #[serde(default)]
    pub age_seconds: f64,
}

#[derive(Debug, Deserialize)]
pub struct ProjectLockInfo {
    pub project_dir: String,
    pub is_held: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct ClearLocksRequest {
    #[serde(default)]
    pub serial: bool,
    #[serde(default)]
    pub stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize)]
pub struct ClearLocksResponse {
    #[allow(dead_code)]
    pub success: bool,
    pub cleared_count: usize,
    #[serde(default)]
    pub cleared_project_count: usize,
    #[serde(default)]
    pub cleared_serial_count: usize,
    #[serde(default)]
    pub cleared_serial_sessions: Vec<String>,
    #[serde(default)]
    pub refused: Vec<String>,
    pub message: String,
}

#[derive(Debug, Deserialize)]
pub struct CacheStatsResponse {
    pub success: bool,
    pub archive_bytes: u64,
    pub installed_bytes: u64,
    pub total_bytes: u64,
    pub entry_count: i64,
    pub high_watermark: u64,
    pub low_watermark: u64,
    pub archive_budget: u64,
    #[serde(default)]
    #[allow(dead_code)]
    pub installed_budget: u64,
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GcResponse {
    pub success: bool,
    pub installed_evicted: u64,
    pub installed_bytes_freed: u64,
    pub archives_evicted: u64,
    pub archive_bytes_freed: u64,
    pub total_bytes_freed: u64,
    #[serde(default)]
    pub orphan_files_removed: usize,
    #[serde(default)]
    pub orphan_rows_cleaned: usize,
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct HealthResponseFull {
    #[allow(dead_code)]
    pub status: String,
    pub uptime_seconds: f64,
    pub version: String,
    pub pid: u32,
    #[serde(default)]
    pub source_mtime: f64,
    /// Image the daemon runs from; absent on daemons that predate
    /// FastLED/fbuild#1476.
    #[serde(default)]
    pub source_exe: Option<String>,
    /// Whether the running-process broker launched the daemon; absent on
    /// daemons that predate FastLED/fbuild#1476.
    #[serde(default)]
    pub launched_by_broker: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ImageHashResponse {
    pub pid: u32,
    pub blake3: String,
}

#[derive(Debug, Deserialize)]
pub struct DeviceListResponse {
    #[allow(dead_code)]
    pub success: bool,
    pub devices: Vec<DeviceInfoResponse>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct DeviceInfoResponse {
    pub port: String,
    pub device_id: Option<String>,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    /// Pretty USB vendor name resolved by the daemon from FastLED/boards.
    /// `None` for non-USB ports.
    #[serde(default)]
    pub vendor_name: Option<String>,
    /// Pretty USB product name (same provenance as `vendor_name`).
    #[serde(default)]
    pub product_name: Option<String>,
    /// `true` for CDC-ACM, `false` for a USB-serial bridge, `None` for
    /// unknown or older daemons that did not report the field.
    #[serde(default)]
    pub is_cdc: Option<bool>,
    #[serde(default)]
    pub serial_number: Option<String>,
    #[serde(default)]
    pub previous_port: Option<String>,
    pub description: String,
    #[serde(default)]
    pub available_for_exclusive: bool,
    #[serde(default)]
    pub exclusive_lease: Option<DeviceLeaseInfoResponse>,
    #[serde(default)]
    pub monitor_count: usize,
}

#[derive(Debug, Deserialize)]
pub struct DeviceStatusResponse {
    pub success: bool,
    pub port: String,
    pub device_id: String,
    pub description: String,
    #[serde(default)]
    pub vid: Option<u16>,
    #[serde(default)]
    pub pid: Option<u16>,
    /// Pretty USB vendor name resolved by the daemon. `None` for
    /// bluetooth/PCI/unknown serials.
    #[serde(default)]
    pub vendor_name: Option<String>,
    /// Pretty USB product name (same provenance as `vendor_name`).
    #[serde(default)]
    pub product_name: Option<String>,
    /// `true` for CDC-ACM, `false` for a USB-serial bridge, `None` for
    /// unknown or older daemons that did not report the field.
    #[serde(default)]
    pub is_cdc: Option<bool>,
    #[serde(default)]
    pub serial_number: Option<String>,
    #[serde(default)]
    pub previous_port: Option<String>,
    pub is_connected: bool,
    pub available_for_exclusive: bool,
    pub exclusive_holder: Option<String>,
    #[serde(default)]
    pub exclusive_lease: Option<DeviceLeaseInfoResponse>,
    pub monitor_count: usize,
    #[serde(default)]
    pub monitor_leases: Vec<DeviceLeaseInfoResponse>,
}

/// The process a lease request is made for.
#[derive(Debug, Clone, Serialize)]
pub struct LeaseOwnerClaim {
    pub pid: u32,
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DeviceLeaseRequest<'a> {
    pub lease_type: &'a str,
    pub description: &'a str,
    pub track_serial: bool,
    pub ttl_seconds: Option<std::num::NonZeroU32>,
    pub owner: &'a LeaseOwnerClaim,
}

#[derive(Debug, Serialize)]
pub struct DeviceReleaseRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<&'a LeaseOwnerClaim>,
    pub force: bool,
}

#[derive(Debug, Serialize)]
pub struct DevicePreemptRequest<'a> {
    pub reason: &'a str,
    pub description: &'a str,
    pub ttl_seconds: Option<std::num::NonZeroU32>,
    pub owner: &'a LeaseOwnerClaim,
}

#[derive(Debug, Deserialize)]
pub struct DeviceLeaseResponse {
    pub success: bool,
    pub lease_id: Option<String>,
    #[allow(dead_code)]
    pub lease_type: Option<String>,
    pub message: String,
    #[serde(default)]
    pub conflict: Option<DeviceLeaseConflictResponse>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceLeaseInfoResponse {
    pub lease_id: String,
    pub client_id: String,
    pub lease_type: String,
    pub description: String,
    pub acquired_at: f64,
    #[serde(default)]
    pub track_serial: bool,
    #[serde(default)]
    pub expires_at: Option<f64>,
    /// `None` for a lease granted before leases recorded their owner.
    #[serde(default)]
    pub owner: Option<LeaseOwnerResponse>,
}

/// The process that holds a lease, as recorded by the daemon.
#[derive(Debug, Clone, Deserialize)]
pub struct LeaseOwnerResponse {
    pub pid: u32,
    #[serde(default)]
    pub process: Option<String>,
    pub cwd: String,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DeviceLeaseConflictResponse {
    pub port: String,
    pub device_id: String,
    pub description: String,
    pub holder: DeviceLeaseInfoResponse,
}

#[derive(Debug, Deserialize)]
pub struct DeviceAdmitResponse {
    pub success: bool,
    pub message: String,
}

#[derive(Debug, Deserialize)]
pub struct DevicePolicyResponse {
    pub success: bool,
    pub require_lease: bool,
    pub message: String,
}

#[derive(Debug, Deserialize)]
pub struct DeviceReleaseResponse {
    pub success: bool,
    #[allow(dead_code)]
    pub released_count: usize,
    pub message: String,
}

#[derive(Debug, Deserialize)]
pub struct DevicePreemptResponse {
    pub success: bool,
    pub lease_id: Option<String>,
    /// The lease that was taken over, if the board had one.
    #[serde(default)]
    pub preempted: Option<DeviceLeaseInfoResponse>,
    pub message: String,
}

/// `POST /api/reset` request.
///
/// Sent by `fbuild reset` so the daemon, not the CLI, opens the port and the
/// exclusive device-lease admission runs first (FastLED/fbuild#2151).
#[derive(Debug, Clone, Serialize)]
pub struct ResetRequest {
    /// Resolved serial node (`/dev/ttyACM1`, `COM9`).
    pub port: String,
    /// Board id from `platformio.ini`; selects the platform-specific reset
    /// sequence inside the daemon. `None` falls back to a generic DTR toggle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    /// Exclusive lease id this workflow holds. Omitting it while another
    /// client holds the lease is refused by the daemon (status 409).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
    #[serde(default)]
    pub verbose: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_deploy_request(shrink: Option<&str>, prebuilt_libs: Option<&str>) -> DeployRequest {
        DeployRequest {
            build_dir_override: None,
            project_dir: "/tmp/p".to_string(),
            environment: Some("esp32s3".to_string()),
            port: None,
            lease_id: None,
            lease_wait_ms: 0,
            protocol: None,
            transport: None,
            monitor_after: false,
            skip_build: false,
            clean_build: false,
            clean_all: false,
            verbose: false,
            monitor_timeout: None,
            monitor_halt_on_error: None,
            monitor_halt_on_success: None,
            monitor_expect: None,
            monitor_show_timestamp: true,
            baud_rate: None,
            no_probe_rs: false,
            skip_flash_size_preflight: false,
            to: None,
            emulator: None,
            target: None,
            qemu: false,
            qemu_timeout: 30,
            request_id: None,
            caller_pid: None,
            caller_cwd: None,
            src_dir: None,
            caller_path: None,
            output_dir: None,
            pio_env: BTreeMap::new(),
            usb_recovery_policy: fbuild_core::usb::UsbRecoveryPolicy::Default,
            shrink: shrink.map(str::to_string),
            prebuilt_libs: prebuilt_libs.map(str::to_string),
        }
    }

    fn sample_test_emu_request(
        shrink: Option<&str>,
        prebuilt_libs: Option<&str>,
    ) -> TestEmuRequest {
        TestEmuRequest {
            build_dir_override: None,
            project_dir: "/tmp/p".to_string(),
            environment: Some("esp32s3".to_string()),
            verbose: false,
            timeout: None,
            halt_on_error: None,
            halt_on_success: None,
            expect: None,
            emulator: None,
            show_timestamp: true,
            request_id: None,
            caller_pid: None,
            caller_cwd: None,
            pio_env: BTreeMap::new(),
            shrink: shrink.map(str::to_string),
            prebuilt_libs: prebuilt_libs.map(str::to_string),
        }
    }

    #[test]
    fn deploy_request_shrink_and_prebuilt_libs_round_trip() {
        let req = sample_deploy_request(Some("printf"), Some("disabled"));
        let wire = serde_json::to_string(&req).unwrap();
        assert!(wire.contains("\"shrink\":\"printf\""));
        assert!(wire.contains("\"prebuilt_libs\":\"disabled\""));

        let decoded: DeployRequest = serde_json::from_str(&wire).unwrap();
        assert_eq!(decoded.shrink.as_deref(), Some("printf"));
        assert_eq!(decoded.prebuilt_libs.as_deref(), Some("disabled"));
    }

    #[test]
    fn deploy_request_deserializes_without_shrink_and_prebuilt_libs() {
        let req = sample_deploy_request(None, None);
        let wire = serde_json::to_string(&req).unwrap();
        assert!(!wire.contains("\"shrink\""));
        assert!(!wire.contains("\"prebuilt_libs\""));

        let decoded: DeployRequest = serde_json::from_str(&wire).unwrap();
        assert!(decoded.shrink.is_none());
        assert!(decoded.prebuilt_libs.is_none());
    }

    #[test]
    fn test_emu_request_shrink_and_prebuilt_libs_round_trip() {
        let req = sample_test_emu_request(Some("safe"), Some("core"));
        let wire = serde_json::to_string(&req).unwrap();
        assert!(wire.contains("\"shrink\":\"safe\""));
        assert!(wire.contains("\"prebuilt_libs\":\"core\""));

        let decoded: TestEmuRequest = serde_json::from_str(&wire).unwrap();
        assert_eq!(decoded.shrink.as_deref(), Some("safe"));
        assert_eq!(decoded.prebuilt_libs.as_deref(), Some("core"));
    }

    #[test]
    fn test_emu_request_deserializes_without_shrink_and_prebuilt_libs() {
        let req = sample_test_emu_request(None, None);
        let wire = serde_json::to_string(&req).unwrap();
        assert!(!wire.contains("\"shrink\""));
        assert!(!wire.contains("\"prebuilt_libs\""));

        let decoded: TestEmuRequest = serde_json::from_str(&wire).unwrap();
        assert!(decoded.shrink.is_none());
        assert!(decoded.prebuilt_libs.is_none());
    }
}
