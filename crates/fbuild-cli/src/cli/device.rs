//! `fbuild device` subcommand: list / status / lease / release / take.
//!
//! A refused lease, release or take is an error, so the command exits non-zero
//! and a script cannot carry on as if it held the board (FastLED/fbuild#2817).

use crate::daemon_client::{
    self, DaemonClient, DeviceLeaseConflictResponse, DeviceLeaseInfoResponse, DeviceLeaseRequest,
    DevicePreemptRequest, DeviceReleaseRequest, LeaseOwnerResponse,
};
use crate::output;

use super::args::{DeviceAction, OnOff};
use super::lease_owner;

#[expect(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "baseline, zackees/ci.yml#229"
)]
pub async fn run_device(action: DeviceAction) -> fbuild_core::Result<()> {
    daemon_client::ensure_daemon_running().await?;
    let client = DaemonClient::new();

    match action {
        DeviceAction::List { refresh } => {
            let resp = client.list_devices(refresh).await?;
            if resp.devices.is_empty() {
                output::result("no devices found");
                return Ok(());
            }
            output::result(format!(
                "{:<20} {:<12} {:<12} {:<24} DESCRIPTION",
                "PORT", "DEVICE ID", "LEASE", "HOLDER"
            ));
            output::result("-".repeat(88));
            for dev in &resp.devices {
                let id = dev.device_id.as_deref().unwrap_or("-");
                let lease = lease_summary(dev.exclusive_lease.as_ref(), dev.monitor_count);
                let holder = dev.exclusive_lease.as_ref().map_or("-", lease_title);
                // Prefer the resolver-derived "vendor product (VID:PID)"
                // display over the raw daemon `description`. When no
                // vendor/product was resolved (non-USB ports, or daemon
                // older than the resolver wiring), fall back to the raw
                // description so behavior is identical to pre-resolver.
                let pretty = device_pretty_name(dev);
                let pretty = with_cdc_suffix(pretty, dev.vid, dev.is_cdc);
                output::result(format!(
                    "{:<20} {:<12} {:<12} {:<24} {}",
                    dev.port,
                    id,
                    lease,
                    holder,
                    device_description(&pretty, dev.previous_port.as_deref())
                ));
                if let Some(lease) = &dev.exclusive_lease {
                    output::result(format!("    leased by {}", holder_line(lease, now_unix())));
                }
            }
            output::result(format!("\n{} device(s) found", resp.devices.len()));
        }
        DeviceAction::Status { port } => {
            let resp = client.device_status(&port).await?;
            if !resp.success {
                output::error(&resp.description);
                return Ok(());
            }
            let connected = if resp.is_connected {
                "connected"
            } else {
                "disconnected"
            };
            output::result(format!("  {}", resp.port));
            output::result(format!("    Device ID: {}", resp.device_id));
            if let (Some(vid), Some(pid)) = (resp.vid, resp.pid) {
                output::result(format!("    USB ID: {vid:04X}:{pid:04X}"));
            }
            if let Some(ref vendor) = resp.vendor_name {
                output::result(format!("    Vendor: {}", vendor));
            }
            if let Some(ref product) = resp.product_name {
                output::result(format!("    Product: {}", product));
            }
            if resp.vid.is_some() {
                output::result(format!("    CDC: {}", cdc_label(resp.is_cdc)));
            }
            output::result(format!("    Description: {}", resp.description));
            if let Some(ref serial) = resp.serial_number {
                output::result(format!("    Serial: {}", serial));
            }
            if let Some(ref previous_port) = resp.previous_port {
                output::result(format!("    Previous port: {}", previous_port));
            }
            output::result(format!("    Status: {}", connected));
            output::result(format!(
                "    Available: {}",
                if resp.available_for_exclusive {
                    "yes"
                } else {
                    "no"
                }
            ));
            if let Some(owner) = resp.exclusive_lease.as_ref().and_then(|l| l.owner.as_ref()) {
                output::result(format!("    Exclusive holder: {}", owner_line(owner)));
            } else if let Some(ref holder) = resp.exclusive_holder {
                output::result(format!("    Exclusive holder: {}", holder));
            }
            if let Some(ref lease) = resp.exclusive_lease {
                print_lease("    Exclusive lease", lease);
            }
            if resp.monitor_count > 0 {
                output::result(format!("    Monitor sessions: {}", resp.monitor_count));
                for lease in &resp.monitor_leases {
                    print_lease("      Monitor lease", lease);
                }
            }
        }
        DeviceAction::Lease {
            port,
            lease_type,
            description,
            track_serial,
            ttl_seconds,
            owner_pid,
            owner_label,
        } => {
            let owner = lease_owner::resolve(owner_pid, owner_label)?;
            let resp = client
                .device_lease(
                    &port,
                    &DeviceLeaseRequest {
                        lease_type: &lease_type,
                        description: &description,
                        track_serial,
                        ttl_seconds,
                        owner: &owner,
                    },
                )
                .await?;
            if !resp.success {
                if let Some(ref conflict) = resp.conflict {
                    print_conflict(conflict);
                }
                return Err(refused(resp.message));
            }
            output::result(format!("lease acquired on '{}'", port));
            if let Some(ref id) = resp.lease_id {
                output::result(format!("  lease_id: {}", id));
            }
            output::result(lease_owner::explain(&owner, owner_pid.is_some()));
        }
        DeviceAction::Release {
            port,
            lease_id,
            owner_pid,
            owner_label,
            force,
        } => {
            // Releasing by id or with --force does not depend on the owner.
            let owner = match lease_owner::resolve(owner_pid, owner_label) {
                Ok(owner) => Some(owner),
                Err(_) if lease_id.is_some() || force => None,
                Err(error) => return Err(error),
            };
            let resp = client
                .device_release(
                    &port,
                    &DeviceReleaseRequest {
                        lease_id: lease_id.as_deref(),
                        owner: owner.as_ref(),
                        force,
                    },
                )
                .await?;
            if !resp.success {
                return Err(refused(resp.message));
            }
            output::result(&resp.message);
        }
        DeviceAction::RequireLease { state } => {
            let on = state.map(|state| matches!(state, OnOff::On));
            let resp = client.device_policy(on).await?;
            if !resp.success {
                return Err(refused(resp.message));
            }
            let setting = if resp.require_lease { "on" } else { "off" };
            output::result(format!("require-lease: {setting} ({})", resp.message));
        }
        DeviceAction::Take {
            port,
            reason,
            description,
            ttl_seconds,
            owner_pid,
            owner_label,
        } => {
            let owner = lease_owner::resolve(owner_pid, owner_label)?;
            let resp = client
                .device_preempt(
                    &port,
                    &DevicePreemptRequest {
                        reason: &reason,
                        description: &description,
                        ttl_seconds,
                        owner: &owner,
                    },
                )
                .await?;
            if !resp.success {
                return Err(refused(resp.message));
            }
            output::result(&resp.message);
            if let Some(ref id) = resp.lease_id {
                output::result(format!("  lease_id: {}", id));
            }
            output::result(lease_owner::explain(&owner, owner_pid.is_some()));
            match &resp.preempted {
                Some(lease) => output::result(format!(
                    "  taken from: {} ({})",
                    holder_line(lease, now_unix()),
                    empty_dash(&lease.description)
                )),
                None => output::result("  taken from: nobody (the device had no exclusive lease)"),
            }
        }
    }
    Ok(())
}

fn refused(message: String) -> fbuild_core::FbuildError {
    fbuild_core::FbuildError::DaemonError(message)
}

fn now_unix() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// What the HOLDER column says: what the lease is for, else who has it.
fn lease_title(lease: &DeviceLeaseInfoResponse) -> &str {
    if !lease.description.is_empty() {
        return &lease.description;
    }
    lease
        .owner
        .as_ref()
        .and_then(|owner| owner.label.as_deref())
        .unwrap_or(&lease.client_id)
}

fn owner_line(owner: &LeaseOwnerResponse) -> String {
    let label = owner.label.as_ref().map(|label| format!("{label}, "));
    let process = owner.process.as_ref().map(|name| format!(" ({name})"));
    format!(
        "{}pid {}{} in {}",
        label.unwrap_or_default(),
        owner.pid,
        process.unwrap_or_default(),
        owner.cwd
    )
}

fn expiry_line(lease: &DeviceLeaseInfoResponse, now: f64) -> String {
    match (lease.expires_at, &lease.owner) {
        (Some(deadline), _) => {
            let left = (deadline - now).max(0.0) as u64;
            format!(
                "in {}h {:02}m {:02}s",
                left / 3600,
                left % 3600 / 60,
                left % 60
            )
        }
        (None, Some(_)) => "when its owner exits".to_string(),
        (None, None) => "only when released".to_string(),
    }
}

/// Owner and expiry on one line, for the device list and refusals.
fn holder_line(lease: &DeviceLeaseInfoResponse, now: f64) -> String {
    let who = lease.owner.as_ref().map_or_else(
        || format!("client {} (no owner recorded)", lease.client_id),
        owner_line,
    );
    format!("{who}; ends {}", expiry_line(lease, now))
}

fn lease_summary(exclusive: Option<&DeviceLeaseInfoResponse>, monitor_count: usize) -> String {
    match (exclusive, monitor_count) {
        (Some(_), 0) => "exclusive".to_string(),
        (Some(_), n) => format!("exclusive+{n}m"),
        (None, 0) => "-".to_string(),
        (None, n) => format!("{n} monitor"),
    }
}

fn print_lease(label: &str, lease: &DeviceLeaseInfoResponse) {
    output::result(format!("{}:", label));
    output::result(format!("      lease_id: {}", lease.lease_id));
    output::result(format!("      type: {}", lease.lease_type));
    output::result(format!("      client_id: {}", lease.client_id));
    output::result(format!(
        "      description: {}",
        empty_dash(&lease.description)
    ));
    match &lease.owner {
        Some(owner) => output::result(format!("      owner: {}", owner_line(owner))),
        None => output::result("      owner: not recorded"),
    }
    output::result(format!("      acquired_at: {:.3}", lease.acquired_at));
    if let Some(deadline) = lease.expires_at {
        output::result(format!("      expires_at: {deadline:.3}"));
    }
    output::result(format!("      ends: {}", expiry_line(lease, now_unix())));
    output::result(format!("      track_serial: {}", lease.track_serial));
}

fn print_conflict(conflict: &DeviceLeaseConflictResponse) {
    output::error(format!(
        "  holder: {} ({})",
        holder_line(&conflict.holder, now_unix()),
        empty_dash(&conflict.holder.description)
    ));
    output::error(format!("  lease_id: {}", conflict.holder.lease_id));
    output::error(format!(
        "  device: {} {}",
        conflict.port, conflict.device_id
    ));
    output::error(format!(
        "  description: {}",
        empty_dash(&conflict.description)
    ));
}

fn empty_dash(value: &str) -> &str {
    if value.is_empty() { "-" } else { value }
}

fn device_description(description: &str, previous_port: Option<&str>) -> String {
    match previous_port {
        Some(port) => format!("{description} (renum from {port})"),
        None => description.to_string(),
    }
}

fn with_cdc_suffix(description: String, vid: Option<u16>, is_cdc: Option<bool>) -> String {
    if vid.is_some() {
        format!("{description} [cdc={}]", cdc_label(is_cdc))
    } else {
        description
    }
}

fn cdc_label(is_cdc: Option<bool>) -> &'static str {
    match is_cdc {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}

/// Compose the canonical `"vendor product (VVVV:PPPP)"` display string
/// for a device row. Falls back to the daemon-provided `description`
/// (and bare hex VID:PID, when available) so this code remains usable
/// against older daemons that don't yet emit `vendor_name`/`product_name`.
fn device_pretty_name(dev: &crate::daemon_client::DeviceInfoResponse) -> String {
    match (
        dev.vid,
        dev.pid,
        dev.vendor_name.as_deref(),
        dev.product_name.as_deref(),
    ) {
        (Some(v), Some(p), Some(vendor), Some(product)) => {
            format!("{vendor} {product} ({v:04X}:{p:04X})")
        }
        (Some(v), Some(p), _, _) => format!("{} ({:04X}:{:04X})", dev.description, v, p),
        _ => dev.description.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(description: &str, owner: serde_json::Value) -> DeviceLeaseInfoResponse {
        serde_json::from_value(serde_json::json!({
            "lease_id": "lease-1",
            "client_id": "random-id",
            "lease_type": "exclusive",
            "description": description,
            "acquired_at": 1.0,
            "expires_at": 3_800.0,
            "owner": owner,
        }))
        .unwrap()
    }

    #[test]
    fn the_list_says_who_holds_a_lease_and_until_when() {
        let owner = serde_json::json!({
            "pid": 42, "process": "agent", "cwd": "/work", "label": "bench"
        });
        let described = lease("pin test", owner.clone());
        assert_eq!(lease_title(&described), "pin test");
        assert_eq!(
            holder_line(&described, 100.0),
            "bench, pid 42 (agent) in /work; ends in 1h 01m 40s"
        );
        assert_eq!(lease_title(&lease("", owner)), "bench");

        let old = lease("", serde_json::Value::Null);
        assert_eq!(lease_title(&old), "random-id");
        assert!(holder_line(&old, 5_000.0).contains("ends in 0h 00m 00s"));
    }

    #[test]
    fn cdc_suffix_only_applies_to_usb_devices() {
        assert_eq!(
            with_cdc_suffix("Espressif ESP32-S3".to_string(), Some(0x303A), Some(true)),
            "Espressif ESP32-S3 [cdc=yes]"
        );
        assert_eq!(
            with_cdc_suffix("CP210x bridge".to_string(), Some(0x10C4), Some(false)),
            "CP210x bridge [cdc=no]"
        );
        assert_eq!(
            with_cdc_suffix("USB device".to_string(), Some(0x303A), None),
            "USB device [cdc=unknown]"
        );
        assert_eq!(
            with_cdc_suffix("Bluetooth Serial".to_string(), None, None),
            "Bluetooth Serial"
        );
    }
}
