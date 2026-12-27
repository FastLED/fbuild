//! Watch the daemon this CLI just spawned, not only its endpoint.
//!
//! FastLED/fbuild#2640: a replacement daemon could exit within milliseconds
//! ("cache root already has a live writer") while the endpoint stayed silent.
//! The spawn loop only knew about the endpoint, so the whole readiness budget
//! of that attempt was spent waiting for a process that was already gone, and
//! the next spawn happened ~10 s later. The client reported a failure after
//! ~35 s even though a later spawn worked at once.
//!
//! Liveness is sampled next to the health poll: once the spawned child is gone
//! and nothing answers this endpoint, waiting longer cannot help, so the
//! attempt ends and the caller's normal retry (0.5 s, then 2 s) starts the
//! next daemon. A daemon that is still alive keeps the full budget, including
//! the `starting` stretch `wait_until_healthy` gives a slow start.

use std::time::Duration;

use crate::daemon_client::DaemonClient;

/// How often the spawned child's liveness is sampled while waiting.
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// What became of the daemon this CLI spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpawnWait {
    /// The endpoint answered `/health`.
    Healthy,
    /// The spawned process is gone and nothing answers this endpoint.
    Exited,
    /// The budget expired with the process still alive.
    TimedOut,
}

/// Wait for the endpoint of a daemon this CLI has just spawned, and end the
/// wait as soon as that process is gone.
///
/// A daemon another invocation spawned may own the endpoint by now (a spawn
/// race, FastLED/fbuild#1010), so a vanished child is only reported as
/// [`SpawnWait::Exited`] when the endpoint does not answer either.
pub(crate) async fn wait_for_spawned_daemon(
    client: &DaemonClient,
    spawned_pid: u32,
    budget: Duration,
) -> fbuild_core::Result<SpawnWait> {
    tokio::select! {
        outcome = client.wait_until_healthy(budget) => match outcome {
            Ok(true) => Ok(SpawnWait::Healthy),
            Ok(false) => Ok(SpawnWait::TimedOut),
            Err(error) => Err(error),
        },
        () = watch_child_exit(spawned_pid) => {
            if client.health().await {
                Ok(SpawnWait::Healthy)
            } else {
                Ok(SpawnWait::Exited)
            }
        },
    }
}

/// Resolve once `pid` is gone.
async fn watch_child_exit(pid: u32) {
    while fbuild_core::platform::process::pid_is_alive(pid) {
        tokio::time::sleep(CHILD_POLL_INTERVAL).await;
    }
}

#[cfg(test)]
#[path = "spawn_watch_tests.rs"]
mod tests;
