//! Policy and wiring tests for `FBUILD_DISABLE_BACKGROUND_GC` (#2410 AC2).
//!
//! The policy is a pure function over the flag's raw value, so these tests
//! never touch the process environment: `plan_from_env()` is the thin
//! adapter, and `cargo test` may run these in parallel with anything else.
use super::*;

const BOTH_ON: CacheMaintenance = CacheMaintenance {
    startup_reconcile: true,
    periodic_gc: true,
};

const BOTH_OFF: CacheMaintenance = CacheMaintenance {
    startup_reconcile: false,
    periodic_gc: false,
};

#[test]
fn unset_keeps_both_sweeps_on() {
    assert_eq!(
        plan(None),
        BOTH_ON,
        "an unset flag must not disable a sweep"
    );
}

#[test]
fn every_truthy_spelling_turns_both_sweeps_off() {
    for value in ["1", "true", "TRUE", " true ", "\ton\n", "yes", "on"] {
        assert_eq!(plan(Some(value)), BOTH_OFF, "{value:?} must disable both");
    }
}

#[test]
fn falsy_and_malformed_spellings_keep_the_default() {
    // A typo (`ture`) and an out-of-contract value (`-1`) must never disable
    // a sweep: the daemon keeps its default behaviour instead of silently
    // depending on a misspelled export.
    for value in ["", "0", "off", "no", "false", "ture", "-1", "2", "y"] {
        assert_eq!(plan(Some(value)), BOTH_ON, "{value:?} must keep both");
    }
}

#[tokio::test]
async fn a_disabled_plan_spawns_no_sweep() {
    assert!(
        spawn_startup_reconciliation(BOTH_OFF).is_none(),
        "a disabled plan must not spawn the startup reconciliation"
    );
    assert!(
        spawn_periodic_gc(
            BOTH_OFF,
            Arc::new(Mutex::new(())),
            Arc::new(AtomicBool::new(false)),
        )
        .is_none(),
        "a disabled plan must not spawn the periodic GC loop"
    );
}

#[tokio::test]
async fn an_enabled_plan_spawns_both_sweeps() {
    let reconcile = spawn_startup_reconciliation(BOTH_ON);
    assert!(
        reconcile.is_some(),
        "the default plan must spawn the startup reconciliation"
    );
    reconcile.unwrap().abort();
    let gc = spawn_periodic_gc(
        BOTH_ON,
        Arc::new(Mutex::new(())),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(
        gc.is_some(),
        "the default plan must spawn the periodic GC loop"
    );
    gc.unwrap().abort();
}

/// A daemon with nothing running must not defer: the idle tree is exactly what
/// the budget pass exists to reclaim.
#[test]
fn an_idle_daemon_does_not_defer_the_sweep() {
    let idle = AtomicBool::new(false);
    assert!(
        !deferred_while_operation_in_progress(&idle),
        "an idle daemon must let the periodic pass run"
    );
}

/// The guard that decides a tick lives in `maybe_run_gc` -- the function the
/// spawned loop calls -- so this exercises the real entry point rather than a
/// re-implementation of its predicate. A build holds this flag for its whole
/// lifetime (see `OperationGuard`), and a toolchain install holds no cache
/// lease, so the deferral is what keeps a warm toolchain from being evicted
/// between `validate_install` and the compiler's first use (#2556, #1341).
#[tokio::test]
async fn a_running_operation_defers_the_periodic_pass() {
    let building = Arc::new(AtomicBool::new(true));
    assert!(
        !maybe_run_gc(&Mutex::new(()), &building).await,
        "a build in flight must defer the sweep instead of evicting its toolchain"
    );

    // With the operation gone the same call reaches the sweep. That path opens
    // the real cache root, so the test stops at the deferral above; the
    // predicate test below covers the idle verdict without touching a cache.
    building.store(false, Ordering::Release);
    assert!(!deferred_while_operation_in_progress(&building));

    // A deferral must not leave the shared mutex held: the next tick has to
    // acquire it again (the manual `/api/cache/gc` endpoint serializes on it).
    let busy = Arc::new(AtomicBool::new(true));
    let mutex = Arc::new(Mutex::new(()));
    assert!(!maybe_run_gc(&mutex, &busy).await);
    let guard = mutex.try_lock();
    assert!(guard.is_ok(), "a deferred pass must release the GC mutex");
}
