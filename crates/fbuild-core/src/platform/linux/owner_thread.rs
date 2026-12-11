//! One process-lifetime thread that forks every contained Tokio child on Linux
//! (FastLED/fbuild#1628).
//!
//! Linux owner-death is `PR_SET_PDEATHSIG`, and the kernel delivers it when the
//! *thread* that forked the child exits, not the process. Forking from whatever
//! Tokio thread the caller happens to run on tied a compiler's life to that
//! thread: a worker demoted by `block_in_place` retires from the blocking pool
//! after its idle keep-alive and SIGKILLs every child it forked, mid-compile.
//! Forking here instead makes the signal mean what containment intends -- the
//! daemon process died -- because this thread lives as long as the process.
//!
//! Since FastLED/fbuild#2209 the daemon's `run_command` family normally hands
//! contained spawns to the spawn helper (`spawn_helper.rs`), which forks from
//! its own small, single-threaded image. This thread remains the fallback for
//! images without the helper and for spawns the helper cannot take.

use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::channel::{UnboundedSender, unbounded};
use crate::wait_watchdog::WaitTicket;

/// Maximum time a caller waits for `fbuild-child-owner` to fork one child
/// (FastLED/fbuild#2422). A fork takes microseconds; 30 s prevents a wedged
/// owner thread from stalling every Tokio runtime worker indefinitely.
const SPAWN_REPLY_TIMEOUT: Duration = Duration::from_secs(30);

type SpawnFn = fn(&mut tokio::process::Command) -> std::io::Result<tokio::process::Child>;
type Reply = (
    tokio::process::Command,
    std::io::Result<tokio::process::Child>,
);

/// Where the owner thread leaves one spawn's result. The caller waits on it
/// synchronously -- `spawn_tokio_contained` is a sync fn that already forks
/// inline, and a fork is microseconds -- so this is a condvar rendezvous
/// rather than an async channel, whose blocking receive panics on a runtime
/// thread.
#[derive(Default)]
struct ReplySlot {
    value: Mutex<Option<Reply>>,
    ready: Condvar,
}

impl ReplySlot {
    fn fill(&self, reply: Reply) {
        *self.value.lock().unwrap_or_else(PoisonError::into_inner) = Some(reply);
        self.ready.notify_one();
    }

    fn take_timeout(&self, timeout: Duration) -> Option<Reply> {
        let _ticket = WaitTicket::enter("owner_thread::ReplySlot", timeout);
        let deadline = Instant::now() + timeout;
        let mut value = self.value.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(reply) = value.take() {
                return Some(reply);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (guard, wait_res) = self
                .ready
                .wait_timeout(value, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            value = guard;
            if wait_res.timed_out() {
                return value.take();
            }
        }
    }
}

struct Job {
    command: tokio::process::Command,
    runtime: tokio::runtime::Handle,
    spawn: SpawnFn,
    reply: Arc<ReplySlot>,
}

static JOBS: OnceLock<UnboundedSender<Job>> = OnceLock::new();

fn jobs() -> std::io::Result<&'static UnboundedSender<Job>> {
    if let Some(jobs) = JOBS.get() {
        return Ok(jobs);
    }
    let (sender, mut receiver) = unbounded::<Job>();
    std::thread::Builder::new()
        .name("fbuild-child-owner".to_string())
        .spawn(move || {
            // Never returns while the process lives: `JOBS` holds a sender.
            // The receive happens outside any runtime context; each spawn
            // enters the caller's runtime only for its own duration.
            while let Some(mut job) = receiver.blocking_recv() {
                let result = {
                    let _entered = job.runtime.enter();
                    // A panicking spawn fails its own caller, not every later one.
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        (job.spawn)(&mut job.command)
                    }))
                    .unwrap_or_else(|_| Err(std::io::Error::other("child spawn panicked")))
                };
                job.reply.fill((job.command, result));
            }
        })?;
    // A racing initializer may win; its thread serves every later spawn and
    // this one's thread exits once its receiver sees the sender dropped.
    Ok(JOBS.get_or_init(|| sender))
}

/// Run `spawn` for `command` on the owner thread, under the caller's Tokio
/// runtime so the child is reaped by that runtime as before.
pub(crate) fn spawn_tokio_on_owner_thread(
    command: &mut tokio::process::Command,
    spawn: SpawnFn,
) -> std::io::Result<tokio::process::Child> {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        // Tokio's own spawn panics here: there is no runtime to reap the child.
        return Err(std::io::Error::other(
            "spawn_tokio_contained requires a Tokio runtime to reap the child",
        ));
    };
    let reply = Arc::new(ReplySlot::default());
    let job = Job {
        // allow-direct-spawn: inert placeholder held while the real command is on the owner thread; never spawned
        command: std::mem::replace(command, tokio::process::Command::new("")),
        runtime,
        spawn,
        reply: Arc::clone(&reply),
    };
    if let Err(unsent) = jobs()?.send(job) {
        // The owner thread is gone; hand the command back untouched.
        *command = unsent.0.command;
        return Err(std::io::Error::other("child owner thread is gone"));
    }
    let Some((returned, result)) = reply.take_timeout(SPAWN_REPLY_TIMEOUT) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "child owner thread did not reply within {}s (FastLED/fbuild#2422)",
                SPAWN_REPLY_TIMEOUT.as_secs()
            ),
        ));
    };
    *command = returned;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_slot_times_out_when_unfilled() {
        let slot = ReplySlot::default();
        let started = Instant::now();
        let res = slot.take_timeout(Duration::from_millis(40));
        assert!(res.is_none(), "unfilled ReplySlot must time out");
        assert!(started.elapsed() >= Duration::from_millis(35));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn reply_slot_returns_value_when_filled() {
        let slot = Arc::new(ReplySlot::default());
        let producer = Arc::clone(&slot);
        let handle = std::thread::spawn(move || {
            // allow-direct-spawn: inert Command placeholder used only to verify ReplySlot handoff.
            producer.fill((
                tokio::process::Command::new("echo"),
                Err(std::io::Error::other("synthetic")),
            ));
        });
        let (_cmd, res) = slot
            .take_timeout(Duration::from_secs(2))
            .expect("filled ReplySlot must return value");
        assert!(res.is_err());
        handle.join().unwrap();
    }
}
