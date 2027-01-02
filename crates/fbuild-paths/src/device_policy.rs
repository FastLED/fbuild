//! The machine's rule for using a board without a lease (FastLED/fbuild#2817).
//!
//! The daemon owns the setting and every client asks the daemon. The file is
//! beside the saved leases so that the setting covers the same boards, outlives
//! the daemon, and can be read by a command that opens a port itself while no
//! daemon is running.

use fbuild_core::path::NormalizedPath;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;

const FILE_NAME: &str = "device-policy.json";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePolicy {
    /// Refuse deploy, reset, monitor and serial attach unless the caller
    /// presents the board's exclusive lease. Off unless someone turns it on.
    pub require_lease: bool,
}

impl DevicePolicy {
    /// The policy file that belongs to a saved-lease file.
    pub fn path_beside(leases: &Path) -> NormalizedPath {
        NormalizedPath::from(leases.with_file_name(FILE_NAME))
    }

    /// The policy of the daemon this process would talk to.
    pub fn of_this_host() -> io::Result<Self> {
        Self::load(&Self::path_beside(
            &crate::daemon_ownership::device_leases_path(),
        ))
    }

    /// No file means the default. An unreadable one is an error: guessing "off"
    /// would silently drop a protection that somebody turned on.
    pub fn load(path: &Path) -> io::Result<Self> {
        match std::fs::read(path) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        fbuild_core::fs::write_atomic_sync(path, serde_json::to_vec(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_is_off_until_saved_and_a_damaged_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = DevicePolicy::path_beside(&dir.path().join("leases.json"));
        assert!(!DevicePolicy::load(&path).unwrap().require_lease);
        let on = DevicePolicy {
            require_lease: true,
        };
        on.save(&path).unwrap();
        assert_eq!(DevicePolicy::load(&path).unwrap(), on);
        std::fs::write(&path, "{").unwrap();
        assert!(DevicePolicy::load(&path).is_err());
    }
}
