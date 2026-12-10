//! FastLED/fbuild#2375: `POST /api/deploy` preemption must be guarded by an
//! RAII `Drop` guard so mid-flight future cancellation (client disconnect) or
//! panics release `PreemptionTracker`, `deploy_pending_ports`, and
//! `deploy_preempted_keys`, while normal completion/failure paths disarm the
//! guard and preserve `complete_deploy_preemption` / `fail_deploy_preemption`
//! semantics.

use super::deploy_port_wait::{
    DeployPreemptionGuard, NO_HEALTHY_RECOVERY_PORT_MSG, run_with_deploy_preemption,
};
use crate::context::DaemonContext;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn fresh_ctx() -> Arc<DaemonContext> {
    let (tx, _rx) = tokio::sync::watch::channel(false);
    Arc::new(DaemonContext::new(8765, tx, "unknown".to_string()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deploy_preemption_clears_recovery_pending_on_cancellation() {
    const PORT: &str = "COM_DEPLOY_CANCEL_TEST";
    let ctx = fresh_ctx();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (_release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

    let task_ctx = Arc::clone(&ctx);
    let handle = tokio::spawn(async move {
        run_with_deploy_preemption(
            &task_ctx,
            Some(PORT),
            "deploy (cancel test)".to_string(),
            "req-deploy-cancel".to_string(),
            Duration::from_secs(5),
            async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                (Some(PORT.to_string()), ())
            },
        )
        .await
    });

    entered_rx
        .await
        .expect("deploy work future must start after preemption");
    assert!(
        ctx.serial_manager.is_deploy_recovery_pending(PORT),
        "port must be marked recovery-pending while deploy is in flight"
    );
    assert!(ctx.serial_manager.is_preempted(PORT).await);

    // Queue a second deploy waiter to verify cancellation wakes waiters cleanly.
    let waiter_mgr = Arc::clone(&ctx.serial_manager);
    let waiter = tokio::spawn(async move {
        waiter_mgr
            .preempt_for_deploy_waiting(
                PORT,
                "deploy (queued waiter)".to_string(),
                "req-deploy-waiter".to_string(),
                Duration::from_secs(5),
                |_, _| {},
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Simulate HTTP client disconnect / Axum future cancellation mid-deploy.
    handle.abort();
    let _ = handle.await;

    // Wait briefly so we can verify whether the waiter acquired preemption or
    // whether preemption remained wedged.
    let waiter_result = tokio::time::timeout(Duration::from_millis(500), waiter).await;

    match waiter_result {
        Ok(Ok(Ok(()))) => {
            // The waiter woke up and acquired preemption cleanly after Drop
            // released the cancelled deploy; release the waiter and verify
            // everything is clear.
            ctx.serial_manager.clear_preemption(PORT).await;
        }
        other => {
            // If the waiter did not wake up, check the underlying state directly
            // so the assertion clearly identifies the wedged condition.
            assert!(
                !ctx.serial_manager.is_deploy_recovery_pending(PORT),
                "RAII guard must clear deploy_pending_ports when deploy future is cancelled (waiter={other:?})"
            );
            assert!(
                !ctx.serial_manager.is_preempted(PORT).await,
                "RAII guard must release preemption when deploy future is cancelled (waiter={other:?})"
            );
            panic!("queued waiter did not acquire preemption after cancellation: {other:?}");
        }
    }

    assert!(
        !ctx.serial_manager.is_deploy_recovery_pending(PORT),
        "deploy_pending_ports must be clear after cleanup"
    );
    assert!(
        !ctx.serial_manager.is_preempted(PORT).await,
        "preemption must be clear after cleanup"
    );
}

#[tokio::test]
async fn deploy_preemption_clears_recovery_pending_on_panic() {
    const PORT: &str = "COM_DEPLOY_PANIC_TEST";
    let ctx = fresh_ctx();
    let task_ctx = Arc::clone(&ctx);

    let handle = tokio::spawn(async move {
        run_with_deploy_preemption(
            &task_ctx,
            Some(PORT),
            "deploy (panic test)".to_string(),
            "req-deploy-panic".to_string(),
            Duration::from_secs(5),
            async {
                panic!("simulated panic inside deploy pipeline");
                #[allow(unreachable_code)]
                (Some(PORT.to_string()), ())
            },
        )
        .await
    });

    let join_err = handle.await.expect_err("deploy task must panic");
    assert!(join_err.is_panic());
    assert!(
        !ctx.serial_manager.is_deploy_recovery_pending(PORT),
        "RAII guard must clear deploy_pending_ports on panic"
    );
    assert!(
        !ctx.serial_manager.is_preempted(PORT).await,
        "RAII guard must release preemption on panic"
    );
}

#[tokio::test]
async fn deploy_preemption_complete_disarms_guard_and_preserves_renumbered_alias() {
    const ORIG: &str = "COM_DEPLOY_ORIG";
    const RENUMBERED: &str = "COM_DEPLOY_RENUMBERED";
    let ctx = fresh_ctx();

    let output = run_with_deploy_preemption(
        &ctx,
        Some(ORIG),
        "deploy (renumber test)".to_string(),
        "req-deploy-ok".to_string(),
        Duration::from_secs(5),
        async { (Some(RENUMBERED.to_string()), 42usize) },
    )
    .await
    .expect("deploy preemption should succeed");

    assert_eq!(output, 42);
    assert!(!ctx.serial_manager.is_deploy_recovery_pending(ORIG));
    assert!(!ctx.serial_manager.is_deploy_recovery_pending(RENUMBERED));
    assert!(!ctx.serial_manager.is_preempted(ORIG).await);
    assert!(!ctx.serial_manager.is_preempted(RENUMBERED).await);
    assert_eq!(ctx.serial_manager.deploy_recovery_port(ORIG), RENUMBERED);
    assert_eq!(ctx.serial_manager.deploy_recovery_failure(ORIG), None);

    // Preempting the original logical port must resolve through the updated
    // alias to the recovered physical port, proving `complete_deploy_preemption`
    // alias semantics were preserved.
    ctx.serial_manager
        .preempt_for_deploy(
            ORIG,
            "deploy (follow-up)".to_string(),
            "req-deploy-next".to_string(),
        )
        .await
        .unwrap();
    assert!(ctx.serial_manager.is_preempted(RENUMBERED).await);
    ctx.serial_manager.clear_preemption(ORIG).await;
}

#[tokio::test]
async fn deploy_preemption_fail_disarms_guard_and_preserves_recovery_failure() {
    const PORT: &str = "COM_DEPLOY_FAIL_TEST";
    let ctx = fresh_ctx();

    let output = run_with_deploy_preemption(
        &ctx,
        Some(PORT),
        "deploy (fail recovery test)".to_string(),
        "req-deploy-fail".to_string(),
        Duration::from_secs(5),
        async { (None, "no-port") },
    )
    .await
    .expect("deploy preemption should return work output even when recovery fails");

    assert_eq!(output, "no-port");
    assert!(!ctx.serial_manager.is_deploy_recovery_pending(PORT));
    assert!(!ctx.serial_manager.is_preempted(PORT).await);
    assert_eq!(
        ctx.serial_manager.deploy_recovery_failure(PORT).as_deref(),
        Some(NO_HEALTHY_RECOVERY_PORT_MSG),
        "disarmed guard must not wipe deploy_failed_ports via clear_preemption_sync"
    );
}

#[tokio::test]
async fn deploy_preemption_conflict_does_not_clear_existing_holder() {
    const PORT: &str = "COM_DEPLOY_BUSY_TEST";
    let ctx = fresh_ctx();
    ctx.serial_manager
        .preempt_for_deploy(
            PORT,
            "deploy (holder)".to_string(),
            "req-holder".to_string(),
        )
        .await
        .unwrap();

    let work_ran = Arc::new(AtomicBool::new(false));
    let work_ran_flag = Arc::clone(&work_ran);
    let err = run_with_deploy_preemption(
        &ctx,
        Some(PORT),
        "deploy (competing)".to_string(),
        "req-competing".to_string(),
        Duration::ZERO,
        async move {
            work_ran_flag.store(true, Ordering::SeqCst);
            (Some(PORT.to_string()), ())
        },
    )
    .await
    .expect_err("competing deploy must fail when port wait budget expires");

    assert!(err.to_string().contains("req-holder"), "{err}");
    assert!(!work_ran.load(Ordering::SeqCst));
    assert!(
        ctx.serial_manager.is_deploy_recovery_pending(PORT),
        "failed acquisition must not clear the existing holder's pending state"
    );
    assert!(
        ctx.serial_manager.is_preempted(PORT).await,
        "failed acquisition must not clear the existing holder's preemption"
    );

    ctx.serial_manager.clear_preemption(PORT).await;
}

#[tokio::test]
async fn deploy_preemption_without_port_runs_work_directly() {
    let ctx = fresh_ctx();
    let result = run_with_deploy_preemption(
        &ctx,
        None,
        "deploy (no port)".to_string(),
        "req-no-port".to_string(),
        Duration::from_secs(5),
        async { (None, "ran") },
    )
    .await
    .expect("deploy without port must run work");
    assert_eq!(result, "ran");
}

#[tokio::test]
async fn deploy_preemption_guard_disarm_skips_drop_cleanup() {
    const PORT: &str = "COM_DEPLOY_DISARM_TEST";
    let ctx = fresh_ctx();
    ctx.serial_manager
        .preempt_for_deploy(PORT, "deploy".to_string(), "req-disarm".to_string())
        .await
        .unwrap();

    let mut guard = DeployPreemptionGuard::new(Arc::clone(&ctx.serial_manager), PORT.to_string());
    guard.disarm();
    drop(guard);

    assert!(
        ctx.serial_manager.is_deploy_recovery_pending(PORT),
        "disarmed guard must not clear deploy_pending_ports on drop"
    );
    assert!(
        ctx.serial_manager.is_preempted(PORT).await,
        "disarmed guard must not release preemption on drop"
    );

    ctx.serial_manager.clear_preemption(PORT).await;
}
