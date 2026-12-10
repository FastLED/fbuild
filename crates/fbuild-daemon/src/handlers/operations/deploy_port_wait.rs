//! Bounded queueing for a deploy whose port another request holds.
//!
//! Another client's deploy or reset owns a port for the length of its flash.
//! Failing the second deploy at once discarded a build that may have taken
//! many minutes on a loaded host, so the deploy waits for the port instead.
//! While it waits, the daemon's `current_operation` names the holder: the
//! CLI's liveness watchdog prints each stage change, so the user sees who
//! they are queued behind.

use crate::context::DaemonContext;
use fbuild_serial::preemption::PreemptionConflict;
use std::sync::Arc;
use std::time::Duration;

/// Default budget for waiting on a busy port.
const DEFAULT_PORT_WAIT: Duration = Duration::from_secs(900);
/// Overrides the port-wait budget, in seconds (`0` restores fail-fast).
const PORT_WAIT_ENV: &str = "FBUILD_DEPLOY_PORT_WAIT_SECS";
/// How often a still-waiting deploy repeats itself in the daemon log.
const LOG_EVERY: Duration = Duration::from_secs(30);

/// How long a deploy may queue behind another request's hold on its port.
pub(super) fn deploy_port_wait_budget() -> Duration {
    port_wait_budget_from(std::env::var(PORT_WAIT_ENV).ok().as_deref())
}

fn port_wait_budget_from(raw: Option<&str>) -> Duration {
    raw.map(str::trim)
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_PORT_WAIT, Duration::from_secs)
}

/// Publishes "waiting for port" as the daemon's current operation while a
/// deploy is queued, and restores the previous description when dropped.
pub(super) struct PortWaitReporter {
    ctx: Arc<DaemonContext>,
    previous: Option<String>,
    waiting: bool,
    last_logged: Option<Duration>,
}

impl PortWaitReporter {
    pub(super) fn new(ctx: &Arc<DaemonContext>) -> Self {
        let previous = ctx.current_operation.read().ok().and_then(|op| op.clone());
        Self {
            ctx: Arc::clone(ctx),
            previous,
            waiting: false,
            last_logged: None,
        }
    }

    pub(super) fn report(&mut self, conflict: &PreemptionConflict, waited: Duration) {
        let message = format!(
            "waiting for {} ({}s so far): {}",
            conflict.port,
            waited.as_secs(),
            conflict
        );
        if let Ok(mut op) = self.ctx.current_operation.write() {
            *op = Some(message.clone());
        }
        self.waiting = true;
        let due = self
            .last_logged
            .is_none_or(|at| waited.saturating_sub(at) >= LOG_EVERY);
        if due {
            self.last_logged = Some(waited);
            tracing::info!("deploy queued: {message}");
        }
    }
}

impl Drop for PortWaitReporter {
    fn drop(&mut self) {
        if !self.waiting {
            return;
        }
        if let Ok(mut op) = self.ctx.current_operation.write() {
            *op = self.previous.take();
        }
    }
}

/// Failure diagnostic recorded when a deploy finishes without recovering a
/// healthy runtime serial port.
pub(super) const NO_HEALTHY_RECOVERY_PORT_MSG: &str =
    "no healthy runtime serial port recovered after deploy";

/// RAII guard that releases deploy preemption on drop unless explicitly
/// disarmed on completion or terminal failure (FastLED/fbuild#2375).
///
/// Mirrors `ResetPreemptionGuard` (FastLED/fbuild#2319) for `POST /api/deploy`:
/// if an HTTP client disconnects and Axum cancels the `deploy()` future
/// mid-flight (or on panic/early return), `Drop` synchronously calls
/// `clear_preemption_sync` so `PreemptionTracker`, `deploy_pending_ports`, and
/// `deploy_preempted_keys` do not remain wedged until daemon restart.
pub(super) struct DeployPreemptionGuard {
    serial_manager: Arc<fbuild_serial::SharedSerialManager>,
    port: String,
    armed: bool,
}

impl DeployPreemptionGuard {
    pub(super) fn new(
        serial_manager: Arc<fbuild_serial::SharedSerialManager>,
        port: String,
    ) -> Self {
        Self {
            serial_manager,
            port,
            armed: true,
        }
    }

    /// Disarm the guard so `Drop` will not invoke `clear_preemption_sync`.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Release deploy preemption with the recovered physical port and disarm
    /// the guard so `Drop` does not run a redundant clear.
    pub(super) async fn complete(mut self, recovered: &str) {
        self.serial_manager
            .complete_deploy_preemption(&self.port, recovered)
            .await;
        self.disarm();
    }

    /// Record a terminal recovery failure, release deploy preemption, and
    /// disarm the guard so `Drop` does not wipe `deploy_failed_ports` via
    /// `clear_preemption_sync`.
    pub(super) async fn fail(mut self, message: &str) {
        self.serial_manager
            .fail_deploy_preemption(&self.port, message)
            .await;
        self.disarm();
    }
}

impl Drop for DeployPreemptionGuard {
    fn drop(&mut self) {
        if self.armed {
            self.serial_manager.clear_preemption_sync(&self.port);
        }
    }
}

/// Acquire deploy preemption for `port` (if any), execute `work`, and release
/// preemption via `complete_deploy_preemption` (when `work` yields a recovered
/// port) or `fail_deploy_preemption` (when `work` yields `None`).
///
/// The acquired preemption is guarded by an RAII [`DeployPreemptionGuard`]
/// across `work`, so cancelling/dropping the future or panicking mid-flight
/// synchronously clears `PreemptionTracker`, `deploy_pending_ports`, and
/// `deploy_preempted_keys` via `clear_preemption_sync` (FastLED/fbuild#2375).
pub(crate) async fn run_with_deploy_preemption<Fut, T>(
    ctx: &Arc<DaemonContext>,
    port: Option<&str>,
    reason: String,
    request_id: String,
    wait_budget: Duration,
    work: Fut,
) -> Result<T, fbuild_core::FbuildError>
where
    Fut: std::future::Future<Output = (Option<String>, T)>,
{
    let guard = if let Some(p) = port {
        let mut reporter = PortWaitReporter::new(ctx);
        let acquired = ctx
            .serial_manager
            .preempt_for_deploy_waiting(p, reason, request_id, wait_budget, |conflict, waited| {
                reporter.report(conflict, waited);
            })
            .await;
        drop(reporter);
        acquired?;
        Some(DeployPreemptionGuard::new(
            Arc::clone(&ctx.serial_manager),
            p.to_string(),
        ))
    } else {
        None
    };

    let (recovery_port, output) = work.await;

    if let Some(guard) = guard {
        match recovery_port.as_deref() {
            Some(recovered) => guard.complete(recovered).await,
            None => guard.fail(NO_HEALTHY_RECOVERY_PORT_MSG).await,
        }
    }

    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_defaults_and_overrides() {
        assert_eq!(port_wait_budget_from(None), DEFAULT_PORT_WAIT);
        assert_eq!(port_wait_budget_from(Some(" 42 ")), Duration::from_secs(42));
        assert_eq!(port_wait_budget_from(Some("0")), Duration::ZERO);
        assert_eq!(port_wait_budget_from(Some("soon")), DEFAULT_PORT_WAIT);
    }
}
