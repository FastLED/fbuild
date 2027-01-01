//! Daemon-owned disk-cache sweeps and the policy that can turn them off.
//!
//! Two sweeps mutate the on-disk cache root while the daemon runs: a startup
//! `reconcile()` (partial installs and orphan files left by a crashed
//! predecessor) and a 5-minute `run_gc()` budget pass. On a host where one
//! cache root is shared by sibling daemons -- the Dell forge-pool slots on
//! `/opt/forge-cache` (FastLED/fbuild#2410) -- a sweep started by slot A
//! deletes a staging directory slot B is filling and evicts entries slot B is
//! about to compile against. The `.install.lock` plus grace-window guards keep
//! `reconcile()` from deleting a live sibling's install (#2410 AC1), but the
//! remaining race -- and the cross-PID-namespace `is_pid_alive` false positive
//! in the GC loop -- is not worth running at all when a host-level sweep
//! already owns the tree.
//!
//! `FBUILD_DISABLE_BACKGROUND_GC=1` therefore turns both sweeps off, and CI
//! exports it on every self-hosted slot. The flag follows the canonical truth
//! table in `fbuild_core::env_flag`, so `=0`/`=off` keep the default and a
//! typo never disables the sweeps by accident.
//!
//! Independently of the flag, the periodic pass never runs while the daemon
//! has an operation in flight (`deferred_while_operation_in_progress`).
//! `run_gc` skips *pinned* rows, but a toolchain or framework install holds no
//! `Lease` for the life of the build that validated it: recency is the only
//! thing protecting it, and a budget pass that reaches it deletes the tree
//! between `validate_install` and the compiler's first use (FastLED/fbuild#1341
//! lost a warm toolchain to exactly this, and #2556 saw the failure land as
//! `as: unrecognized option '--longcalls'` once the toolchain's own assembler
//! was gone). Deferring one interval costs nothing -- the pass is a budget
//! sweep, not a deadline.
//!
//! The same flag is read again before every eviction, so an operation that
//! starts while a pass is already running ends that pass. A build in a sibling
//! daemon raises no flag here; `BACKGROUND_GC_IDLE_FLOOR` covers it by keeping
//! everything used recently.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fbuild_core::env_flag;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

/// Turns both daemon-owned cache sweeps off (see the module docs).
pub const DISABLE_BACKGROUND_GC_ENV: &str = "FBUILD_DISABLE_BACKGROUND_GC";

/// Which daemon-owned cache sweeps may run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheMaintenance {
    pub startup_reconcile: bool,
    pub periodic_gc: bool,
}

/// Decide the sweeps from the flag's raw value.
///
/// `None` (unset), every falsy spelling and every unrecognised spelling keep
/// both sweeps on: the only way to disable them is an explicit truthy value.
pub fn plan(value: Option<&str>) -> CacheMaintenance {
    let disabled = value.is_some_and(|raw| env_flag::parse(raw) == Some(true));
    CacheMaintenance {
        startup_reconcile: !disabled,
        periodic_gc: !disabled,
    }
}

/// [`plan`] against the process environment.
pub fn plan_from_env() -> CacheMaintenance {
    plan(std::env::var(DISABLE_BACKGROUND_GC_ENV).ok().as_deref())
}

/// Is a build or deploy running right now?
///
/// `DaemonContext::operation_in_progress` is the same flag that vetoes
/// self-eviction and non-forced shutdown, so a busy daemon defers the budget
/// pass on every signal an operation already raises.
pub fn deferred_while_operation_in_progress(operation_in_progress: &AtomicBool) -> bool {
    operation_in_progress.load(Ordering::Acquire)
}

/// Spawn the startup reconciliation sweep, or say that it was disabled.
pub fn spawn_startup_reconciliation(maintenance: CacheMaintenance) -> Option<JoinHandle<()>> {
    if !maintenance.startup_reconcile {
        tracing::info!(
            "startup reconciliation skipped: {} is set",
            DISABLE_BACKGROUND_GC_ENV
        );
        return None;
    }
    Some(tokio::spawn(async {
        match fbuild_packages::DiskCache::open() {
            Ok(dc) => match dc.reconcile() {
                Ok(report) => {
                    if report.orphan_files_removed > 0 || report.orphan_rows_cleaned > 0 {
                        tracing::info!(
                            "startup reconciliation: cleaned {} orphan files, {} orphan rows",
                            report.orphan_files_removed,
                            report.orphan_rows_cleaned,
                        );
                    }
                }
                Err(e) => tracing::warn!("startup reconciliation failed: {}", e),
            },
            Err(e) => tracing::debug!("could not open cache for reconciliation: {}", e),
        }
    }))
}

/// Spawn the 5-minute GC loop, or say that it was disabled.
///
/// The loop reads `operation_in_progress` on every tick and skips the pass
/// while a client is building or deploying (see the module docs).
pub fn spawn_periodic_gc(
    maintenance: CacheMaintenance,
    gc_mutex: Arc<Mutex<()>>,
    operation_in_progress: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    if !maintenance.periodic_gc {
        tracing::info!(
            "background GC skipped: {} is set",
            DISABLE_BACKGROUND_GC_ENV
        );
        return None;
    }
    Some(tokio::spawn(async move {
        // Wait 60s after startup before first GC to avoid slowing boot
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;

        let gc_interval = std::time::Duration::from_secs(300);
        loop {
            if !maybe_run_gc(&gc_mutex, &operation_in_progress).await {
                // The #2556 report signature: a build whose toolchain lost its
                // own assembler. Name the deferral so a build log cannot be
                // mistaken for an idle-tree sweep.
                tracing::info!(
                    "background GC deferred: an operation is in progress; retrying in {}s",
                    gc_interval.as_secs()
                );
            }
            tokio::time::sleep(gc_interval).await;
        }
    }))
}

/// Run one periodic tick: sweep the cache, unless a build or deploy is running.
///
/// Returns `false` when the pass was deferred, `true` when it swept. The
/// deferred path returns before the cache is opened, so a caller (or a test)
/// can prove the deferral without touching a real cache root -- and a live
/// build is guaranteed to see no eviction at all.
pub async fn maybe_run_gc(gc_mutex: &Mutex<()>, operation_in_progress: &Arc<AtomicBool>) -> bool {
    // Serialize with manual /api/cache/gc endpoint.
    // Scope the guard so it's dropped before the caller's sleep.
    let _guard = gc_mutex.lock().await;
    if deferred_while_operation_in_progress(operation_in_progress) {
        return false;
    }
    // FastLED/fbuild#808 (HIGH): `sweep_and_log` does sync filesystem I/O over
    // the cache tree. Match the `/api/cache/gc` handler and push the work onto
    // `spawn_blocking` so a slow disk does not peg a tokio worker.
    let busy = Arc::clone(operation_in_progress);
    let sweep = move || sweep_and_log(&|| !deferred_while_operation_in_progress(&busy));
    match tokio::task::spawn_blocking(sweep).await {
        Ok(()) => {}
        Err(e) => tracing::warn!("background GC task panicked: {}", e),
    }
    true
}

/// One budget pass over the cache root, and the log line that describes it.
///
/// The stores no index covers are swept in the same pass.
///
/// A pass that `keep_going` did not cut short is stamped, so idle daemons know
/// none is due (see `idle_gc`).
pub(super) fn sweep_and_log(keep_going: &dyn Fn() -> bool) {
    let interrupted = std::cell::Cell::new(false);
    let keep_going = || {
        let go = keep_going();
        interrupted.set(interrupted.get() || !go);
        go
    };
    let swept = fbuild_packages::DiskCache::open().and_then(|dc| {
        let report = dc.run_background_gc(&keep_going)?;
        fbuild_paths::janitor::sweep(std::time::SystemTime::now(), &keep_going);
        if !interrupted.get() {
            dc.record_completed_gc_pass();
        }
        Ok(report)
    });
    let report = match swept {
        Ok(report) => report,
        Err(e) => {
            tracing::warn!("background GC failed: {}", e);
            return;
        }
    };
    if report.total_bytes_freed() > 0 {
        tracing::info!(
            "background GC: freed {} installed ({} entries) + {} archives ({} entries)",
            format_bytes_compact(report.installed_bytes_freed),
            report.installed_evicted,
            format_bytes_compact(report.archive_bytes_freed),
            report.archives_evicted,
        );
    }
}

/// Compact byte formatter for log messages.
fn format_bytes_compact(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(test)]
#[path = "cache_maintenance_tests.rs"]
mod tests;
