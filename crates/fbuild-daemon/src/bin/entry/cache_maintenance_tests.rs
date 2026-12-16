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
        spawn_periodic_gc(BOTH_OFF, Arc::new(Mutex::new(()))).is_none(),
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
    let gc = spawn_periodic_gc(BOTH_ON, Arc::new(Mutex::new(())));
    assert!(
        gc.is_some(),
        "the default plan must spawn the periodic GC loop"
    );
    gc.unwrap().abort();
}
