//! Lease check for commands that open a serial port in this process.
//!
//! Most commands let the daemon open the port, and the daemon checks the lease.
//! The few that open it here must ask first (FastLED/fbuild#2817).

use crate::daemon_client::{DaemonClient, ensure_daemon_running};
use fbuild_core::{FbuildError, Result};
use fbuild_paths::device_policy::DevicePolicy;

/// Refuse to open `port` when another workflow has leased it, or when this
/// machine requires a lease and `lease_id` is not the one that holds the board.
pub(super) async fn admit_direct_open(port: &str, lease_id: Option<&str>) -> Result<()> {
    let client = DaemonClient::new();
    if !client.health().await {
        // Only a machine that requires leases needs a daemon for this.
        if !lease_is_required()? {
            return Ok(());
        }
        ensure_daemon_running().await?;
    }
    let response = client.device_admit(port, lease_id).await?;
    if response.success {
        Ok(())
    } else {
        Err(FbuildError::DaemonError(response.message))
    }
}

/// Whether this machine requires a lease, without asking a daemon.
pub(super) fn lease_is_required() -> Result<bool> {
    DevicePolicy::of_this_host()
        .map(|policy| policy.require_lease)
        .map_err(|error| FbuildError::Other(format!("cannot read the device policy: {error}")))
}
