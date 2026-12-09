//! `POST /api/reset` — toggle DTR/RTS to reset a board.

use super::common::OperationGuard;
use crate::context::DaemonContext;
use crate::models::{OperationResponse, ResetRequest};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use std::sync::Arc;

/// RAII guard that unconditionally completes reset preemption on drop,
/// clearing `deploy_pending_ports`, `deploy_preempted_keys`, and the
/// preemption tracker on success, error, timeout, panic, or cancellation
/// (FastLED/fbuild#2319).
struct ResetPreemptionGuard {
    serial_manager: Arc<fbuild_serial::SharedSerialManager>,
    port: String,
}

impl ResetPreemptionGuard {
    fn new(serial_manager: Arc<fbuild_serial::SharedSerialManager>, port: String) -> Self {
        Self {
            serial_manager,
            port,
        }
    }
}

impl Drop for ResetPreemptionGuard {
    fn drop(&mut self) {
        self.serial_manager.clear_preemption_sync(&self.port);
    }
}

/// POST /api/reset
///
/// Reset a device via serial port DTR/RTS toggling.
/// Uses platform-specific reset sequence based on board identifier.
pub async fn reset(
    State(ctx): State<Arc<DaemonContext>>,
    Json(req): Json<ResetRequest>,
) -> (StatusCode, Json<OperationResponse>) {
    reset_with_runner(ctx, req, fbuild_deploy::reset::reset_device).await
}

pub(crate) async fn reset_with_runner<F>(
    ctx: Arc<DaemonContext>,
    req: ResetRequest,
    reset_fn: F,
) -> (StatusCode, Json<OperationResponse>)
where
    F: FnOnce(&str, &str, bool) -> fbuild_core::Result<bool> + Send + 'static,
{
    let request_id = req
        .request_id
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let port = req.port.clone();
    let verbose = req.verbose;

    let platform = req
        .board
        .as_deref()
        .map(fbuild_deploy::reset::detect_platform_for_reset)
        .unwrap_or("generic");

    let _op_guard = OperationGuard::new(
        &ctx,
        fbuild_core::DaemonState::Deploying,
        Some(format!("Resetting device on {}", port)),
    );

    // A foreign exclusive device lease reserves the board: a reset would
    // drop the holder's workflow mid-validation (FastLED/fbuild#1864).
    if let Err(error) = ctx
        .admit_device_operation(&port, req.lease_id.as_deref())
        .await
    {
        return (
            StatusCode::CONFLICT,
            Json(OperationResponse::fail(request_id, error.message())),
        );
    }

    // Preempt serial if someone is monitoring this port
    if let Err(error) = ctx
        .serial_manager
        .preempt_for_deploy(&port, "reset".to_string(), request_id.clone())
        .await
    {
        return (
            StatusCode::CONFLICT,
            Json(OperationResponse::fail(request_id, error.to_string())),
        );
    }
    let preemption_guard =
        ResetPreemptionGuard::new(Arc::clone(&ctx.serial_manager), req.port.clone());

    let platform_str = platform.to_string();
    // FastLED/fbuild#808 (CRITICAL): DTR/RTS toggling is fundamentally
    // a fast operation, but a wedged Windows USB CDC driver can stall
    // a serial open forever. 10 s is more than enough headroom for a
    // legitimate reset; anything longer is a driver failure.
    const RESET_HARD_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
    let result = tokio::time::timeout(
        RESET_HARD_DEADLINE,
        tokio::task::spawn_blocking(move || reset_fn(&platform_str, &port, verbose)),
    )
    .await;

    // Release preemption immediately now that the reset attempt finished; the
    // RAII guard also ensures cleanup on early returns, panics, or future drop.
    drop(preemption_guard);

    let result = match result {
        Ok(inner) => inner,
        Err(_) => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Json(OperationResponse::fail(
                    request_id,
                    format!(
                        "reset on {} exceeded {}s — serial driver may be wedged",
                        req.port,
                        RESET_HARD_DEADLINE.as_secs()
                    ),
                )),
            );
        }
    };

    match result {
        Ok(Ok(true)) => (
            StatusCode::OK,
            Json(OperationResponse::ok(
                request_id,
                format!("device reset successful on {}", req.port),
            )),
        ),
        Ok(Ok(false)) => (
            StatusCode::OK,
            Json(OperationResponse::fail(
                request_id,
                format!("device reset reported failure on {}", req.port),
            )),
        ),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(OperationResponse::fail(
                request_id,
                format!("reset error: {}", e),
            )),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(OperationResponse::fail(
                request_id,
                format!("reset task panicked: {}", e),
            )),
        ),
    }
}
