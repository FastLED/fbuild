//! Who holds a lease: a process, and the directory it works in.
//!
//! One rule decides when an owner stops holding a board: **the lease ends when
//! the owner process is gone**, whatever its TTL. A caller that exits at once
//! (the `fbuild device lease` command itself, a wrapper script) therefore names
//! a process that lives as long as the work does.
//!
//! The check runs whenever a lease is read, against the process start stamp, so
//! it needs no sweep, gives the same answer after a daemon restart or a host
//! reboot, and is not fooled by a reused pid.

use super::DeviceLeaseError;
use fbuild_core::platform::process;
use serde::{Deserialize, Serialize};

/// The owner a client names in a lease request. Fields are optional here so a
/// missing one is answered with what to send instead of a decode error.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LeaseOwnerClaim {
    pub pid: Option<u32>,
    pub cwd: Option<String>,
    /// Optional name of the agent or job, for people reading the lease.
    #[serde(default)]
    pub label: Option<String>,
}

/// A checked owner: the process was running when the lease was granted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseOwner {
    pub pid: u32,
    /// Opaque host start stamp, `None` when the host would not report one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_stamp: Option<String>,
    /// Process name when the lease was granted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

const HOW_TO_NAME_AN_OWNER: &str = "send the owner's process id and absolute working directory \
     (`owner.pid` and `owner.cwd`; `fbuild device lease` and `take` do this, and --owner-pid \
     <pid> overrides the process). An fbuild older than this daemon must be upgraded";

impl LeaseOwner {
    /// Check a claim against the processes running now.
    pub fn from_claim(claim: Option<&LeaseOwnerClaim>) -> Result<Self, DeviceLeaseError> {
        let invalid = |message: String| DeviceLeaseError::InvalidOwner { message };
        let pid = claim.and_then(|claim| claim.pid).filter(|pid| *pid != 0);
        let cwd = claim
            .and_then(|claim| claim.cwd.as_deref())
            .filter(|cwd| std::path::Path::new(cwd).is_absolute());
        let (Some(claim), Some(pid), Some(cwd)) = (claim, pid, cwd) else {
            return Err(invalid(format!(
                "a device lease needs an owner: {HOW_TO_NAME_AN_OWNER}"
            )));
        };
        if process::process_is_gone(pid, None) {
            return Err(invalid(format!(
                "lease owner process {pid} is not running on this host; pass --owner-pid with a \
                 process that lives as long as the work on the board"
            )));
        }
        let info = process::process_info(pid);
        Ok(Self {
            pid,
            start_stamp: info.as_ref().map(|info| info.start_stamp.clone()),
            process: info.map(|info| info.name),
            cwd: cwd.to_string(),
            label: claim.label.clone().filter(|label| !label.trim().is_empty()),
        })
    }

    pub(super) fn is_gone(&self) -> bool {
        process::process_is_gone(self.pid, self.start_stamp.as_deref())
    }

    /// The same process under the same label. Several agents can run inside
    /// one process, and the label is what tells their leases apart.
    pub(super) fn is_same_owner(&self, other: &Self) -> bool {
        self.pid == other.pid && self.start_stamp == other.start_stamp && self.label == other.label
    }

    #[cfg(test)]
    pub(crate) fn this_process() -> Self {
        Self::from_claim(Some(&LeaseOwnerClaim {
            pid: Some(std::process::id()),
            cwd: Some(
                std::env::current_dir()
                    .expect("test working directory")
                    .to_string_lossy()
                    .into_owned(),
            ),
            label: None,
        }))
        .expect("the test process is running")
    }
}

impl std::fmt::Display for LeaseOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(label) = &self.label {
            write!(f, "{label}, ")?;
        }
        write!(f, "pid {}", self.pid)?;
        if let Some(process) = &self.process {
            write!(f, " ({process})")?;
        }
        write!(f, " in {}", self.cwd)
    }
}
