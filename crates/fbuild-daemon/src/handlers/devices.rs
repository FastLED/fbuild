//! Device discovery and management handlers.

use crate::context::DaemonContext;
use crate::device_manager::{
    DeviceLease, DeviceLeaseError, DeviceState, ExclusiveGrant, LeaseOwner, LeaseType,
};
use crate::models::{
    DeviceAdmitRequest, DeviceAdmitResponse, DeviceInfo, DeviceLeaseConflict, DeviceLeaseInfo,
    DeviceLeaseRequest, DeviceLeaseResponse, DeviceListResponse, DevicePolicyRequest,
    DevicePolicyResponse, DevicePreemptRequest, DevicePreemptResponse, DeviceReleaseRequest,
    DeviceReleaseResponse, DeviceStatusResponse,
};
use axum::Json;
use axum::extract::{Path, State};
use std::sync::Arc;
use uuid::Uuid;

/// POST /api/devices/list
pub async fn list_devices(state: State<Arc<DaemonContext>>) -> Json<DeviceListResponse> {
    // Refresh device inventory
    state.refresh_devices_and_broadcast_serial_moves().await;

    let all = state.device_manager.get_all_devices();
    let devices = all.values().map(device_info).collect();

    Json(DeviceListResponse {
        success: true,
        devices,
    })
}

/// GET /api/devices/{port}/status
pub async fn device_status(
    state: State<Arc<DaemonContext>>,
    Path(port): Path<String>,
) -> Json<DeviceStatusResponse> {
    // Refresh to get latest state
    state.refresh_devices_and_broadcast_serial_moves().await;

    match state.device_manager.get_device_status(&port) {
        Some(ds) => Json(device_status_response(ds)),
        None => Json(DeviceStatusResponse {
            success: false,
            port: port.clone(),
            device_id: String::new(),
            description: format!("device '{}' not found", port),
            vid: None,
            pid: None,
            vendor_name: None,
            product_name: None,
            is_cdc: None,
            serial_number: None,
            previous_port: None,
            is_connected: false,
            available_for_exclusive: false,
            exclusive_holder: None,
            exclusive_lease: None,
            monitor_count: 0,
            monitor_leases: vec![],
        }),
    }
}

fn device_info(state: &DeviceState) -> DeviceInfo {
    DeviceInfo {
        port: state.port.clone(),
        device_id: Some(state.device_id.clone()),
        vid: state.vid,
        pid: state.pid,
        vendor_name: state.vendor_name.clone(),
        product_name: state.product_name.clone(),
        is_cdc: state.is_cdc,
        serial_number: state.serial_number.clone(),
        previous_port: state.previous_port.clone(),
        description: state.description.clone(),
        available_for_exclusive: state.is_available_for_exclusive(),
        exclusive_lease: state.active_exclusive_lease().map(lease_info),
        monitor_count: state.monitor_count(),
    }
}

fn device_status_response(state: DeviceState) -> DeviceStatusResponse {
    let available = state.is_available_for_exclusive();
    let holder = state.active_exclusive_lease().map(|l| l.client_id.clone());
    let monitors = state.monitor_count();
    let exclusive_lease = state.active_exclusive_lease().map(lease_info);
    let monitor_leases = state.monitor_leases.values().map(lease_info).collect();
    DeviceStatusResponse {
        success: true,
        port: state.port,
        device_id: state.device_id,
        description: state.description,
        vid: state.vid,
        pid: state.pid,
        vendor_name: state.vendor_name,
        product_name: state.product_name,
        is_cdc: state.is_cdc,
        serial_number: state.serial_number,
        previous_port: state.previous_port,
        is_connected: state.is_connected,
        available_for_exclusive: available,
        exclusive_holder: holder,
        exclusive_lease,
        monitor_count: monitors,
        monitor_leases,
    }
}

/// POST /api/devices/{port}/lease
pub async fn device_lease(
    state: State<Arc<DaemonContext>>,
    Path(port): Path<String>,
    Json(req): Json<DeviceLeaseRequest>,
) -> Json<DeviceLeaseResponse> {
    let client_id = req.client_id.unwrap_or_else(|| Uuid::new_v4().to_string());

    // Ensure devices are refreshed
    state.refresh_devices_and_broadcast_serial_moves().await;

    let owner = LeaseOwner::from_claim(req.owner.as_ref());
    let result = match req.lease_type.as_str() {
        "exclusive" => owner.and_then(|owner| {
            state.device_manager.acquire_exclusive_for(
                &port,
                ExclusiveGrant {
                    client_id: &client_id,
                    description: &req.description,
                    track_serial: req.track_serial,
                    ttl_seconds: req.ttl_seconds,
                    owner,
                },
            )
        }),
        "monitor" if req.ttl_seconds.is_some() => Err(DeviceLeaseError::TtlRequiresExclusive),
        // A monitor lease reserves nothing, so it may stay anonymous; an
        // owner that is named must still be a running process.
        "monitor" => match (owner, &req.owner) {
            (Err(error), Some(_)) => Err(error),
            (owner, _) => state.device_manager.acquire_monitor(
                &port,
                &client_id,
                &req.description,
                req.track_serial,
                owner.ok(),
            ),
        },
        other => Err(DeviceLeaseError::InvalidLeaseType {
            lease_type: other.to_string(),
        }),
    };

    match result {
        Ok(lease) => Json(DeviceLeaseResponse {
            success: true,
            lease_id: Some(lease.lease_id),
            lease_type: Some(match lease.lease_type {
                LeaseType::Exclusive => "exclusive".to_string(),
                LeaseType::Monitor => "monitor".to_string(),
            }),
            message: format!("lease acquired on '{}'", port),
            conflict: None,
        }),
        Err(err) => Json(DeviceLeaseResponse {
            success: false,
            lease_id: None,
            lease_type: None,
            message: err.message(),
            conflict: lease_conflict(&err),
        }),
    }
}

/// POST /api/devices/{port}/admit — the check every daemon operation makes,
/// for a command that opens the port in its own process.
pub async fn device_admit(
    state: State<Arc<DaemonContext>>,
    Path(port): Path<String>,
    Json(req): Json<DeviceAdmitRequest>,
) -> Json<DeviceAdmitResponse> {
    let admission = state
        .admit_device_operation(&port, req.lease_id.as_deref())
        .await;
    Json(DeviceAdmitResponse {
        success: admission.is_ok(),
        message: match admission {
            Ok(()) => format!("device '{port}' may be used"),
            Err(error) => error.message(),
        },
    })
}

/// GET /api/devices/policy
pub async fn device_policy(state: State<Arc<DaemonContext>>) -> Json<DevicePolicyResponse> {
    Json(policy_response(&state, Ok(())))
}

/// POST /api/devices/policy
pub async fn set_device_policy(
    state: State<Arc<DaemonContext>>,
    Json(req): Json<DevicePolicyRequest>,
) -> Json<DevicePolicyResponse> {
    let changed = state.device_manager.set_requires_lease(req.require_lease);
    Json(policy_response(&state, changed))
}

fn policy_response(
    ctx: &DaemonContext,
    result: Result<(), DeviceLeaseError>,
) -> DevicePolicyResponse {
    let require_lease = ctx.device_manager.requires_lease();
    DevicePolicyResponse {
        success: result.is_ok(),
        require_lease,
        message: match result {
            Ok(()) if require_lease => {
                "a board may only be used under an exclusive lease".to_string()
            }
            Ok(()) => "a board may be used without a lease".to_string(),
            Err(error) => error.message(),
        },
    }
}

/// POST /api/devices/{port}/release
pub async fn device_release(
    state: State<Arc<DaemonContext>>,
    Path(port): Path<String>,
    Json(req): Json<DeviceReleaseRequest>,
) -> Json<DeviceReleaseResponse> {
    let result = if let Some(lease_id) = req.lease_id {
        state
            .device_manager
            .release_lease(&lease_id)
            .map(|()| 1usize)
    } else {
        // A caller that names no running process owns none of the leases, so
        // only expired ones (or, with `force`, all of them) go.
        let caller = LeaseOwner::from_claim(req.owner.as_ref()).ok();
        state
            .device_manager
            .release_device_leases(&port, caller.as_ref(), req.force)
    };

    match result {
        Ok(count) => Json(DeviceReleaseResponse {
            success: true,
            released_count: count,
            message: format!("released {} lease(s) on '{}'", count, port),
        }),
        Err(msg) => Json(DeviceReleaseResponse {
            success: false,
            released_count: 0,
            message: msg,
        }),
    }
}

/// POST /api/devices/{port}/preempt
pub async fn device_preempt(
    state: State<Arc<DaemonContext>>,
    Path(port): Path<String>,
    Json(req): Json<DevicePreemptRequest>,
) -> Json<DevicePreemptResponse> {
    let client_id = req.client_id.unwrap_or_else(|| Uuid::new_v4().to_string());

    // Refresh first
    state.refresh_devices_and_broadcast_serial_moves().await;

    let default_description = format!("preempted: {}", req.reason);
    let result = LeaseOwner::from_claim(req.owner.as_ref()).and_then(|owner| {
        state.device_manager.preempt_device(
            &port,
            &req.reason,
            ExclusiveGrant {
                client_id: &client_id,
                description: if req.description.is_empty() {
                    &default_description
                } else {
                    &req.description
                },
                track_serial: false,
                ttl_seconds: req.ttl_seconds,
                owner,
            },
        )
    });
    match result {
        Ok((lease, preempted)) => Json(DevicePreemptResponse {
            success: true,
            lease_id: Some(lease.lease_id),
            preempted_client_id: preempted.as_ref().map(|lease| lease.client_id.clone()),
            preempted: preempted.as_ref().map(lease_info),
            message: format!("device '{}' preempted: {}", port, req.reason),
        }),
        Err(msg) => Json(DevicePreemptResponse {
            success: false,
            lease_id: None,
            preempted_client_id: None,
            preempted: None,
            message: msg.message(),
        }),
    }
}

fn lease_info(lease: &DeviceLease) -> DeviceLeaseInfo {
    DeviceLeaseInfo {
        lease_id: lease.lease_id.clone(),
        client_id: lease.client_id.clone(),
        lease_type: match lease.lease_type {
            LeaseType::Exclusive => "exclusive".to_string(),
            LeaseType::Monitor => "monitor".to_string(),
        },
        description: lease.description.clone(),
        acquired_at: lease.acquired_at,
        track_serial: lease.track_serial,
        expires_at: lease.expires_at,
        owner: lease.owner.clone(),
    }
}

fn lease_conflict(err: &DeviceLeaseError) -> Option<DeviceLeaseConflict> {
    match err {
        DeviceLeaseError::ExclusiveConflict {
            port,
            device_id,
            description,
            holder,
        } => Some(DeviceLeaseConflict {
            port: port.clone(),
            device_id: device_id.clone(),
            description: description.clone(),
            holder: lease_info(holder),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_manager::DeviceManager;

    #[test]
    fn device_status_response_includes_full_lease_attribution() {
        let manager = DeviceManager::new();
        manager.insert_test_device("COM3");
        manager
            .acquire_exclusive("COM3", "pid 100 alice", "deploy", true)
            .unwrap();
        manager
            .acquire_monitor("COM3", "pid 200 bob", "monitor", false, None)
            .unwrap();

        let state = manager.get_device_status("COM3").unwrap();
        let response = device_status_response(state);

        assert!(!response.available_for_exclusive);
        let exclusive = response.exclusive_lease.unwrap();
        assert_eq!(exclusive.client_id, "pid 100 alice");
        assert_eq!(exclusive.lease_type, "exclusive");
        assert_eq!(exclusive.description, "deploy");
        assert_eq!(response.exclusive_holder.as_deref(), Some("pid 100 alice"));
        assert_eq!(response.monitor_count, 1);
        assert_eq!(response.monitor_leases[0].client_id, "pid 200 bob");
        assert_eq!(response.monitor_leases[0].lease_type, "monitor");
    }

    #[test]
    fn device_info_includes_lease_summary_fields() {
        let manager = DeviceManager::new();
        manager.insert_test_device("COM4");
        manager
            .acquire_exclusive("COM4", "pid 300 carol", "autoresearch", true)
            .unwrap();

        let state = manager.get_device_status("COM4").unwrap();
        let info = device_info(&state);

        assert_eq!(info.port, "COM4");
        assert!(!info.available_for_exclusive);
        assert_eq!(info.monitor_count, 0);
        assert_eq!(
            info.exclusive_lease.as_ref().map(|l| l.client_id.as_str()),
            Some("pid 300 carol")
        );
    }

    #[test]
    fn exclusive_conflict_maps_to_structured_payload() {
        let manager = DeviceManager::new();
        manager.insert_test_device("COM5");
        manager
            .acquire_exclusive("COM5", "pid 400 dave", "first deploy", true)
            .unwrap();
        let err = manager
            .acquire_exclusive("COM5", "pid 500 erin", "second deploy", false)
            .unwrap_err();

        let conflict = lease_conflict(&err).expect("exclusive conflict payload");

        assert_eq!(conflict.port, "COM5");
        assert_eq!(conflict.device_id, "1234:5678");
        assert_eq!(conflict.holder.client_id, "pid 400 dave");
        assert_eq!(conflict.holder.description, "first deploy");
        assert_eq!(conflict.holder.lease_type, "exclusive");
    }

    /// Bodies sent by an fbuild CLI that predates lease owners.
    #[tokio::test]
    async fn a_client_that_names_no_owner_cannot_lease_or_take_a_board() {
        let (shutdown_tx, _) = tokio::sync::watch::channel(false);
        let ctx = Arc::new(DaemonContext::new(0, shutdown_tx, "unknown".to_string()));
        let lease = serde_json::json!({
            "lease_type": "exclusive", "description": "d", "track_serial": false,
            "ttl_seconds": null
        });
        let Json(response) = device_lease(
            State(Arc::clone(&ctx)),
            Path("COM-TEST".to_string()),
            Json(serde_json::from_value(lease).unwrap()),
        )
        .await;
        assert!(!response.success);
        assert!(
            response.message.contains("must be upgraded"),
            "{}",
            response.message
        );

        let take = serde_json::json!({"reason": "r"});
        let Json(response) = device_preempt(
            State(Arc::clone(&ctx)),
            Path("COM-TEST".to_string()),
            Json(serde_json::from_value(take).unwrap()),
        )
        .await;
        assert!(!response.success);
        assert!(
            response.message.contains("owner.pid"),
            "{}",
            response.message
        );

        // The same body still decodes for release, without `force`.
        let release: DeviceReleaseRequest = serde_json::from_str("{}").unwrap();
        assert!(!release.force && release.owner.is_none());
    }
}
