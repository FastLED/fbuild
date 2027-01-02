//! Opt-in rule that a board may only be used under a lease (FastLED/fbuild#2817).
//!
//! With the rule on, every admission check wants the id of the exclusive lease
//! that reserves the port. There are no exceptions for a port the daemon does
//! not know: another name for the same board must not be a way around it.

use super::{DeviceLeaseError, DeviceManager};
use fbuild_core::path::NormalizedPath;
use fbuild_paths::device_policy::DevicePolicy;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(super) struct PolicyState {
    require_lease: AtomicBool,
    /// `None` for a manager without saved state (tests).
    file: Option<NormalizedPath>,
}

impl PolicyState {
    pub(super) fn open(leases: &std::path::Path) -> std::io::Result<Self> {
        let path = DevicePolicy::path_beside(leases);
        let policy = DevicePolicy::load(&path)?;
        Ok(Self {
            require_lease: AtomicBool::new(policy.require_lease),
            file: Some(path),
        })
    }
}

impl DeviceManager {
    pub fn requires_lease(&self) -> bool {
        self.policy.require_lease.load(Ordering::Acquire)
    }

    /// Change the rule for every client of this daemon, now and after restarts.
    pub fn set_requires_lease(&self, require_lease: bool) -> Result<(), DeviceLeaseError> {
        // One change at a time, so the file and the flag agree.
        let _inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = &self.policy.file {
            DevicePolicy { require_lease }.save(path).map_err(|error| {
                DeviceLeaseError::Persistence {
                    message: format!("cannot save the device policy to {path}: {error}"),
                }
            })?;
        }
        self.policy
            .require_lease
            .store(require_lease, Ordering::Release);
        tracing::info!("device policy: require_lease={require_lease}");
        Ok(())
    }

    /// Admission for an operation that reaches its board without a serial port
    /// (a BOOTSEL volume, a debug probe). No port means no lease to look up, so
    /// under the rule the caller must hold a lease on some board.
    pub fn admit_without_port(&self, lease_id: Option<&str>) -> Result<(), DeviceLeaseError> {
        if !self.requires_lease() || lease_id.is_some_and(|id| self.is_active_lease(id)) {
            return Ok(());
        }
        Err(DeviceLeaseError::LeaseRequired { port: None })
    }

    fn is_active_lease(&self, lease_id: &str) -> bool {
        let inventory = self.inventory.lock().unwrap_or_else(|e| e.into_inner());
        inventory
            .devices
            .values()
            .filter_map(|state| state.active_exclusive_lease())
            .any(|lease| lease.lease_id == lease_id)
            || inventory
                .lease_store
                .as_ref()
                .is_some_and(|store| store.is_active_lease(lease_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn strict_manager() -> Arc<DeviceManager> {
        let manager = DeviceManager::new();
        manager.insert_test_device("COM3");
        manager.set_requires_lease(true).unwrap();
        Arc::new(manager)
    }

    #[tokio::test]
    async fn an_unleased_board_is_refused_with_the_command_to_run() {
        let manager = strict_manager();
        let errors = [
            manager.admit_operation("COM3", None).unwrap_err(),
            manager
                .admit_operation("COM3", Some("made-up"))
                .unwrap_err(),
            manager
                .await_admission("COM3", None, 0, "deploy")
                .await
                .unwrap_err(),
            // Waiting cannot produce a lease, so it must not wait.
            manager
                .await_admission("COM3", None, 3_600_000, "deploy")
                .await
                .unwrap_err(),
            // A symlink or a misspelled port is not a way around the rule.
            manager.admit_operation("COM99", None).unwrap_err(),
            manager
                .await_admission("COM99", None, 0, "deploy")
                .await
                .unwrap_err(),
        ];
        for error in errors {
            let message = error.message();
            assert!(message.contains("fbuild device lease COM"), "{message}");
            assert!(message.contains("--lease-id"), "{message}");
        }
    }

    #[tokio::test]
    async fn the_lease_holder_is_admitted_and_others_learn_who_holds_it() {
        let manager = strict_manager();
        let lease = manager
            .acquire_exclusive("COM3", "holder", "pin test", false)
            .unwrap();
        let id = Some(lease.lease_id.as_str());
        manager.admit_operation("COM3", id).unwrap();
        assert_eq!(
            manager.await_admission("COM3", id, 0, "d").await.unwrap(),
            0
        );
        manager.admit_without_port(id).unwrap();

        let message = manager.admit_operation("COM3", None).unwrap_err().message();
        assert!(message.contains("pin test"), "{message}");

        manager.release_lease(&lease.lease_id).unwrap();
        assert!(manager.admit_operation("COM3", id).is_err());
        assert!(manager.admit_without_port(id).is_err());
        assert!(manager.admit_without_port(None).is_err());
    }

    #[tokio::test]
    async fn the_rule_is_off_by_default_and_survives_a_restart() {
        let cache = tempfile::tempdir().unwrap();
        let leases = cache.path().join("leases.json");
        let manager = DeviceManager::with_lease_store(&leases).await.unwrap();
        assert!(!manager.requires_lease());
        manager.admit_operation("COM3", None).unwrap();
        manager.admit_without_port(None).unwrap();

        manager.set_requires_lease(true).unwrap();
        drop(manager);
        let manager = DeviceManager::with_lease_store(&leases).await.unwrap();
        assert!(manager.admit_operation("COM3", None).is_err());
        manager.set_requires_lease(false).unwrap();
        manager.admit_operation("COM3", None).unwrap();
    }
}
