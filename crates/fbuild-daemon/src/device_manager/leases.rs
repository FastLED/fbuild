//! Lease mutations serialized by the inventory mutex.

use super::lease_store::StoredLease;
use super::{DeviceInventory, DeviceLease, DeviceLeaseError, DeviceManager, LeaseOwner, LeaseType};
use std::num::NonZeroU32;
use uuid::Uuid;

/// What an exclusive lease records. An owner is not optional here, so no
/// caller inside the daemon can grant a board to nobody.
#[derive(Debug, Clone)]
pub struct ExclusiveGrant<'a> {
    pub client_id: &'a str,
    pub description: &'a str,
    pub track_serial: bool,
    pub ttl_seconds: Option<NonZeroU32>,
    pub owner: LeaseOwner,
}

impl ExclusiveGrant<'_> {
    fn into_lease(self) -> DeviceLease {
        let acquired_at = DeviceManager::now_unix();
        DeviceLease {
            lease_id: Uuid::new_v4().to_string(),
            client_id: self.client_id.to_string(),
            lease_type: LeaseType::Exclusive,
            description: self.description.to_string(),
            acquired_at,
            track_serial: self.track_serial,
            expires_at: self
                .ttl_seconds
                .map(|seconds| acquired_at + f64::from(seconds.get())),
            owner: Some(self.owner),
        }
    }
}

impl DeviceManager {
    /// Acquire an exclusive lease for a checked owner.
    pub fn acquire_exclusive_for(
        &self,
        port: &str,
        grant: ExclusiveGrant<'_>,
    ) -> Result<DeviceLease, DeviceLeaseError> {
        let mut inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let DeviceInventory {
            devices,
            lease_store,
        } = &mut *inventory;
        let state = devices
            .get_mut(port)
            .ok_or_else(|| DeviceLeaseError::NotFound {
                port: port.to_string(),
            })?;

        if !state.is_connected {
            return Err(DeviceLeaseError::Disconnected {
                port: port.to_string(),
            });
        }

        if let Some(existing) = state.active_exclusive_lease() {
            return Err(DeviceLeaseError::ExclusiveConflict {
                port: port.to_string(),
                device_id: state.device_id.clone(),
                description: state.description.clone(),
                holder: Box::new(existing.clone()),
            });
        }

        if let Some(ended) = &state.exclusive_lease {
            tracing::info!(
                "exclusive lease '{}' on '{}' has ended (expired, or its owner exited): {}",
                ended.lease_id,
                port,
                ended.holder()
            );
        }
        let lease = grant.into_lease();

        if let Some(store) = lease_store {
            store.update(None, Some(StoredLease::new(state, lease.clone())))?;
        }
        state.exclusive_lease = Some(lease.clone());
        tracing::info!(
            "exclusive lease acquired on '{}' by {}",
            port,
            lease.holder()
        );
        Ok(lease)
    }

    /// Acquire a monitor lease on a device.
    pub fn acquire_monitor(
        &self,
        port: &str,
        client_id: &str,
        description: &str,
        track_serial: bool,
        owner: Option<LeaseOwner>,
    ) -> Result<DeviceLease, DeviceLeaseError> {
        let mut inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let devices = &mut inventory.devices;
        let state = devices
            .get_mut(port)
            .ok_or_else(|| DeviceLeaseError::NotFound {
                port: port.to_string(),
            })?;

        if !state.is_connected {
            return Err(DeviceLeaseError::Disconnected {
                port: port.to_string(),
            });
        }

        let lease = DeviceLease {
            lease_id: Uuid::new_v4().to_string(),
            client_id: client_id.to_string(),
            lease_type: LeaseType::Monitor,
            description: description.to_string(),
            acquired_at: Self::now_unix(),
            track_serial,
            expires_at: None,
            owner,
        };

        state
            .monitor_leases
            .insert(lease.lease_id.clone(), lease.clone());
        tracing::info!(
            "monitor lease acquired on '{}' by client '{}'",
            port,
            client_id
        );
        Ok(lease)
    }

    /// Release a lease by lease_id (searches all devices).
    pub fn release_lease(&self, lease_id: &str) -> Result<(), String> {
        let mut inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let DeviceInventory {
            devices,
            lease_store,
        } = &mut *inventory;
        let released_from_store = match lease_store {
            Some(store) => store
                .update(Some(lease_id), None)
                .map_err(|error| error.message())?,
            None => false,
        };
        for state in devices.values_mut() {
            // Check exclusive
            if let Some(ref exc) = state.exclusive_lease {
                if exc.lease_id == lease_id {
                    let port = state.port.clone();
                    state.exclusive_lease = None;
                    tracing::info!("exclusive lease '{}' released on '{}'", lease_id, port);
                    return Ok(());
                }
            }
            // Check monitors
            if state.monitor_leases.remove(lease_id).is_some() {
                tracing::info!("monitor lease '{}' released on '{}'", lease_id, state.port);
                return Ok(());
            }
        }
        if released_from_store {
            Ok(())
        } else {
            Err(format!("lease '{}' not found", lease_id))
        }
    }

    /// Release the leases `caller` owns on a port, or with `force` every lease.
    ///
    /// Without `force`, another owner's lease is kept, and so is one that
    /// records no owner. Releasing nothing because all of them belong to
    /// someone else is an error, so the caller learns the board is not free.
    pub fn release_device_leases(
        &self,
        port: &str,
        caller: Option<&LeaseOwner>,
        force: bool,
    ) -> Result<usize, String> {
        let mut inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let DeviceInventory {
            devices,
            lease_store,
        } = &mut *inventory;
        let state = devices
            .get_mut(port)
            .ok_or_else(|| format!("device '{}' not found", port))?;
        let may_release = |lease: &DeviceLease| {
            force
                || !lease.is_active()
                || lease
                    .owner
                    .as_ref()
                    .zip(caller)
                    .is_some_and(|(owner, caller)| owner.is_same_owner(caller))
        };

        let mut count = 0;
        if let Some(lease) = state.exclusive_lease.as_ref().filter(|l| may_release(l)) {
            if let Some(store) = lease_store {
                store
                    .update(Some(&lease.lease_id), None)
                    .map_err(|error| error.message())?;
            }
            state.exclusive_lease = None;
            count += 1;
        }
        let monitors = state.monitor_leases.len();
        state.monitor_leases.retain(|_, lease| !may_release(lease));
        count += monitors - state.monitor_leases.len();

        let mut kept = state
            .exclusive_lease
            .iter()
            .chain(state.monitor_leases.values());
        if let (0, Some(lease)) = (count, kept.next()) {
            return Err(format!(
                "nothing released: device '{port}' is leased by {}. Pass --lease-id <id> for \
                 your own lease, the --owner-pid and --owner-label it was leased with, or \
                 --force to remove another owner's lease",
                lease.holder()
            ));
        }
        tracing::info!("released {} lease(s) on '{}'", count, port);
        Ok(count)
    }

    /// Preempt a device: forcibly take it from the current holder.
    /// Returns the new lease and the one it replaced.
    pub fn preempt_device(
        &self,
        port: &str,
        reason: &str,
        grant: ExclusiveGrant<'_>,
    ) -> Result<(DeviceLease, Option<DeviceLease>), DeviceLeaseError> {
        if reason.is_empty() {
            return Err(DeviceLeaseError::InvalidPreemption {
                message: "preemption reason is required".to_string(),
            });
        }

        let mut inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        let DeviceInventory {
            devices,
            lease_store,
        } = &mut *inventory;
        let state = devices
            .get_mut(port)
            .ok_or_else(|| DeviceLeaseError::NotFound {
                port: port.to_string(),
            })?;

        if !state.is_connected {
            return Err(DeviceLeaseError::Disconnected {
                port: port.to_string(),
            });
        }

        let lease = grant.into_lease();
        let preempted = state.active_exclusive_lease().cloned();
        if let Some(existing) = &preempted {
            tracing::warn!(
                "preempting exclusive lease on '{}': holder={}, new holder={}, reason='{}'",
                port,
                existing.holder(),
                lease.holder(),
                reason
            );
        }

        if let Some(store) = lease_store {
            let old = state
                .exclusive_lease
                .as_ref()
                .map(|lease| lease.lease_id.as_str());
            store.update(old, Some(StoredLease::new(state, lease.clone())))?;
        }
        state.exclusive_lease = Some(lease.clone());
        state.monitor_leases.clear();
        Ok((lease, preempted))
    }
}
