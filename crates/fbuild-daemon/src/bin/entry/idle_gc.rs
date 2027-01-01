//! Catch-up budget pass for daemons that idle out before the periodic loop
//! gets to run.
//!
//! The periodic GC waits 60 s after startup and defers while an operation is in
//! flight, so a daemon with a short idle window, or one that was building at
//! the 60 s mark, exited without ever collecting. The time of the last
//! completed pass is kept on disk; when it is older than [`OVERDUE_AFTER`], the
//! daemon runs one pass as soon as it goes idle.
//!
//! The pass never makes anyone wait: operations do not take the GC mutex, the
//! pass stops before its next eviction once the daemon is busy or stopping, and
//! self-eviction is held for at most [`PASS_BUDGET`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crate::context::DaemonContext;

use super::cache_maintenance;
use super::self_eviction::try_self_evict;

/// How old the last completed pass must be before an idle daemon runs one.
const OVERDUE_AFTER: Duration = Duration::from_secs(60 * 60);
/// Quiet time before the pass starts: a freshly spawned daemon is empty until
/// its first request arrives.
const SETTLE: Duration = Duration::from_secs(2);
/// No eviction starts after this long. An unfinished pass is not stamped, so
/// the next daemon carries on.
const PASS_BUDGET: Duration = Duration::from_secs(20);
/// At most one catch-up pass per idle window.
pub struct IdleGc {
    enabled: bool,
    attempted: bool,
    running: Arc<AtomicBool>,
}

impl IdleGc {
    /// Follows `FBUILD_DISABLE_BACKGROUND_GC` like the other sweeps.
    pub fn from_env() -> Self {
        Self::new(cache_maintenance::plan_from_env().periodic_gc)
    }

    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            attempted: false,
            running: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The maintenance loop's tick: start the catch-up pass if one is due, then
    /// answer [`try_self_evict`], holding eviction while the pass runs.
    pub fn evict_after_catch_up(
        &mut self,
        ctx: &Arc<DaemonContext>,
        empty_since: &mut Option<Instant>,
        timeout: Duration,
    ) -> bool {
        let now = Instant::now();
        match *empty_since {
            Some(since) if now.duration_since(since) >= SETTLE.min(timeout / 2) => {
                self.start(ctx, catch_up);
            }
            Some(_) => {}
            None => self.attempted = false,
        }
        let timeout = if self.running.load(Ordering::Acquire) {
            timeout.max(PASS_BUDGET + SETTLE)
        } else {
            timeout
        };
        try_self_evict(ctx, empty_since, now, timeout)
    }

    fn start<F>(&mut self, ctx: &Arc<DaemonContext>, pass: F)
    where
        F: FnOnce(&dyn Fn() -> bool) + Send + 'static,
    {
        if !self.enabled || self.attempted || !ctx.is_empty() {
            return;
        }
        // A held mutex means a pass is already running; do not queue behind it.
        let Ok(guard) = Arc::clone(&ctx.gc_mutex).try_lock_owned() else {
            return;
        };
        self.attempted = true;
        self.running.store(true, Ordering::Release);
        let running = Arc::clone(&self.running);
        let ctx = Arc::clone(ctx);
        tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + PASS_BUDGET;
            pass(&|| {
                Instant::now() < deadline
                    && ctx.is_empty()
                    && !ctx.is_shutting_down.load(Ordering::Acquire)
            });
            drop(guard);
            running.store(false, Ordering::Release);
        });
    }
}

fn catch_up(keep_going: &dyn Fn() -> bool) {
    let due = fbuild_packages::DiskCache::open()
        .is_ok_and(|cache| cache.gc_pass_overdue(OVERDUE_AFTER, SystemTime::now()));
    if due {
        cache_maintenance::sweep_and_log(keep_going);
    }
}

#[cfg(test)]
#[path = "idle_gc_tests.rs"]
mod tests;
