//! Report-only watchdog for bounded synchronous waits in `fbuild-daemon`
//! (FastLED/fbuild#2422, forge-ci/soldr#4766).
//!
//! Tracks active blocking waits (Linux owner-thread/spawn-helper condvars,
//! `subprocess::block_on`, build-engine runtime bridges) and emits a single
//! `tracing::warn!` diagnostic if a wait outlives its budget.
//!
//! Deliberately **report-only**: never calls `std::process::abort()`, matching
//! `zccache`'s watchdog policy (`forge-ci/zccache#2230`) so a host I/O stall
//! never destroys unrelated in-flight builds. Disable via
//! `FBUILD_WAIT_WATCHDOG=off`.

use std::panic::Location;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
struct Entry {
    id: u64,
    kind: &'static str,
    site: &'static Location<'static>,
    thread: String,
    since: Instant,
    budget: Duration,
    reported: bool,
}

fn registry() -> &'static Mutex<Vec<Entry>> {
    static REGISTRY: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
    &REGISTRY
}

fn with_entries<R>(f: impl FnOnce(&mut Vec<Entry>) -> R) -> R {
    f(&mut registry().lock().unwrap_or_else(PoisonError::into_inner))
}

fn thread_name() -> String {
    let thread = std::thread::current();
    thread
        .name()
        .map_or_else(|| format!("{:?}", thread.id()), str::to_owned)
}

fn disabled_by(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("off" | "0" | "false" | "no")
    )
}

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| !disabled_by(std::env::var("FBUILD_WAIT_WATCHDOG").ok().as_deref()))
}

fn collect_overdue(entries: &mut [Entry], now: Instant) -> Vec<Entry> {
    let mut overdue = Vec::new();
    for entry in entries.iter_mut() {
        if entry.reported || now.saturating_duration_since(entry.since) < entry.budget {
            continue;
        }
        entry.reported = true;
        overdue.push(entry.clone());
    }
    overdue
}

fn start_monitor() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("fbuild-wait-watchdog".to_string())
            .spawn(|| {
                loop {
                    std::thread::park_timeout(Duration::from_millis(250));
                    let now = Instant::now();
                    let overdue = with_entries(|entries| collect_overdue(entries, now));
                    for entry in overdue {
                        let age = now.saturating_duration_since(entry.since);
                        tracing::warn!(
                            kind = entry.kind,
                            site = %entry.site,
                            thread = %entry.thread,
                            age_ms = age.as_millis() as u64,
                            budget_ms = entry.budget.as_millis() as u64,
                            "fbuild wait exceeded its budget (report-only; FastLED/fbuild#2422)"
                        );
                    }
                }
            });
    });
}

/// RAII ticket keeping one synchronous wait registered until completion or drop.
#[derive(Debug)]
pub struct WaitTicket(u64);

impl WaitTicket {
    /// Register an active synchronous wait with a report-only warning budget.
    #[track_caller]
    pub fn enter(kind: &'static str, budget: Duration) -> Self {
        if !enabled() {
            return Self(0);
        }
        start_monitor();
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let entry = Entry {
            id,
            kind,
            site: Location::caller(),
            thread: thread_name(),
            since: Instant::now(),
            budget,
            reported: false,
        };
        with_entries(|entries| entries.push(entry));
        Self(id)
    }
}

impl Drop for WaitTicket {
    fn drop(&mut self) {
        if self.0 == 0 {
            return;
        }
        with_entries(|entries| {
            if let Some(index) = entries.iter().position(|e| e.id == self.0) {
                entries.swap_remove(index);
            }
        });
    }
}

/// Run an async I/O future from a synchronous bridge with a hard timeout and watchdog registration.
#[track_caller]
pub fn block_on_bounded_io<F, T>(
    handle: &tokio::runtime::Handle,
    kind: &'static str,
    timeout: Duration,
    fut: F,
) -> std::io::Result<T>
where
    F: std::future::Future<Output = std::io::Result<T>>,
{
    let _ticket = WaitTicket::enter(kind, timeout);
    handle.block_on(async {
        match tokio::time::timeout(timeout, fut).await {
            Ok(res) => res,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "{kind} exceeded {}s (FastLED/fbuild#2422)",
                    timeout.as_secs()
                ),
            )),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_registers_and_unregisters_on_drop() {
        let ticket = WaitTicket::enter("test::wait", Duration::from_secs(30));
        let id = ticket.0;
        assert_ne!(id, 0);
        assert!(with_entries(|entries| entries.iter().any(|e| e.id == id)));
        drop(ticket);
        assert!(with_entries(|entries| !entries.iter().any(|e| e.id == id)));
    }

    #[test]
    fn overdue_wait_reports_once_without_aborting() {
        let now = Instant::now();
        let mut entries = vec![Entry {
            id: 42,
            kind: "owner_thread::ReplySlot",
            site: Location::caller(),
            thread: "test-worker".to_string(),
            since: now - Duration::from_secs(45),
            budget: Duration::from_secs(30),
            reported: false,
        }];
        let first = collect_overdue(&mut entries, now);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].kind, "owner_thread::ReplySlot");
        let second = collect_overdue(&mut entries, now + Duration::from_secs(60));
        assert!(second.is_empty(), "overdue wait must only be reported once");
    }

    #[test]
    fn kill_switch_parses_off_values() {
        for off in ["off", "OFF", "0", "false", "no", " off "] {
            assert!(disabled_by(Some(off)), "{off}");
        }
        for on in [None, Some("on"), Some("1"), Some("")] {
            assert!(!disabled_by(on), "{on:?}");
        }
    }
}
