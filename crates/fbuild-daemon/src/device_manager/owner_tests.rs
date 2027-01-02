//! Lease ownership against real processes (FastLED/fbuild#2817).

use super::*;
use fbuild_core::platform::process::{
    ContainedChild, ContainedStdio, StdioSource, command, spawn_contained,
};

/// A live process that exits when its stdin closes.
struct OtherProcess(ContainedChild);

impl OtherProcess {
    fn start() -> Self {
        let image = fbuild_core::platform::executable::current_image().unwrap();
        let mut body = command(image);
        body.args([
            "--exact",
            "device_manager::owner_tests::other_process_body",
            "--ignored",
        ]);
        let stdio = ContainedStdio {
            stdin: StdioSource::Pipe,
            stdout: StdioSource::Null,
            stderr: StdioSource::Null,
        };
        Self(spawn_contained(&mut body, stdio).unwrap())
    }

    fn owner(&self) -> LeaseOwner {
        LeaseOwner::from_claim(Some(&claim(self.0.id()))).unwrap()
    }

    fn exit(mut self) {
        drop(self.0.take_stdin());
        self.0.wait().unwrap();
    }
}

#[test]
#[ignore = "body of OtherProcess, run as a child process"]
fn other_process_body() {
    let _ = std::io::stdin().read_line(&mut String::new());
}

fn claim(pid: u32) -> LeaseOwnerClaim {
    LeaseOwnerClaim {
        pid: Some(pid),
        cwd: Some(std::env::temp_dir().to_string_lossy().into_owned()),
        label: Some("bench".to_string()),
    }
}

fn grant(owner: LeaseOwner) -> ExclusiveGrant<'static> {
    ExclusiveGrant {
        client_id: "client",
        description: "pin test",
        track_serial: false,
        ttl_seconds: None,
        owner,
    }
}

fn manager() -> DeviceManager {
    let manager = DeviceManager::new();
    manager.insert_test_device("COM3");
    manager
}

#[test]
fn a_claim_needs_a_pid_and_an_absolute_directory() {
    let complete = claim(std::process::id());
    let without = |edit: fn(&mut LeaseOwnerClaim)| {
        let mut claim = complete.clone();
        edit(&mut claim);
        claim
    };
    for incomplete in [
        LeaseOwnerClaim::default(),
        without(|claim| claim.pid = None),
        without(|claim| claim.pid = Some(0)),
        without(|claim| claim.cwd = None),
        without(|claim| claim.cwd = Some(String::new())),
        without(|claim| claim.cwd = Some("relative/dir".to_string())),
    ] {
        let message = LeaseOwner::from_claim(Some(&incomplete))
            .unwrap_err()
            .message();
        assert!(message.contains("--owner-pid"), "{message}");
        assert!(message.contains("owner.cwd"), "{message}");
    }
    assert!(LeaseOwner::from_claim(None).is_err());

    let owner = LeaseOwner::from_claim(Some(&complete)).unwrap();
    assert_eq!(owner.pid, std::process::id());
    assert!(owner.start_stamp.is_some());
    assert!(owner.to_string().contains("bench"), "{owner}");
}

#[test]
fn a_claim_for_an_exited_process_is_refused() {
    let other = OtherProcess::start();
    let pid = other.0.id();
    other.exit();
    let message = LeaseOwner::from_claim(Some(&claim(pid)))
        .unwrap_err()
        .message();
    assert!(message.contains("is not running"), "{message}");
    assert!(message.contains(&pid.to_string()), "{message}");
}

#[test]
fn an_exclusive_lease_ends_when_its_owner_exits() {
    let manager = manager();
    let other = OtherProcess::start();
    let lease = manager
        .acquire_exclusive_for("COM3", grant(other.owner()))
        .unwrap();
    let refusal = manager.admit_operation("COM3", None).unwrap_err().message();
    assert!(
        refusal.contains(&format!("pid {}", lease.owner.unwrap().pid)),
        "{refusal}"
    );
    assert!(refusal.contains("pin test"), "{refusal}");

    other.exit();

    manager.admit_operation("COM3", None).unwrap();
    assert!(
        manager
            .get_device_status("COM3")
            .unwrap()
            .active_exclusive_lease()
            .is_none()
    );
    manager
        .acquire_exclusive("COM3", "next", "next", false)
        .unwrap();
}

#[test]
fn a_reused_pid_does_not_keep_the_lease() {
    let manager = manager();
    let mut owner = LeaseOwner::this_process();
    owner.start_stamp = Some("an earlier process with this pid".to_string());
    manager.acquire_exclusive_for("COM3", grant(owner)).unwrap();
    manager.admit_operation("COM3", None).unwrap();
}

#[test]
fn release_without_an_id_keeps_another_owners_lease() {
    let manager = manager();
    let other = OtherProcess::start();
    let lease = manager
        .acquire_exclusive_for("COM3", grant(other.owner()))
        .unwrap();
    let this = LeaseOwner::this_process();

    for caller in [None, Some(&this)] {
        let message = manager
            .release_device_leases("COM3", caller, false)
            .unwrap_err();
        assert!(message.contains("--force"), "{message}");
        assert!(message.contains("pin test"), "{message}");
    }
    assert!(
        manager
            .admit_operation("COM3", Some(&lease.lease_id))
            .is_ok()
    );
    assert!(manager.admit_operation("COM3", None).is_err());

    // The caller's own monitor lease goes; the other owner's lease stays.
    manager
        .acquire_monitor("COM3", "mine", "", false, Some(this.clone()))
        .unwrap();
    assert_eq!(
        manager.release_device_leases("COM3", Some(&this), false),
        Ok(1)
    );
    assert!(manager.admit_operation("COM3", None).is_err());

    assert_eq!(
        manager.release_device_leases("COM3", Some(&other.owner()), false),
        Ok(1)
    );
    manager.admit_operation("COM3", None).unwrap();
    assert_eq!(
        manager.release_device_leases("COM3", Some(&this), false),
        Ok(0),
        "a free board has nothing to refuse"
    );
    other.exit();
}

#[test]
fn two_agents_in_one_process_are_told_apart_by_label() {
    let manager = manager();
    let labelled = |label: Option<&str>| LeaseOwner {
        label: label.map(str::to_string),
        ..LeaseOwner::this_process()
    };
    manager
        .acquire_exclusive_for("COM3", grant(labelled(Some("first"))))
        .unwrap();
    for caller in [None, Some("second")] {
        assert!(
            manager
                .release_device_leases("COM3", Some(&labelled(caller)), false)
                .is_err()
        );
    }
    assert_eq!(
        manager.release_device_leases("COM3", Some(&labelled(Some("first"))), false),
        Ok(1)
    );
}

#[test]
fn a_takeover_reports_the_lease_it_replaced() {
    let manager = manager();
    let other = OtherProcess::start();
    let held = manager
        .acquire_exclusive_for("COM3", grant(other.owner()))
        .unwrap();
    let (lease, preempted) = manager
        .preempt_device(
            "COM3",
            "owner agreed",
            ExclusiveGrant {
                ttl_seconds: std::num::NonZeroU32::new(60),
                ..grant(LeaseOwner::this_process())
            },
        )
        .unwrap();
    assert_eq!(preempted.unwrap().lease_id, held.lease_id);
    assert_eq!(lease.expires_at, Some(lease.acquired_at + 60.0));
    assert_eq!(lease.description, "pin test");
    other.exit();
}

#[tokio::test]
async fn a_daemon_restart_keeps_live_owners_and_frees_exited_ones() {
    let cache = tempfile::tempdir().unwrap();
    let path = cache.path().join("device-leases.json");
    let first = DeviceManager::with_lease_store(&path).await.unwrap();
    first.insert_test_device("COM3");
    let other = OtherProcess::start();
    let lease = first
        .acquire_exclusive_for("COM3", grant(other.owner()))
        .unwrap();
    drop(first);

    let second = DeviceManager::with_lease_store(&path).await.unwrap();
    let message = second.admit_operation("COM3", None).unwrap_err().message();
    assert!(message.contains(&lease.owner.unwrap().cwd), "{message}");
    drop(second);

    other.exit();
    let third = DeviceManager::with_lease_store(&path).await.unwrap();
    assert!(!third.has_saved_exclusive_leases());
    third.admit_operation("COM3", None).unwrap();
}

#[tokio::test]
async fn a_lease_saved_before_owners_existed_still_loads() {
    let cache = tempfile::tempdir().unwrap();
    let path = cache.path().join("device-leases.json");
    let saved = serde_json::json!([{
        "port": "COM3",
        "device_id": "1234:5678",
        "serial_number": "TEST-SERIAL",
        "lease": {
            "lease_id": "old-lease",
            "client_id": "old-client",
            "lease_type": "exclusive",
            "description": "from an older fbuild",
            "acquired_at": 1.0,
            "track_serial": false
        }
    }]);
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();

    let manager = DeviceManager::with_lease_store(&path).await.unwrap();
    let message = manager.admit_operation("COM3", None).unwrap_err().message();
    assert!(message.contains("client 'old-client'"), "{message}");
    manager.admit_operation("COM3", Some("old-lease")).unwrap();
    manager.release_lease("old-lease").unwrap();
    manager.admit_operation("COM3", None).unwrap();
}
