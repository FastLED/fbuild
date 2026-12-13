//! Preemption cleanup tests for `clear_preemption` / `reset` recovery
//! (FastLED/fbuild#2319). Split from `manager/tests.rs` to keep it under the
//! 1000-LOC gate.

use super::super::*;

/// FastLED/fbuild#2319: `clear_preemption` after `preempt_for_deploy` must
/// clear `deploy_pending_ports`, `deploy_preempted_keys`, and `preemption` so
/// waiting `/ws/serial-monitor` sessions do not spin for 5 minutes.
#[tokio::test]
async fn clear_preemption_clears_deploy_recovery_pending_and_preempted_keys() {
    let manager = SharedSerialManager::new();
    manager
        .preempt_for_deploy("COM_RESET_TEST", "reset".into(), "req-reset-1".into())
        .await
        .unwrap();
    assert!(manager.is_deploy_recovery_pending("COM_RESET_TEST"));
    assert!(manager.is_preempted("COM_RESET_TEST").await);

    manager.clear_preemption("COM_RESET_TEST").await;

    assert!(
        !manager.is_deploy_recovery_pending("COM_RESET_TEST"),
        "deploy_pending_ports must be cleared after clear_preemption"
    );
    assert!(
        !manager.is_preempted("COM_RESET_TEST").await,
        "preemption lock must be released after clear_preemption"
    );
    assert!(
        manager
            .deploy_preempted_keys
            .get("COM_RESET_TEST")
            .is_none(),
        "deploy_preempted_keys must be cleared after clear_preemption"
    );
}

/// FastLED/fbuild#2319: `clear_preemption` must notify queued
/// `preempt_for_deploy_waiting` callers and preserve logical port aliases from
/// prior deploy renumbering.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_preemption_notifies_waiters_and_preserves_renumbered_alias() {
    let manager = Arc::new(SharedSerialManager::new());

    // Simulate a previous deploy that renumbered COM_ORIG -> COM_RENUMBERED.
    manager
        .preempt_for_deploy("COM_ORIG", "deploy".into(), "deploy-1".into())
        .await
        .unwrap();
    manager
        .complete_deploy_preemption("COM_ORIG", "COM_RENUMBERED")
        .await;
    assert_eq!(manager.resolve_port_key("COM_ORIG"), "COM_RENUMBERED");

    // Now a reset preempts COM_RENUMBERED (removing port_aliases on close).
    manager
        .preempt_for_deploy("COM_RENUMBERED", "reset".into(), "reset-1".into())
        .await
        .unwrap();
    manager.port_aliases.remove("COM_ORIG");
    assert!(manager.is_deploy_recovery_pending("COM_RENUMBERED"));

    let waiter_mgr = Arc::clone(&manager);
    let waiter = tokio::spawn(async move {
        waiter_mgr
            .preempt_for_deploy_waiting(
                "COM_RENUMBERED",
                "deploy".into(),
                "deploy-2".into(),
                Duration::from_secs(5),
                |_, _| {},
            )
            .await
    });

    // Give the waiter a moment to register on `PreemptionTracker::released`.
    tokio::time::sleep(Duration::from_millis(50)).await;
    manager.clear_preemption("COM_RENUMBERED").await;

    waiter
        .await
        .unwrap()
        .expect("queued waiter must acquire once clear_preemption releases the port");
    assert_eq!(manager.deploy_recovery_port("COM_ORIG"), "COM_RENUMBERED");

    // Release the second deploy cleanly and verify recovery pending is cleared
    // and the logical alias is restored to the physical port.
    manager.clear_preemption("COM_RENUMBERED").await;
    assert_eq!(manager.resolve_port_key("COM_ORIG"), "COM_RENUMBERED");
    assert!(!manager.is_deploy_recovery_pending("COM_RENUMBERED"));
    assert!(!manager.is_deploy_recovery_pending("COM_ORIG"));
}

#[tokio::test]
async fn cancelled_close_for_deploy_releases_preemption() {
    let manager = SharedSerialManager::new();
    let port = "COM_CANCELLED_DEPLOY";
    let (finish, wait) = tokio::sync::oneshot::channel::<()>();
    let mut session = SerialSession::new(port.to_string(), 115200);
    session.is_open = true;
    session.reader_handle = Some(tokio::spawn(async move {
        let _ = wait.await;
    }));
    manager.sessions.insert(port.to_string(), session);

    tokio::select! {
        biased;
        result = manager.preempt_for_deploy(port, "deploy".into(), "request".into()) => {
            panic!("close completed before its reader was released: {result:?}");
        }
        () = std::future::ready(()) => {}
    }
    // close_port removed the session, then blocked on the reader. The select
    // has now dropped the preemption future.
    assert!(!manager.sessions.contains_key(port));
    drop(finish);
    assert!(!manager.is_preempted(port).await);
    assert!(!manager.is_deploy_recovery_pending(port));
    assert!(!manager.deploy_preempted_keys.contains_key(port));
}
