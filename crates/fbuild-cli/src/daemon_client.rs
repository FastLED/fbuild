//! HTTP client for communicating with the fbuild daemon.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::{Mutex, OnceLock};

use futures::StreamExt;
use running_process::broker::adopt::{AdoptError, AsyncBrokerSession, OwnedConnectRequest};
use running_process::broker::client::RefusalKind;
use serde::Serialize;

#[cfg(test)]
mod tests;

mod identity;
mod liveness;
mod ndjson;
mod restart_diag;
mod spawn_watch;
mod startup_log;
mod types;
pub use identity::warn_if_daemon_identity_mismatch;
pub use types::*;

/// Fixed wall-clock cap on long daemon operations, now used only against a
/// daemon too old to report progress (FastLED/fbuild#844). Current daemons
/// are judged by [`liveness`]: a request keeps waiting while the daemon makes
/// progress and fails only after a load-scaled stall window with none.
const LONG_OPERATION_TIMEOUT: std::time::Duration = fbuild_core::time::DAEMON_LONG_OP_TIMEOUT;

/// Transport-level ceiling for a long operation's HTTP request. Far beyond
/// any real build; hang detection is the liveness watchdog's job, this only
/// stops a lost socket from pinning the CLI forever.
const OPERATION_REQUEST_CEILING: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Ceiling for a reset request. The daemon bounds its own reset at a 10 s
/// hard deadline (wedged USB CDC driver) and answers 504, so this only stops a
/// lost socket from pinning the CLI.
const RESET_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Percent-encode a port name for use in a URL path segment.
fn encode_port(port: &str) -> String {
    port.replace('%', "%25").replace('/', "%2F")
}

/// Apply one decoded stream event: echo its log/status line and capture a
/// `result` event as the operation's answer.
fn apply_stream_event(event: StreamEvent, final_response: &mut Option<OperationResponse>) {
    match event.event_type.as_str() {
        "log" => {
            if let Some(msg) = event.message {
                if msg.starts_with("WARNING:") {
                    crate::output::visible_warning(msg);
                } else {
                    crate::output::result(msg);
                }
            }
        }
        "status" => {
            if let Some(msg) = stream_status_message(&event) {
                crate::output::diagnostic(msg);
            }
        }
        "result" => {
            *final_response = Some(OperationResponse {
                usb_recovery: None,
                success: event.success.unwrap_or(false),
                request_id: event.request_id.unwrap_or_default(),
                message: event.message.unwrap_or_default(),
                exit_code: event.exit_code.unwrap_or(1),
                output_file: event.output_file,
                output_dir: event.output_dir,
                launch_url: None,
                stdout: None,
                stderr: None,
            });
        }
        _ => {}
    }
}

fn stream_status_message(event: &StreamEvent) -> Option<String> {
    event
        .dependency_install
        .as_ref()
        .map(|status| match status.version.as_deref() {
            Some(version) => format!("{} {}: {}", status.name, version, status.message),
            None => format!("{}: {}", status.name, status.message),
        })
        .or_else(|| event.message.clone())
        .or_else(|| {
            event.current_operation.as_ref().map(|op| {
                if event.operation_in_progress.unwrap_or(false) {
                    format!("daemon busy: {}", op)
                } else {
                    op.clone()
                }
            })
        })
}

pub(crate) fn daemon_cache_identity_error(info: &DaemonInfoResponse) -> Option<String> {
    let expected = fbuild_paths::running_process::DaemonCacheIdentity::discover();
    let expected_label = expected.label_value();
    if info.cache_identity.as_deref() != Some(expected_label.as_str()) {
        return Some(format!(
            "broker negotiated fbuild-daemon with cache identity {:?}, expected {:?}",
            info.cache_identity.as_deref(),
            expected_label
        ));
    }
    let expected_schema = fbuild_paths::running_process::CACHE_SCHEMA_VERSION;
    if info.cache_schema_version != Some(expected_schema) {
        return Some(format!(
            "broker negotiated fbuild-daemon with cache schema {:?}, expected {}",
            info.cache_schema_version, expected_schema
        ));
    }
    None
}

/// Return the current process PID and working directory for request auditing.
pub fn caller_info() -> (Option<u32>, Option<String>) {
    let pid = Some(std::process::id());
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().to_string());
    (pid, cwd)
}

/// Capture this caller's selected build root for the request, including fallback.
pub fn capture_build_root(project_dir: &str) -> Option<String> {
    Some(
        fbuild_paths::get_project_build_root(std::path::Path::new(project_dir))
            .to_string_lossy()
            .into_owned(),
    )
}

pub fn capture_src_dir() -> Option<String> {
    std::env::var("PLATFORMIO_SRC_DIR")
        .ok()
        .filter(|dir| !dir.is_empty())
}

/// Snapshot caller `PLATFORMIO_*` variables for the daemon request.
pub fn capture_pio_env() -> BTreeMap<String, String> {
    std::env::vars()
        .filter(|(k, _)| k.starts_with("PLATFORMIO_"))
        .collect()
}

/// Snapshot caller `PLATFORMIO_*` variables, plus every `${sysenv.<VAR>}`
/// variable the project's `platformio.ini` (and its `extra_configs`) references.
///
/// A persistent daemon does not inherit this caller's shell, so an unreferenced
/// variable is never forwarded: only the names the project actually asks for
/// travel over HTTP, keeping unrelated caller secrets out of daemon requests
/// (FastLED/fbuild#2389).
pub fn capture_pio_env_for_project(project_dir: &str) -> BTreeMap<String, String> {
    let mut env = capture_pio_env();
    let ini_path = std::path::Path::new(project_dir).join("platformio.ini");
    let names = match fbuild_config::sysenv_refs::referenced_sysenv_vars_in_ini(&ini_path) {
        Ok(names) => names,
        Err(error) => {
            // A missing/unparsable ini is the build's own error to report; env
            // forwarding must never be the thing that fails a request.
            tracing::debug!("not forwarding ${{sysenv.*}} vars: {error}");
            return env;
        }
    };
    if names.is_empty() {
        return env;
    }
    let caller_env: BTreeMap<String, String> = std::env::vars().collect();
    env.extend(fbuild_config::sysenv_refs::forward_referenced_sysenv_vars(
        &names,
        &caller_env,
    ));
    env
}

pub fn runtime_diagnostic() -> String {
    let exe = fbuild_core::platform::executable::current_image()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<unknown>".to_string());
    let daemon_exe = daemon_executable_hint();
    let running_process = last_daemon_acquisition()
        .map(|a| a.summary())
        .unwrap_or_else(|| {
            fbuild_paths::running_process::running_process_adoption_summary().to_string()
        });
    format!(
        "fbuild executable: {}\nfbuild version: {}\nfbuild-daemon executable: {}\ndaemon endpoint: {}\nrunning-process broker: {}",
        exe,
        env!("CARGO_PKG_VERSION"),
        daemon_exe,
        fbuild_paths::get_daemon_url(),
        running_process
    )
}

#[derive(Debug, Clone)]
pub enum DaemonAcquisition {
    BrokerNegotiated {
        endpoint: String,
        daemon_version: Option<String>,
    },
    DirectFallback {
        reason: String,
    },
    DisabledDirectFallback,
}

impl DaemonAcquisition {
    pub fn mode(&self) -> &'static str {
        match self {
            Self::BrokerNegotiated { .. } => "broker-negotiated",
            Self::DirectFallback { .. } => "direct-fallback",
            Self::DisabledDirectFallback => "disabled",
        }
    }

    pub fn endpoint(&self) -> Option<&str> {
        match self {
            Self::BrokerNegotiated { endpoint, .. } => Some(endpoint.as_str()),
            _ => None,
        }
    }

    pub fn daemon_version(&self) -> Option<&str> {
        match self {
            Self::BrokerNegotiated { daemon_version, .. } => daemon_version.as_deref(),
            _ => None,
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::DirectFallback { reason } => Some(reason.as_str()),
            _ => None,
        }
    }

    fn summary(&self) -> String {
        match self {
            Self::BrokerNegotiated {
                endpoint,
                daemon_version,
            } => format!(
                "broker-negotiated daemon{} at {}",
                daemon_version
                    .as_deref()
                    .map(|v| format!(" version {v}"))
                    .unwrap_or_default(),
                endpoint
            ),
            Self::DirectFallback { reason } => format!("direct daemon fallback ({reason})"),
            Self::DisabledDirectFallback => {
                "direct daemon fallback (RUNNING_PROCESS_DISABLE=1)".to_string()
            }
        }
    }
}

static LAST_DAEMON_ACQUISITION: OnceLock<Mutex<Option<DaemonAcquisition>>> = OnceLock::new();

fn record_daemon_acquisition(acquisition: DaemonAcquisition) {
    tracing::info!("daemon acquisition: {}", acquisition.summary());
    let slot = LAST_DAEMON_ACQUISITION.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(acquisition);
    }
}

pub fn last_daemon_acquisition() -> Option<DaemonAcquisition> {
    LAST_DAEMON_ACQUISITION
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|guard| guard.clone()))
}

fn daemon_executable_hint() -> String {
    let Ok(candidates) =
        fbuild_core::platform::executable::current_image_sibling_candidates("fbuild-daemon")
    else {
        return "fbuild-daemon".to_string();
    };
    for candidate in candidates {
        if candidate.exists() {
            return candidate.display().to_string();
        }
    }
    "fbuild-daemon".to_string()
}

/// HTTP client for the fbuild daemon.
pub struct DaemonClient {
    base_url: String,
    client: reqwest::Client,
}

impl DaemonClient {
    pub fn new() -> Self {
        // FastLED/fbuild#844 + #2640: use the shared loopback HTTP bridge with
        // `.no_proxy()` and a tight connect timeout (150ms) so probes against
        // a closed loopback port fail fast on Windows instead of waiting ~2s
        // for Windows TCP SYN retransmits to hit SHORT_HTTP_TIMEOUT.
        let client = fbuild_core::http::loopback_client().clone();
        Self {
            base_url: fbuild_paths::get_daemon_url(),
            client,
        }
    }

    /// Construct a client targeting an explicit port, bypassing the normal
    /// endpoint-key port resolution in [`fbuild_paths::get_daemon_url`].
    ///
    /// Used by the legacy/rollout sweep in `fbuild clean cache`
    /// (FastLED/fbuild#1159) to probe and shut down other live
    /// `fbuild-daemon` processes discovered via `daemon-*.port` files, which
    /// may not be at this process's own resolved endpoint.
    pub fn with_port(port: u16) -> Self {
        let client = fbuild_core::http::loopback_client().clone();
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            client,
        }
    }

    pub fn websocket_url(&self, path: &str) -> String {
        let scheme = if self.base_url.starts_with("https://") {
            "wss://"
        } else {
            "ws://"
        };
        let host = self
            .base_url
            .strip_prefix("https://")
            .or_else(|| self.base_url.strip_prefix("http://"))
            .unwrap_or(&self.base_url);
        format!("{scheme}{host}{path}")
    }

    /// Check if the daemon is healthy.
    pub async fn health(&self) -> bool {
        self.client
            .get(format!("{}/health", self.base_url))
            .timeout(fbuild_core::time::SHORT_HTTP_TIMEOUT)
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    /// Wait until the daemon answers `/health` successfully.
    ///
    /// FastLED/fbuild#1480: waits `base` for a daemon that does not answer,
    /// but keeps waiting (up to
    /// [`fbuild_core::daemon_health::STARTING_BUDGET`]) while one reports
    /// `starting`, so a slow but healthy start is not reported as a failure
    /// (FastLED/fbuild#1462). Says once on stderr what it is waiting for when
    /// the start is slow enough to notice.
    ///
    /// A daemon still `starting` when the wait ends is stuck: returns an error
    /// naming its phase rather than letting the caller respawn, since a new
    /// daemon would only yield to it and wait again.
    pub async fn wait_until_healthy(&self, base: std::time::Duration) -> fbuild_core::Result<bool> {
        let mut announced = false;
        let outcome = fbuild_core::daemon_health::wait_until_healthy(
            &self.client,
            &format!("{}/health", self.base_url),
            base,
            fbuild_core::time::SHORT_HTTP_TIMEOUT,
            |phase, waited| {
                if !announced && waited >= STARTING_NOTICE_AFTER {
                    announced = true;
                    crate::output::diagnostic(format!(
                        "fbuild daemon is still starting (phase: {}, {:.0}s so far); waiting...",
                        phase.unwrap_or("unknown"),
                        waited.as_secs_f64()
                    ));
                }
            },
        )
        .await;
        match outcome {
            fbuild_core::daemon_health::WaitOutcome::Healthy => Ok(true),
            fbuild_core::daemon_health::WaitOutcome::TimedOut {
                last: fbuild_core::daemon_health::DaemonHealth::Starting { phase },
            } => Err(fbuild_core::FbuildError::DaemonError(format!(
                "fbuild daemon at {} is still starting (phase: {}) after {}s. \
                 This is a daemon problem, not a defect in the code being built — \
                 no compilation was attempted. See the daemon log at {}.",
                self.base_url,
                phase.as_deref().unwrap_or("unknown"),
                fbuild_core::daemon_health::STARTING_BUDGET.as_secs(),
                fbuild_paths::get_daemon_log_file().display()
            ))),
            fbuild_core::daemon_health::WaitOutcome::TimedOut { .. } => Ok(false),
        }
    }

    /// Get full health response including source_mtime for stale detection.
    pub async fn health_full(&self) -> Option<HealthResponseFull> {
        self.client
            .get(format!("{}/health", self.base_url))
            .timeout(fbuild_core::time::SHORT_HTTP_TIMEOUT)
            .send()
            .await
            .ok()?
            .json::<HealthResponseFull>()
            .await
            .ok()
    }

    /// Fetch the daemon's loaded image digest only when mtimes disagree.
    async fn image_hash(&self) -> Option<ImageHashResponse> {
        self.client
            .get(format!("{}/api/daemon/image-hash", self.base_url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json::<ImageHashResponse>()
            .await
            .ok()
    }

    /// List connected devices.
    pub async fn list_devices(&self, refresh: bool) -> fbuild_core::Result<DeviceListResponse> {
        let url = if refresh {
            format!("{}/api/devices/list?refresh=true", self.base_url)
        } else {
            format!("{}/api/devices/list", self.base_url)
        };
        let resp = self
            .client
            .post(&url)
            .json(&serde_json::json!({}))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {}", e)))?;

        resp.json::<DeviceListResponse>()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("invalid response: {}", e)))
    }

    /// Send a build request (non-streaming, returns full response at end).
    pub async fn build(&self, req: &BuildRequest) -> fbuild_core::Result<OperationResponse> {
        // Non-streaming build is used by API/MCP callers. It can legitimately
        // wait behind another client's global package/toolchain/sidecar
        // install; the liveness watchdog in `post_operation` still fails a
        // daemon that stops making progress (FastLED/fbuild#810).
        self.post_operation("/api/build", req).await
    }

    /// Send a streaming build request. Prints log lines in real-time,
    /// returns the final `OperationResponse` when the build completes.
    pub async fn build_streaming(
        &self,
        req: &BuildRequest,
    ) -> fbuild_core::Result<OperationResponse> {
        // The stream prints its own status lines, so stage changes are not
        // echoed again here; the watchdog only judges liveness.
        liveness::await_with_liveness(
            self.build_streaming_inner(req),
            || self.progress_sample(),
            &liveness::LivenessPolicy::from_env(LONG_OPERATION_TIMEOUT),
            |_| {},
        )
        .await
    }

    async fn build_streaming_inner(
        &self,
        req: &BuildRequest,
    ) -> fbuild_core::Result<OperationResponse> {
        let resp = self
            .client
            .post(format!("{}/api/build", self.base_url))
            .json(req)
            .timeout(OPERATION_REQUEST_CEILING)
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {}", e)))?;

        // If the daemon returned a non-success status, the body is regular JSON
        // (not NDJSON). Fall back to parsing it as a standard OperationResponse.
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.map_err(|e| {
                fbuild_core::FbuildError::DaemonError(format!("read error body: {}", e))
            })?;
            if let Ok(op) = serde_json::from_str::<OperationResponse>(&body) {
                return Ok(op);
            }
            return Err(fbuild_core::FbuildError::DaemonError(format!(
                "daemon returned {} — {}",
                status, body
            )));
        }

        let final_response = consume_event_stream(resp.bytes_stream()).await?;
        final_response.ok_or_else(|| {
            fbuild_core::FbuildError::DaemonError("stream ended without a result event".to_string())
        })
    }

    /// Send a deploy request.
    pub async fn deploy(&self, req: &DeployRequest) -> fbuild_core::Result<OperationResponse> {
        self.post_operation("/api/deploy", req).await
    }

    /// Send a test-emu request (build + emulator run).
    pub async fn test_emu(&self, req: &TestEmuRequest) -> fbuild_core::Result<OperationResponse> {
        self.post_operation("/api/test-emu", req).await
    }

    /// Send a reset request (FastLED/fbuild#2151).
    ///
    /// Routed through the daemon rather than toggling DTR/RTS in this
    /// process so `DeviceManager::admit_operation` runs before the port is
    /// opened: a board held by a foreign exclusive lease is refused here, and
    /// a 409 becomes an error that carries the daemon's own explanation
    /// (holder id plus both ways out) instead of a hardware-flavoured failure.
    pub async fn device_reset(&self, req: &ResetRequest) -> fbuild_core::Result<OperationResponse> {
        let resp = self
            .client
            .post(format!("{}/api/reset", self.base_url))
            .json(req)
            .timeout(RESET_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| {
                fbuild_core::FbuildError::DaemonError(format!(
                    "reset request failed: {}{}",
                    e,
                    daemon_loss_note()
                ))
            })?;

        let status = resp.status();
        let body = resp.json::<OperationResponse>().await.map_err(|e| {
            fbuild_core::FbuildError::DaemonError(format!(
                "invalid reset response (HTTP {}): {}{}",
                status.as_u16(),
                e,
                daemon_loss_note()
            ))
        })?;

        if status == reqwest::StatusCode::CONFLICT {
            return Err(fbuild_core::FbuildError::DaemonError(body.message));
        }
        Ok(body)
    }

    /// Install declared platform/framework/library dependencies without
    /// building (FastLED/fbuild#1076 Phase 1: `fbuild ide` runs this before
    /// generating clangd/editor config so a fresh checkout has headers to
    /// index).
    pub async fn install_deps(
        &self,
        req: &InstallDepsRequest,
    ) -> fbuild_core::Result<OperationResponse> {
        self.post_operation("/api/install-deps", req).await
    }

    /// Get daemon info (PID, port, uptime, etc.).
    pub async fn daemon_info(&self) -> fbuild_core::Result<DaemonInfoResponse> {
        let resp = self
            .client
            .get(format!("{}/api/daemon/info", self.base_url))
            .timeout(fbuild_core::time::SHORT_HTTP_TIMEOUT)
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {}", e)))?;

        resp.json::<DaemonInfoResponse>()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("invalid response: {}", e)))
    }

    /// Shut down the daemon.
    #[allow(dead_code)]
    pub async fn shutdown(&self) -> fbuild_core::Result<()> {
        // FastLED/fbuild#810: cap the shutdown POST so the auto-restart path
        // in `ensure_direct_daemon_running` (and `fbuild daemon stop`) can't
        // wedge if the daemon accepts the connection but never replies.
        let resp = self
            .client
            .post(format!("{}/api/daemon/shutdown", self.base_url))
            .headers(shutdown_caller_headers())
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| {
                fbuild_core::FbuildError::DaemonError(format!("shutdown failed: {}", e))
            })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(fbuild_core::FbuildError::DaemonError(format!(
                "shutdown failed with {status}: {body}"
            )));
        }
        Ok(())
    }

    /// Close admission and drain existing HTTP operations; never force-kill.
    pub async fn shutdown_gracefully(&self) -> fbuild_core::Result<()> {
        self.client
            .post(format!("{}/api/daemon/shutdown?force=true", self.base_url))
            .headers(shutdown_caller_headers())
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|error| {
                fbuild_core::FbuildError::DaemonError(format!(
                    "daemon drain request failed: {error}"
                ))
            })?
            .error_for_status()
            .map_err(|error| {
                fbuild_core::FbuildError::DaemonError(format!(
                    "daemon refused graceful drain: {error}"
                ))
            })?;
        Ok(())
    }

    /// Get lock status from the daemon.
    pub async fn lock_status(&self) -> fbuild_core::Result<LockStatusResponse> {
        let resp = self
            .client
            .get(format!("{}/api/locks/status", self.base_url))
            .timeout(fbuild_core::time::MEDIUM_HTTP_TIMEOUT)
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {}", e)))?;

        resp.json::<LockStatusResponse>()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("invalid response: {}", e)))
    }

    /// Get status for a specific device.
    pub async fn device_status(&self, port: &str) -> fbuild_core::Result<DeviceStatusResponse> {
        let resp = self
            .client
            .get(format!(
                "{}/api/devices/{}/status",
                self.base_url,
                encode_port(port)
            ))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {}", e)))?;

        resp.json::<DeviceStatusResponse>()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("invalid response: {}", e)))
    }

    /// Acquire a lease on a device.
    pub async fn device_lease(
        &self,
        port: &str,
        request: &DeviceLeaseRequest<'_>,
    ) -> fbuild_core::Result<DeviceLeaseResponse> {
        let resp = self
            .client
            .post(format!(
                "{}/api/devices/{}/lease",
                self.base_url,
                encode_port(port)
            ))
            .json(request)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {}", e)))?;

        resp.json::<DeviceLeaseResponse>()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("invalid response: {}", e)))
    }

    /// Ask whether this process may open a port itself.
    pub async fn device_admit(
        &self,
        port: &str,
        lease_id: Option<&str>,
    ) -> fbuild_core::Result<DeviceAdmitResponse> {
        let path = format!("devices/{}/admit", encode_port(port));
        self.device_call(&path, Some(serde_json::json!({"lease_id": lease_id})))
            .await
    }

    /// Read (`None`) or change whether a board may be used without a lease.
    pub async fn device_policy(
        &self,
        require_lease: Option<bool>,
    ) -> fbuild_core::Result<DevicePolicyResponse> {
        let body = require_lease.map(|on| serde_json::json!({"require_lease": on}));
        self.device_call("devices/policy", body).await
    }

    /// POST `body` to `/api/<path>`, or GET it without one.
    async fn device_call<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> fbuild_core::Result<T> {
        let url = format!("{}/api/{path}", self.base_url);
        let request = match body {
            Some(body) => self.client.post(url).json(&body),
            None => self.client.get(url),
        };
        request
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {e}")))?
            .json()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("invalid response: {e}")))
    }

    /// Release a lease on a device.
    pub async fn device_release(
        &self,
        port: &str,
        request: &DeviceReleaseRequest<'_>,
    ) -> fbuild_core::Result<DeviceReleaseResponse> {
        let resp = self
            .client
            .post(format!(
                "{}/api/devices/{}/release",
                self.base_url,
                encode_port(port)
            ))
            .json(request)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {}", e)))?;

        resp.json::<DeviceReleaseResponse>()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("invalid response: {}", e)))
    }

    /// Preempt (forcibly take) a device.
    pub async fn device_preempt(
        &self,
        port: &str,
        request: &DevicePreemptRequest<'_>,
    ) -> fbuild_core::Result<DevicePreemptResponse> {
        let resp = self
            .client
            .post(format!(
                "{}/api/devices/{}/preempt",
                self.base_url,
                encode_port(port)
            ))
            .json(request)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {}", e)))?;

        resp.json::<DevicePreemptResponse>()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("invalid response: {}", e)))
    }

    /// Clear stale locks on the daemon.
    pub async fn clear_locks(&self) -> fbuild_core::Result<ClearLocksResponse> {
        self.clear_locks_with(&ClearLocksRequest::default()).await
    }

    /// Clear stale locks on the daemon with targeting options.
    pub async fn clear_locks_with(
        &self,
        request: &ClearLocksRequest,
    ) -> fbuild_core::Result<ClearLocksResponse> {
        let resp = self
            .client
            .post(format!("{}/api/locks/clear", self.base_url))
            .json(request)
            .timeout(fbuild_core::time::MEDIUM_HTTP_TIMEOUT)
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {}", e)))?;

        resp.json::<ClearLocksResponse>()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("invalid response: {}", e)))
    }

    /// Get cache statistics from the daemon.
    pub async fn cache_stats(&self) -> fbuild_core::Result<CacheStatsResponse> {
        let resp = self
            .client
            .get(format!("{}/api/cache/stats", self.base_url))
            .timeout(fbuild_core::time::MEDIUM_HTTP_TIMEOUT)
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {}", e)))?;

        resp.json::<CacheStatsResponse>()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("invalid response: {}", e)))
    }

    /// Trigger a GC run on the daemon.
    pub async fn run_gc(&self) -> fbuild_core::Result<GcResponse> {
        let resp = self
            .client
            .post(format!("{}/api/cache/gc", self.base_url))
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("request failed: {}", e)))?;

        resp.json::<GcResponse>()
            .await
            .map_err(|e| fbuild_core::FbuildError::DaemonError(format!("invalid response: {}", e)))
    }

    /// Sample the daemon's progress counter and current stage for the
    /// liveness watchdog. `None` when the daemon did not answer in time; the
    /// medium timeout leaves room for a daemon slowed by host load.
    async fn progress_sample(&self) -> Option<liveness::ProgressSample> {
        let info = self
            .client
            .get(format!("{}/api/daemon/info", self.base_url))
            .timeout(fbuild_core::time::MEDIUM_HTTP_TIMEOUT)
            .send()
            .await
            .ok()?
            .json::<DaemonInfoResponse>()
            .await
            .ok()?;
        Some(liveness::ProgressSample {
            seq: info.progress_seq,
            stage: info.current_operation,
        })
    }

    /// POST a long operation and wait for its result for as long as the
    /// daemon keeps making progress, printing each new stage it reports.
    pub(crate) async fn post_operation<T: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &T,
    ) -> fbuild_core::Result<R> {
        liveness::await_with_liveness(
            self.post_operation_request(path, body),
            || self.progress_sample(),
            &liveness::LivenessPolicy::from_env(LONG_OPERATION_TIMEOUT),
            |stage| crate::output::diagnostic(format!("fbuild daemon: {stage}")),
        )
        .await
    }

    async fn post_operation_request<T: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &T,
    ) -> fbuild_core::Result<R> {
        let request = self
            .client
            .post(format!("{}{}", self.base_url, path))
            .json(body)
            .timeout(OPERATION_REQUEST_CEILING);
        let resp = request.send().await.map_err(|e| {
            fbuild_core::FbuildError::DaemonError(format!(
                "request failed: {}{}",
                e,
                daemon_loss_note()
            ))
        })?;

        resp.json::<R>().await.map_err(|e| {
            fbuild_core::FbuildError::DaemonError(format!(
                "invalid response: {}{}",
                e,
                daemon_loss_note()
            ))
        })
    }
}

fn shutdown_caller_headers() -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    insert_shutdown_header(
        &mut headers,
        "x-fbuild-client-pid",
        std::process::id().to_string(),
    );
    if let Ok(cwd) = std::env::current_dir() {
        insert_shutdown_header(
            &mut headers,
            "x-fbuild-client-cwd",
            cwd.to_string_lossy().into_owned(),
        );
    }
    if let Ok(exe) = fbuild_core::platform::executable::current_image() {
        insert_shutdown_header(
            &mut headers,
            "x-fbuild-client-exe",
            exe.to_string_lossy().into_owned(),
        );
    }
    insert_shutdown_header(
        &mut headers,
        "x-fbuild-client-argv",
        std::env::args().collect::<Vec<_>>().join(" "),
    );
    headers
}

fn insert_shutdown_header(
    headers: &mut reqwest::header::HeaderMap,
    name: &'static str,
    value: String,
) {
    if let Ok(value) = reqwest::header::HeaderValue::from_str(&value) {
        headers.insert(reqwest::header::HeaderName::from_static(name), value);
    }
}

/// Compute the modification time of the fbuild-daemon binary on disk.
/// Decide whether the CLI should restart the running daemon it just probed.
///
/// FastLED/fbuild#1009 — arbitrate by version, not raw binary mtime:
/// - CLI **newer** than the daemon → restart (legitimate upgrade).
/// - CLI **older** than the daemon → **never** restart (an older CLI must not
///   evict a newer daemon just because its freshly-built binary has a newer
///   mtime — the exact bug #940/#1006 left open).
/// - **Same** version → restart only if the CLI's sibling daemon binary is
///   newer on disk than the running one (the dev rebuild-then-restart flow).
///
/// If either version string doesn't parse as semver, fall back to the legacy
/// mtime heuristic.
fn should_restart_daemon(
    cli_version: &str,
    daemon_version: &str,
    cli_mtime: f64,
    daemon_mtime: f64,
) -> bool {
    let newer_on_disk = cli_mtime > 0.0 && daemon_mtime > 0.0 && cli_mtime > daemon_mtime;
    match (
        semver::Version::parse(cli_version),
        semver::Version::parse(daemon_version),
    ) {
        (Ok(cli), Ok(daemon)) => match cli.cmp(&daemon) {
            std::cmp::Ordering::Greater => true,        // upgrade
            std::cmp::Ordering::Less => false,          // never evict a newer daemon
            std::cmp::Ordering::Equal => newer_on_disk, // dev rebuild
        },
        _ => newer_on_disk, // unparseable → legacy mtime behaviour
    }
}

/// Compare content only on the same-version, newer-mtime path. A daemon from
/// an older release still needs an upgrade, and a hash failure retains the
/// original conservative restart behavior.
async fn same_running_image(
    client: &DaemonClient,
    health: &HealthResponseFull,
    sibling: &restart_diag::SiblingDaemon,
    memo_dir: &std::path::Path,
) -> bool {
    let Some(path) = sibling.path.as_ref() else {
        return false;
    };
    let Some(remote) = client.image_hash().await else {
        return false;
    };
    if remote.pid != health.pid {
        return false;
    }
    let path = fbuild_core::path::NormalizedPath::new(path);
    let memo_dir = fbuild_core::path::NormalizedPath::new(memo_dir);
    let Ok(Ok(local)) = tokio::task::spawn_blocking(move || {
        fbuild_paths::executable_hash::memoized_blake3_file(path.as_path(), memo_dir.as_path())
    })
    .await
    else {
        return false;
    };
    local.to_hex().as_str() == remote.blake3
}

/// Ensure the daemon is running. Spawn it if not.
/// If the daemon binary has been updated since the running daemon started,
/// gracefully restart it (stale source detection, matching Python behavior).
pub async fn ensure_daemon_running() -> fbuild_core::Result<()> {
    if fbuild_core::platform::host::is_windows()
        && fbuild_paths::long_paths::current_resolution().is_none()
    {
        tokio::task::spawn_blocking(fbuild_paths::long_paths::initialize)
            .await
            .map_err(|error| {
                fbuild_core::FbuildError::Other(format!("path selection worker failed: {error}"))
            })??;
    }
    for attempt in 0..3 {
        crate::cli::windows_long_paths::reconcile_daemon_owner().await?;
        if !try_acquire_broker_daemon().await? {
            ensure_direct_daemon_running().await?;
        }
        if !fbuild_core::platform::host::is_windows() {
            return Ok(());
        }
        let info = DaemonClient::new().daemon_info().await?;
        let current = fbuild_paths::long_paths::probe();
        if let Some(resolution) = fbuild_paths::long_paths::current_resolution() {
            if resolution.observation.status_key() != current.status_key() {
                return Err(fbuild_core::FbuildError::DaemonError(
                    "Windows long-path setting changed during this command. Rerun it to select paths in a fresh process.".into(),
                ));
            }
        }
        if daemon_cache_identity_error(&info).is_none()
            && !crate::cli::windows_long_paths::setting_changed(
                info.long_path_support.as_ref(),
                &current,
            )
        {
            return Ok(());
        }
        if attempt < 2 {
            crate::output::visible_warning(
                "Another invocation changed Windows path settings while the daemon started. Renegotiating before submitting work.",
            );
        }
    }
    Err(fbuild_core::FbuildError::DaemonError(
        "Windows path settings are changing repeatedly. Retry when the other invocation finishes."
            .into(),
    ))
}

async fn try_acquire_broker_daemon() -> fbuild_core::Result<bool> {
    if fbuild_paths::running_process::running_process_disabled() {
        record_daemon_acquisition(DaemonAcquisition::DisabledDirectFallback);
        return Ok(false);
    }

    let broker_endpoint = match running_process::broker::doctor::default_broker_endpoint() {
        Ok(endpoint) => endpoint,
        Err(err) => {
            record_daemon_acquisition(DaemonAcquisition::DirectFallback {
                reason: format!("could not derive broker endpoint: {err}"),
            });
            return Ok(false);
        }
    };

    let request = OwnedConnectRequest::new(
        broker_endpoint,
        fbuild_paths::running_process::SERVICE_NAME,
        env!("CARGO_PKG_VERSION"),
        env!("CARGO_PKG_VERSION"),
    );

    match AsyncBrokerSession::adopt(request).await {
        Ok(session) => {
            let endpoint = session.endpoint().to_string();
            let daemon_version = session.negotiated().map(|n| n.daemon_version.clone());
            record_daemon_acquisition(DaemonAcquisition::BrokerNegotiated {
                endpoint,
                daemon_version,
            });

            let client = DaemonClient::new();
            if client
                .wait_until_healthy(std::time::Duration::from_secs(
                    startup_log::readiness_timeout_secs(),
                ))
                .await?
            {
                let info = client.daemon_info().await?;
                if let Some(err) = daemon_cache_identity_error(&info) {
                    return Err(fbuild_core::FbuildError::DaemonError(err));
                }
                return Ok(true);
            }
            Err(fbuild_core::FbuildError::DaemonError(
                "broker negotiated fbuild-daemon, but its HTTP endpoint did not become healthy"
                    .to_string(),
            ))
        }
        Err(AdoptError::BrokerDisabled) => {
            record_daemon_acquisition(DaemonAcquisition::DisabledDirectFallback);
            Ok(false)
        }
        Err(AdoptError::DisableEnv(err)) => {
            Err(fbuild_core::FbuildError::DaemonError(err.to_string()))
        }
        Err(AdoptError::Connect(err)) => {
            if broker_refusal_is_fatal(err.refusal_kind()) {
                return Err(fbuild_core::FbuildError::DaemonError(format!(
                    "running-process broker refused fbuild daemon version: {err}"
                )));
            }
            record_daemon_acquisition(DaemonAcquisition::DirectFallback {
                reason: err.to_string(),
            });
            Ok(false)
        }
        Err(AdoptError::AsyncJoin(err)) => {
            record_daemon_acquisition(DaemonAcquisition::DirectFallback {
                reason: format!("broker adoption worker failed: {err}"),
            });
            Ok(false)
        }
    }
}

fn broker_refusal_is_fatal(kind: Option<RefusalKind>) -> bool {
    matches!(
        kind,
        Some(RefusalKind::VersionUnsupported | RefusalKind::VersionBlocked)
    )
}

/// Legacy direct HTTP daemon acquisition path.
async fn ensure_direct_daemon_running() -> fbuild_core::Result<()> {
    let client = DaemonClient::new();

    // FastLED/fbuild#1480: a daemon that owns the endpoint and reports
    // `starting` is already on its way up; wait for it rather than spawning a
    // duplicate that would only yield to it.
    if matches!(
        fbuild_core::daemon_health::probe(
            &client.client,
            &format!("{}/health", client.base_url),
            fbuild_core::time::SHORT_HTTP_TIMEOUT,
        )
        .await,
        fbuild_core::daemon_health::DaemonHealth::Starting { .. }
    ) {
        client
            .wait_until_healthy(std::time::Duration::from_secs(
                startup_log::readiness_timeout_secs(),
            ))
            .await?;
    }

    let sibling = restart_diag::SiblingDaemon::discover();
    if fbuild_core::platform::host::is_windows() && client.health().await {
        let info = client.daemon_info().await?;
        if let Some(error) = daemon_cache_identity_error(&info) {
            return Err(fbuild_core::FbuildError::DaemonError(error));
        }
    }
    let restarted = match probe_running_daemon(&client, &sibling).await {
        DaemonProbe::Keep => return Ok(()),
        DaemonProbe::Restarted => true,
        DaemonProbe::NotRunning => false,
    };
    if !restarted {
        if let Some(error) = foreign_root_owner_error() {
            return Err(fbuild_core::FbuildError::DaemonError(error));
        }
    }
    let spawned_pid = start_daemon(&client).await?;
    if restarted {
        // FastLED/fbuild#1476: whichever branch `start_daemon` took (spawned,
        // adopted a concurrent start, or lost the spawn election), the daemon
        // now answering must not be one this CLI would restart again.
        warn_if_restart_did_not_take(&client, &sibling, spawned_pid).await;
    }
    Ok(())
}

/// A live daemon of another version or identity owns this cache root on a
/// port this CLI does not use. A daemon spawned now would only exit on
/// `root-owner.lock busy`, and three such spawns used to end in a misleading
/// "daemon did not become healthy" error while the owner was merely busy.
fn foreign_root_owner_error() -> Option<String> {
    let claim = fbuild_paths::daemon_ownership::read_owner_claim()?;
    let own_port = fbuild_paths::get_daemon_port();
    let live = fbuild_core::platform::process::pid_is_alive(claim.pid)
        && fbuild_core::platform::process::pid_exe_stem_matches(
            claim.pid,
            fbuild_paths::daemon_ownership::DAEMON_EXE_STEM,
        );
    (live && claim.port != own_port).then(|| foreign_root_owner_message(&claim, own_port))
}

fn foreign_root_owner_message(
    claim: &fbuild_paths::daemon_ownership::OwnerClaim,
    own_port: u16,
) -> String {
    format!(
        "the fbuild cache root is owned by another fbuild-daemon (pid {}, version {}, mode {}, \
         port {}, exe {}), which this fbuild {} cannot share; it would use port {}. \
         No compilation was attempted. Wait for that daemon's work to finish and stop it \
         (`fbuild daemon stop`), or run the same fbuild build as the client that started it.",
        claim.pid,
        claim.version,
        claim.mode,
        claim.port,
        claim.exe.display(),
        env!("CARGO_PKG_VERSION"),
        own_port
    )
}

enum DaemonProbe {
    /// A daemon is running and should be kept.
    Keep,
    /// A stale daemon was asked to shut down.
    Restarted,
    /// No daemon is answering.
    NotRunning,
}

/// Sentence to append to a "lost connection" / failed-request error, taken
/// from the daemon's own diagnostics (FastLED/fbuild#1866).
///
/// The daemon embeds `zccache`, whose lock watchdogs abort the *process* — so
/// an in-flight build or deploy reports only a dead connection. Reading the
/// holder report the watchdog writes immediately before terminating turns that
/// into an actionable verdict (cache-backend abort, not a device or build
/// fault). Empty when the daemon is alive or left nothing to attribute.
fn daemon_loss_note() -> String {
    use fbuild_core::daemon_diagnostics::{
        DEFAULT_TAIL_BYTES, DaemonLoss, diagnose, read_log_tail,
    };
    let daemon_gone = fbuild_paths::daemon_ownership::read_owner_claim()
        .is_some_and(|claim| !fbuild_core::platform::process::pid_is_alive(claim.pid));
    let log_path = fbuild_paths::get_daemon_log_file();
    let Ok(tail) = read_log_tail(&log_path, DEFAULT_TAIL_BYTES) else {
        return String::new();
    };
    let loss = diagnose(&tail);
    if loss == DaemonLoss::Unattributed && !daemon_gone {
        return String::new();
    }
    format!("\n{}", loss.explain(&log_path))
}

/// Probe the running daemon; shut it down if this CLI's sibling binary
/// supersedes it.
#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
async fn probe_running_daemon(
    client: &DaemonClient,
    sibling: &restart_diag::SiblingDaemon,
) -> DaemonProbe {
    // Check if already running
    if client.health().await {
        if let Some(health) = client.health_full().await {
            // FastLED/fbuild#1009: arbitrate by VERSION first, mtime second.
            // Never let an older-version CLI evict a newer daemon (the old
            // mtime-only check could, since a freshly-built older binary has a
            // newer mtime). Restart only on an upgrade, or a same-version dev
            // rebuild.
            if should_restart_daemon(
                env!("CARGO_PKG_VERSION"),
                &health.version,
                sibling.mtime,
                health.source_mtime,
            ) {
                if health.version == env!("CARGO_PKG_VERSION")
                    && same_running_image(
                        client,
                        &health,
                        sibling,
                        &fbuild_paths::get_daemon_dir().join("image-hashes"),
                    )
                    .await
                {
                    tracing::info!(
                        "daemon image matches sibling despite newer mtime; keeping running daemon"
                    );
                    return DaemonProbe::Keep;
                }
                // FastLED/fbuild#1476: always print both sides of the
                // comparison — a bare notice made the per-command restart
                // mode undiagnosable from CI logs.
                let acquisition = last_daemon_acquisition()
                    .map(|a| a.summary())
                    .unwrap_or_else(|| "not attempted".to_string());
                let notice = restart_diag::restart_notice(
                    &health,
                    env!("CARGO_PKG_VERSION"),
                    sibling,
                    &acquisition,
                );
                tracing::info!("{notice}");
                crate::output::diagnostic(notice);
                // RUST-037: a refused shutdown used to be discarded, and the
                // wait below then saw a healthy daemon and answered
                // `Restarted` anyway — the caller spawned a second daemon
                // against the live one (the #2640 class).
                if let Err(err) = client.shutdown().await {
                    tracing::warn!(
                        error = ?err,
                        "the running daemon did not accept the shutdown request; \
                    it may still own the port"
                    );
                }
                // Wait for it to stop
                for _ in 0..50 {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    if !client.health().await {
                        break;
                    }
                }
                // The caller spawns (or adopts) a fresh daemon next.
                return DaemonProbe::Restarted;
            }
        }
        return DaemonProbe::Keep;
    }
    DaemonProbe::NotRunning
}

/// Spawn one daemon for [`spawn_attempts`].
///
/// A spawn failure is reported and handed back as `None` while a later attempt
/// may still work; it only ends the retry as an error on the last attempt.
async fn spawn_one<F, Fut>(
    spawn: &mut F,
    attempt: usize,
    attempts: usize,
) -> fbuild_core::Result<Option<u32>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = fbuild_core::Result<u32>>,
{
    match spawn().await {
        Ok(pid) => Ok(Some(pid)),
        Err(error) => {
            tracing::warn!("daemon spawn attempt {} failed: {}", attempt + 1, error);
            if attempt + 1 >= attempts {
                Err(error)
            } else {
                Ok(None)
            }
        }
    }
}

/// Wait out one attempt and interpret what happened to the daemon it spawned.
///
/// `Some(pid)` when this call's daemon answers (`pid` is the one it spawned).
/// `None` when the attempt is over and the caller should retry: the spawned
/// daemon either never answered within its budget, or it exited before that
/// (FastLED/fbuild#2640), which `died_early` records so the final error can
/// say so.
async fn await_spawned(
    client: &DaemonClient,
    spawned_pid: u32,
    died_early: &mut bool,
) -> fbuild_core::Result<Option<u32>> {
    let readiness = startup_log::readiness_timeout_secs();
    match spawn_watch::wait_for_spawned_daemon(
        client,
        spawned_pid,
        std::time::Duration::from_secs(readiness),
    )
    .await?
    {
        spawn_watch::SpawnWait::Healthy => {
            tracing::info!("daemon started successfully (spawned pid {spawned_pid})");
            Ok(Some(spawned_pid))
        }
        spawn_watch::SpawnWait::Exited => {
            // FastLED/fbuild#2640: the daemon this CLI spawned is gone within
            // its readiness budget (it gave up on the cache-root writer lock,
            // or crashed on start). Waiting on a silent endpoint for the rest
            // of the budget cannot help, so the caller starts the next daemon
            // instead of reporting this one after ~10 s per attempt.
            *died_early = true;
            tracing::warn!("spawned daemon (pid {spawned_pid}) exited before it became healthy");
            Ok(None)
        }
        spawn_watch::SpawnWait::TimedOut => {
            tracing::warn!(
                "daemon did not become healthy within {}s after spawn",
                readiness
            );
            Ok(None)
        }
    }
}

/// What the three spawn attempts of [`start_daemon`] produced.
#[derive(Debug, Default)]
struct SpawnAttempts {
    /// The pid of a daemon that became healthy, when one did.
    healthy: Option<u32>,
    /// Whether a spawned daemon exited before its readiness budget ran out
    /// instead of answering (FastLED/fbuild#2640).
    died_early: bool,
}

/// Run the three spawn attempts of [`start_daemon`] with exponential backoff
/// (matching the Python behavior: `[0.0s, 0.5s, 2.0s]` between attempts).
///
/// `spawn` is a parameter so the retry loop can be driven by a spawner a test
/// controls: the recovery path below it retires the daemon named by the pid
/// file, which no test may do on a machine where a real daemon is running.
async fn spawn_attempts<F, Fut>(
    client: &DaemonClient,
    mut spawn: F,
) -> fbuild_core::Result<SpawnAttempts>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = fbuild_core::Result<u32>>,
{
    let backoff_delays = [0.0, 0.5, 2.0];
    let mut died_early = false;

    for (attempt, &delay) in backoff_delays.iter().enumerate() {
        if attempt > 0 {
            tracing::info!(
                "spawn attempt {}/{} (backoff {:.1}s)",
                attempt + 1,
                backoff_delays.len(),
                delay
            );
            tokio::time::sleep(std::time::Duration::from_secs_f64(delay)).await;
        }

        // FastLED/fbuild#1010 single-flight: a concurrent `fbuild` invocation
        // may have started the daemon in the interim (common in CI / parallel
        // builds). Re-check health before spawning so we adopt the existing
        // daemon instead of piling on a redundant spawn. The daemon side
        // (bind-before-heavy-init + fast yield) makes any duplicate that does
        // slip through cheap.
        if client.health().await {
            tracing::info!("adopted concurrently-started daemon");
            return Ok(SpawnAttempts::default());
        }

        let Some(spawned_pid) = spawn_one(&mut spawn, attempt, backoff_delays.len()).await? else {
            continue;
        };

        // Poll health until the readiness deadline.
        //
        // FastLED/fbuild#1208: this budget must be wall-clock, not
        // iteration-count. The previous `for _ in 0..100` with a 100ms sleep
        // was documented as "up to 10 seconds", which only holds when
        // `health()` returns immediately — true when the port is *refused*.
        // When the endpoint instead *times out* (the CLI polling a port no
        // daemon of its own version owns — e.g. a locally-built 2.5.4 CLI
        // that spawned a PATH-resolved 2.5.2 `fbuild-daemon`, since
        // `daemon_endpoint_key` hashes the crate version), each `health()`
        // burns its own ~2s request timeout. 100 iterations then took ~3.5
        // minutes per attempt and ~10 minutes across all three, with no
        // output — indistinguishable from a wedged build.
        //
        // FastLED/fbuild#1480: the budget stretches while the daemon reports
        // `starting`, so a spawned daemon that is initializing slowly (40+ s
        // of embedded zccache bring-up in #1462) is waited on instead of being
        // respawned and then reported as failed.
        if let Some(pid) = await_spawned(client, spawned_pid, &mut died_early).await? {
            return Ok(SpawnAttempts {
                healthy: Some(pid),
                died_early,
            });
        }
    }

    Ok(SpawnAttempts {
        healthy: None,
        died_early,
    })
}

/// Spawn the daemon (or adopt one a concurrent caller started). Returns the
/// pid this call spawned, or `None` when it adopted an existing daemon.
#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
async fn start_daemon(client: &DaemonClient) -> fbuild_core::Result<Option<u32>> {
    tracing::info!("daemon not running, starting...");

    // Spawn-herd election (FastLED/fbuild#1159): a fan-out of concurrent CLI
    // invocations that all observe "daemon not running" must not each spawn
    // their own daemon. Only the winner of this single-flight lock actually
    // spawns; losers wait for the winner's daemon to become healthy instead.
    let Some(_spawn_guard) = daemon_client_spawn_lock() else {
        if client
            .wait_until_healthy(std::time::Duration::from_secs(5))
            .await?
        {
            return Ok(None);
        }
        return Err(fbuild_core::FbuildError::DaemonError(
            "daemon did not become healthy while another process was spawning it".to_string(),
        ));
    };

    // Winner: `_spawn_guard` is held alive through the spawn + readiness poll
    // below so no other caller starts a redundant daemon while we're mid-spawn.

    // Daemon-log lines from here on explain a failure below (#1627).
    let spawn_started = startup_log::log_timestamp(std::time::SystemTime::now());
    let attempts = spawn_attempts(client, spawn_daemon_process).await?;
    if let Some(pid) = attempts.healthy {
        return Ok(Some(pid));
    }

    // FastLED/fbuild#1627: three failed attempts are not the end when the
    // reason is a leftover daemon from an earlier step that still owns the
    // cache root (`root-owner.lock busy`) or a wedged one that owns the
    // endpoint (#1360). #1732 explained those failures and #1734 widened the
    // readiness budget; this retires the verified dead weight and makes
    // exactly ONE final attempt, so a CI runner self-heals instead of failing
    // a release gate that then needs a manual rerun. The retirement is
    // fail-closed on process identity and never touches a daemon that
    // answers, so a parallel build on the same machine is safe.
    let mut leftover_note = String::new();
    if let Some(retired_pid) =
        crate::cli::daemon_cmd::retire_unresponsive_for_recovery(client).await
    {
        leftover_note = format!(
            "\n\nA leftover fbuild-daemon (PID {retired_pid}) was still alive while nothing \
             answered at this endpoint, so it was terminated and one final spawn attempt was \
             made (FastLED/fbuild#1627)."
        );
        match spawn_daemon_process().await {
            Ok(pid) => {
                if client
                    .wait_until_healthy(std::time::Duration::from_secs(
                        startup_log::readiness_timeout_secs(),
                    ))
                    .await?
                {
                    tracing::info!(
                        "daemon started (pid {pid}) after retiring unresponsive PID {retired_pid}"
                    );
                    return Ok(Some(pid));
                }
            }
            Err(e) => tracing::warn!("final daemon spawn attempt after retirement failed: {e}"),
        }
    }

    let readiness_secs = startup_log::readiness_timeout_secs();
    let early_exit_note = if attempts.died_early {
        "\n\nAt least one spawned daemon exited before its readiness budget ran out \
         (its own log lines above name why), so the next attempt started earlier \
         instead of waiting on an endpoint nobody owned (FastLED/fbuild#2640)."
    } else {
        ""
    };
    Err(fbuild_core::FbuildError::DaemonError(format!(
        "daemon did not become healthy after 3 spawn attempts \
         ({readiness_secs}s each). This is a daemon problem, not a defect in the code \
         being built — no compilation was attempted.\n{}{}{}\n\nIf the daemon executable above is \
         not the one \
         you expect, that is the likely cause: the endpoint port is derived from the daemon \
         version (FastLED/fbuild#1009), so a version-mismatched daemon listens on a different \
         port than this CLI polls and can never be reached. When running a locally-built CLI, \
         build the daemon too (`soldr cargo build -p fbuild-daemon`) so a sibling binary exists \
         instead of resolving `fbuild-daemon` from PATH.{}{}",
        runtime_diagnostic(),
        wedged_daemon_hint(),
        early_exit_note,
        leftover_note,
        startup_log::startup_problems_note(&spawn_started)
    )))
}

/// Name the wedged-daemon case, but only when the evidence for it is present.
///
/// FastLED/fbuild#1360: a daemon that has grown until it stops answering
/// `/health` keeps running and keeps owning its endpoint, so every spawn
/// attempt fails and the CLI reports the result as `Compilation failed for
/// board <x>`. That sends people to read their own sketch looking for a
/// problem that is entirely ours.
///
/// Emitted only when a recorded PID is alive *and* really is an fbuild-daemon,
/// so the hint never invents a diagnosis: a missing or stale pid file, or a
/// recycled PID now owned by something else, yields nothing rather than a
/// confident wrong answer.
fn wedged_daemon_hint() -> String {
    wedged_daemon_note(crate::cli::daemon_cmd::recorded_daemon_pid())
}

/// The hint itself, split from PID discovery so the wording and the
/// say-nothing-without-evidence rule are both testable without a daemon.
fn wedged_daemon_note(live_daemon_pid: Option<u32>) -> String {
    let Some(pid) = live_daemon_pid else {
        return String::new();
    };
    format!(
        "\n\nA daemon process is still alive at PID {pid} but is not answering. That is the \
         shape of FastLED/fbuild#1360: an unresponsive daemon goes on owning the endpoint, so no \
         replacement can take it. Clear it with `fbuild daemon stop` (which terminates an \
         unresponsive daemon rather than reporting success and leaving it running), or \
         `fbuild daemon kill-all`."
    )
}

/// How long a daemon may report `starting` before the CLI says on stderr what
/// it is waiting for.
const STARTING_NOTICE_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

/// Acquire the spawn-herd single-flight lock (FastLED/fbuild#1159). Thin
/// wrapper kept local to this module so the call site above reads naturally;
/// `try_acquire_spawn_lock` itself already fails safely to `None` on lock
/// errors (never gates progress on a broken filesystem).
fn daemon_client_spawn_lock() -> Option<fbuild_paths::daemon_ownership::SpawnLockGuard> {
    fbuild_paths::daemon_ownership::try_acquire_spawn_lock()
}

/// Return the launcher PATH, accepting Windows' case-insensitive spelling.
///
/// The daemon otherwise starts from a clean user baseline, but executable
/// discovery is part of the caller's requested build environment. Retaining
/// only PATH keeps the daemon insulated from unrelated parent-process state.
fn launcher_path<I>(environment: I) -> Option<OsString>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    environment.into_iter().find_map(|(key, value)| {
        key.to_str()
            .is_some_and(|key| key.eq_ignore_ascii_case("PATH"))
            .then_some(value)
    })
}

/// Env var controlling embedded zccache checkpoint fsync durability
/// (`"none"` skips fsync barriers on disposable CI caches; FastLED/fbuild#2391).
pub(crate) const ZCCACHE_DURABILITY_ENV: &str = "ZCCACHE_DURABILITY";

/// zccache's cache-hit delivery override (`reflink` / `link` / `copy`).
/// Embedded zccache reads it when the service starts, so the CLI's scrubbed
/// daemon spawn silently dropped it (FastLED/fbuild#2392).
pub(crate) const ZCCACHE_MODE_ENV: &str = "ZCCACHE_MODE";

/// zccache's lock-holder watchdog operator kill switch (`off`) — the
/// `SOLDR_LOCK_WATCHDOG` counterpart for fbuild (FastLED/fbuild#1866).
pub(crate) const ZCCACHE_LOCK_WATCHDOG_ENV: &str = "ZCCACHE_LOCK_WATCHDOG";

/// The explicit operator controls that survive the CLI's scrubbed daemon
/// spawn (FastLED/fbuild#2392). `ZCCACHE_CACHE_DIR` / `ZCCACHE_SCOPE` stay
/// out deliberately: a caller's shell must not redirect the daemon's
/// managed `<fbuild_root>/zccache/` store.
const FORWARDED_ZCCACHE_CONTROLS: [&str; 3] = [
    ZCCACHE_DURABILITY_ENV,
    ZCCACHE_MODE_ENV,
    ZCCACHE_LOCK_WATCHDOG_ENV,
];

/// Collect the explicit caller environment controls to forward into the
/// scrubbed daemon environment.
///
/// Preserves every `FBUILD_*` variable plus the allowlisted zccache operator
/// controls (matching case-insensitively for Windows parity) while excluding
/// unrelated lineage markers inherited by the CLI (for example `CLUD_*` and
/// `RUNNING_PROCESS_*`).
fn forwarded_daemon_env<I>(environment: I) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    environment
        .into_iter()
        .filter(|(key, _)| {
            let upper = key.to_string_lossy().to_ascii_uppercase();
            upper.starts_with("FBUILD_") || FORWARDED_ZCCACHE_CONTROLS.contains(&upper.as_str())
        })
        .collect()
}

/// Spawn a single daemon process instance.
/// FastLED/fbuild#1476: after a restart, confirm the daemon now answering is
/// one this CLI would keep; otherwise say loudly that another launcher owns
/// the endpoint.
async fn warn_if_restart_did_not_take(
    client: &DaemonClient,
    sibling: &restart_diag::SiblingDaemon,
    spawned_pid: Option<u32>,
) {
    let Some(health) = client.health_full().await else {
        return;
    };
    if health.version == env!("CARGO_PKG_VERSION")
        && should_restart_daemon(
            env!("CARGO_PKG_VERSION"),
            &health.version,
            sibling.mtime,
            health.source_mtime,
        )
        && same_running_image(
            client,
            &health,
            sibling,
            &fbuild_paths::get_daemon_dir().join("image-hashes"),
        )
        .await
    {
        return;
    }
    if let Some(warning) =
        restart_diag::post_respawn_warning(&health, env!("CARGO_PKG_VERSION"), sibling, spawned_pid)
    {
        tracing::warn!("{warning}");
        crate::output::diagnostic(warning);
    }
}

/// The daemon executable and the command that starts it.
fn daemon_command() -> fbuild_core::Result<(String, std::process::Command)> {
    // FastLED/fbuild#830: prefer a `fbuild-daemon` binary sitting next
    // to the current `fbuild` CLI binary. The previous bare-name spawn
    // delegated entirely to the OS PATH lookup, which on Windows could
    // pick up a stale global `%USERPROFILE%\.local\bin\fbuild-daemon.exe`
    // from an older system-wide install — leaving a venv-installed CLI
    // (e.g. 2.3.13) restarting a 2.2.27 daemon binary and silently
    // diverging the user's environment from the version they think
    // they're testing. `daemon_executable_hint()` already does the
    // sibling-binary discovery; reuse it so spawn and the info / status
    // surfaces agree on which binary is in play. Falls back to the bare
    // name (and thus PATH) when no sibling is found.
    let daemon_exe = daemon_executable_hint();
    // allow-direct-spawn: daemon must outlive the CLI; see INTENTIONALLY DETACHED comment below.
    let mut cmd = fbuild_core::platform::process::command(&daemon_exe);
    let baseline = running_process::environment::user_baseline_environment().map_err(|error| {
        fbuild_core::FbuildError::DaemonError(format!(
            "failed to construct daemon user environment: {error}"
        ))
    })?;
    cmd.env_clear().envs(baseline);
    if let Some(path) = launcher_path(std::env::vars_os()) {
        cmd.env("PATH", path);
    }
    // Preserve fbuild's documented process-level controls (plus
    // ZCCACHE_DURABILITY for disposable CI caches, FastLED/fbuild#2391) as
    // explicit daemon configuration while excluding unrelated lineage markers
    // inherited by the CLI (for example CLUD_* and RUNNING_PROCESS_*).
    cmd.envs(forwarded_daemon_env(std::env::vars_os()));
    tracing::debug!(
        "running-process broker adoption status: {}",
        fbuild_paths::running_process::running_process_adoption_summary()
    );

    if fbuild_paths::is_dev_mode() {
        cmd.arg("--dev");
    }

    // Pass the spawner's working directory so the daemon can track who spawned it
    if let Ok(cwd) = std::env::current_dir() {
        cmd.arg(format!("--spawner-cwd={}", cwd.display()));
    }

    // Propagate VIRTUAL_ENV so the daemon can find zccache from .venv
    if let Ok(venv) = std::env::var("VIRTUAL_ENV") {
        cmd.env("VIRTUAL_ENV", venv);
    }

    // FastLED/fbuild#1285: propagate the dev daemon-identity stamp this CLI
    // computed so the daemon — and through it every compiler and zccache
    // child — shares one namespace instead of colliding across checkouts.
    if let Ok(namespace) =
        std::env::var(fbuild_paths::dev_daemon_namespace::ZCCACHE_DAEMON_NAMESPACE_ENV)
    {
        cmd.env(
            fbuild_paths::dev_daemon_namespace::ZCCACHE_DAEMON_NAMESPACE_ENV,
            namespace,
        );
    }

    fbuild_paths::prepare_daemon_command(&mut cmd).map_err(|error| {
        fbuild_core::FbuildError::DaemonError(format!(
            "failed to prepare the daemon's working directory: {error}"
        ))
    })?;
    Ok((daemon_exe, cmd))
}

/// Spawn a detached daemon; returns the spawned process id.
async fn spawn_daemon_process() -> fbuild_core::Result<u32> {
    let (daemon_exe, mut cmd) = daemon_command()?;

    // Redirect stderr to log file so daemon logs are persisted
    let log_file = fbuild_paths::open_daemon_log().map_err(|e| {
        fbuild_core::FbuildError::DaemonError(format!("failed to open log file: {}", e))
    })?;

    // running-process duplicates this file into its sanitized detached-child
    // handle list; no ambient standard handle can leak into the daemon.

    // INTENTIONALLY DETACHED (FastLED/fbuild#32): the CLI spawns the
    // daemon and then exits — the daemon must survive the CLI. The
    // daemon initializes the neutral process facade so every descendant
    // dies with it. The detached helper sanitizes inherited handles and
    // starts from an empty environment plus the explicit overrides above.
    fbuild_core::platform::process::spawn_detached(
        &mut cmd,
        Some(&log_file),
        fbuild_core::platform::process::DetachedEnvironment::Clear,
    )
    .map_err(|e| {
        fbuild_core::FbuildError::DaemonError(format!(
            "failed to spawn daemon at {daemon_exe:?} (is fbuild-daemon next to the fbuild CLI or on PATH?): {}",
            e
        ))
    })
}

/// Decode the daemon's NDJSON event stream: print each log/status line and
/// return the final `result` event, when the daemon sent one.
///
/// Bytes are buffered until a whole line is present, so a multi-byte
/// character split across two reads decodes intact and an unterminated
/// stream fails at the `ndjson::MAX_LINE_BYTES` ceiling instead of growing without
/// bound (FastLED/fbuild#2371).
pub(crate) async fn consume_event_stream<S, B, E>(
    mut stream: S,
) -> fbuild_core::Result<Option<OperationResponse>>
where
    S: futures::Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let mut buffer = ndjson::LineBuffer::new();
    let mut final_response: Option<OperationResponse> = None;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            fbuild_core::FbuildError::DaemonError(format!(
                "lost connection to daemon mid-build ({}); the daemon \
                 process may have died — check {}{}",
                e,
                fbuild_paths::get_daemon_log_file().display(),
                daemon_loss_note()
            ))
        })?;
        buffer.push(chunk.as_ref())?;

        while let Some(line) = buffer.next_line() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(event) = serde_json::from_str::<StreamEvent>(line) {
                apply_stream_event(event, &mut final_response);
            }
        }
    }

    Ok(final_response)
}
