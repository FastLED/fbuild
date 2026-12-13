//! Daemon entry tests: single-flight listener detection and PID liveness.
//!
//! The "nothing is listening" half of the single-flight test must tolerate a
//! parallel daemon test grabbing the released ephemeral port in the
//! bind→drop→probe gap (FastLED/fbuild#2286), so it retries a handful of
//! freshly released ports instead of asserting on the first one.
use super::*;

#[tokio::test]
async fn another_daemon_is_listening_detects_a_live_listener() {
    // FastLED/fbuild#1010: a live listener on the endpoint → yield (true);
    // a free port → retry (false).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bound = listener.local_addr().unwrap();
    assert!(
        another_daemon_is_listening(&bound).await,
        "should detect the live listener we just bound"
    );

    // A port with nothing listening → false. Releasing a listener returns its
    // number to the ephemeral pool, and any concurrently running daemon test
    // can bind it before our probe runs; that read as "owned" and ejected
    // merge_group run 47702451935 (#2286). Retry over fresh ports so only a
    // probe that reports EVERY released port as live can fail.
    let mut found_silent = false;
    for _ in 0..8 {
        let free = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
            // `l` dropped here → port no longer listening.
        };
        if !another_daemon_is_listening(&free).await {
            found_silent = true;
            break;
        }
    }
    assert!(
        found_silent,
        "eight freshly released ports all read as owned: a free port must not be reported as owned"
    );
}

#[test]
fn is_pid_alive_returns_true_for_self() {
    // Our own PID must always be reported alive — this confirms the
    // OpenProcess/kill probe is wired up correctly on each platform.
    assert!(
        is_pid_alive(std::process::id()),
        "is_pid_alive(self) must return true"
    );
}

#[test]
fn is_pid_alive_returns_false_for_obviously_dead_pid() {
    // PID 0 is reserved (Windows: System Idle Process; Unix: kernel
    // task scheduler) and the OpenProcess / kill(0,0) probes both
    // refuse to operate on it. Use a very large PID instead, well
    // outside any plausible PID range.
    let likely_dead: u32 = 4_000_000_000;
    assert!(
        !is_pid_alive(likely_dead),
        "is_pid_alive({}) must return false",
        likely_dead
    );
}

#[tokio::test]
async fn periodic_project_lock_cleanup_does_not_evict_lock_with_external_arc_clone() {
    use crate::context::DaemonContext;
    use fbuild_core::path::NormalizedPath;
    use std::path::Path;
    use std::sync::Arc;

    let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
    let ctx = DaemonContext::new(0, shutdown_tx, "entry-lock-cleanup-test".to_string());

    let external_project = Path::new("/tmp/fbuild-periodic-external-arc");
    let unreferenced_project = Path::new("/tmp/fbuild-periodic-unreferenced");
    let held_project = Path::new("/tmp/fbuild-periodic-held");

    let external_key = NormalizedPath::from(external_project);
    let unreferenced_key = NormalizedPath::from(unreferenced_project);
    let held_key = NormalizedPath::from(held_project);

    // 1. Unlocked lock with an external Arc clone (concurrent build between
    //    `ctx.project_lock(&p)` and `.lock().await`). Must NOT be evicted.
    let external = ctx.project_lock(external_project);
    // 2. Truly unreferenced unlocked lock. MUST be evicted.
    drop(ctx.project_lock(unreferenced_project));
    // 3. Actively locked project lock. Must NOT be evicted.
    let held = ctx.project_lock(held_project);
    let held_guard = held.lock().await;

    let cleared = cleanup_stale_project_locks(&ctx);

    assert_eq!(
        cleared, 1,
        "only the truly unreferenced unlocked project lock should be evicted"
    );
    assert!(!ctx.project_locks.contains_key(&unreferenced_key));
    assert!(ctx.project_locks.contains_key(&held_key));
    assert!(
        ctx.project_locks.contains_key(&external_key),
        "periodic cleanup evicted a project lock that still had an external Arc holder"
    );
    let reacquired = ctx.project_lock(external_project);
    assert!(
        Arc::ptr_eq(&external, &reacquired),
        "periodic cleanup replaced the project lock under an active external Arc holder"
    );

    // Dropping every external Arc reference makes the entry eligible for eviction.
    drop(reacquired);
    drop(external);
    assert_eq!(cleanup_stale_project_locks(&ctx), 1);
    assert!(!ctx.project_locks.contains_key(&external_key));

    // Releasing the held mutex + its Arc makes the final entry eligible too.
    drop(held_guard);
    drop(held);
    assert_eq!(cleanup_stale_project_locks(&ctx), 1);
    assert!(ctx.project_locks.is_empty());
}
