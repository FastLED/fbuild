//! Host-neutral handle for a contained Tokio child (FastLED/fbuild#2209).
//!
//! A contained child is either a plain `tokio::process::Child` the daemon
//! spawned itself, or one a host spawn helper started on the daemon's behalf
//! (Linux: so the large daemon never forks). Both expose the same surface:
//! pipes, pid, async wait, and kill. Dropping the handle kills the child.

use std::process::{ExitStatus, Output};

use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

/// One standard stream of a child spawned by [`spawn_tokio_contained_planned`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChildStdio {
    Null,
    Inherit,
    Piped,
}

/// The stdio the caller configured on the command, stated explicitly so a
/// spawn helper can reproduce it (`std::process::Command` cannot be asked).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContainedStdioPlan {
    pub stdin: ChildStdio,
    pub stdout: ChildStdio,
    pub stderr: ChildStdio,
}

/// Result of asking a host spawn helper to start a child.
pub(crate) enum HelperOutcome<T> {
    /// Only a host with a spawn helper (Linux, #2209) can return these two, so
    /// the macOS and Windows builds see them as unconstructed and reject the
    /// crate under `-D warnings`. The allowance is scoped to the variant: the
    /// shared `spawn_tokio_contained_planned` still matches every arm.
    #[allow(dead_code)]
    Spawned(T),
    /// The program could not be started; the error is the exec's own.
    #[allow(dead_code)]
    Failed(std::io::Error),
    /// No helper on this host or right now; spawn in-process instead.
    Unavailable,
}

/// One handle per spawned child. Boxing the Tokio variant to shrink the enum
/// would add a heap allocation to every spawn; the Windows child is 272 bytes
/// while the helper variant is empty there (`clippy::large_enum_variant`).
#[allow(clippy::large_enum_variant)]
enum Inner {
    Tokio(tokio::process::Child),
    /// Unreachable without a host spawn helper (#2209), hence the allowance.
    #[allow(dead_code)]
    Helper(crate::platform::selected::process::HelperChild),
}

/// A contained child with its parent-side pipe ends.
pub struct ContainedTokioChild {
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    inner: Inner,
}

impl ContainedTokioChild {
    pub(crate) fn from_tokio(mut child: tokio::process::Child) -> Self {
        Self {
            stdin: child.stdin.take(),
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            inner: Inner::Tokio(child),
        }
    }

    /// Only a host spawn helper can hand a child over (#2209); callers on the
    /// other targets never reach this, so the allowance travels with it.
    #[allow(dead_code)]
    pub(crate) fn from_helper(
        child: crate::platform::selected::process::HelperChild,
        stdin: Option<ChildStdin>,
        stdout: Option<ChildStdout>,
        stderr: Option<ChildStderr>,
    ) -> Self {
        Self {
            stdin,
            stdout,
            stderr,
            inner: Inner::Helper(child),
        }
    }

    /// Whether a host spawn helper, not this process, forked the child.
    pub fn spawned_by_helper(&self) -> bool {
        matches!(self.inner, Inner::Helper(_))
    }

    /// The child's pid while it has not been reaped.
    pub fn id(&self) -> Option<u32> {
        match &self.inner {
            Inner::Tokio(child) => child.id(),
            Inner::Helper(child) => child.id(),
        }
    }

    pub async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        // Close our stdin end first, as tokio does, so a child reading it sees EOF.
        drop(self.stdin.take());
        match &mut self.inner {
            Inner::Tokio(child) => child.wait().await,
            Inner::Helper(child) => child.wait().await,
        }
    }

    /// Send SIGKILL (or the host equivalent) without waiting.
    pub fn start_kill(&mut self) -> std::io::Result<()> {
        match &mut self.inner {
            Inner::Tokio(child) => child.start_kill(),
            Inner::Helper(child) => child.start_kill(),
        }
    }

    pub async fn kill(&mut self) -> std::io::Result<()> {
        self.start_kill()?;
        self.wait().await.map(|_| ())
    }

    /// Wait for exit while draining both captured streams.
    pub async fn wait_with_output(mut self) -> std::io::Result<Output> {
        let stdout = self.stdout.take();
        let stderr = self.stderr.take();
        let (stdout, stderr, status) =
            tokio::try_join!(read_all(stdout), read_all(stderr), self.wait())?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }
}

async fn read_all<R>(reader: Option<R>) -> std::io::Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    if let Some(mut reader) = reader {
        tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut bytes).await?;
    }
    Ok(bytes)
}

/// [`crate::platform::process::spawn_tokio_contained`] for a command whose stdio the
/// caller states in `plan` (it must match what was set on `command`).
/// `env_cleared` says the command called `env_clear()`, so its environment is
/// exactly its explicit variables.
///
/// With containment on and a host spawn helper available, the helper starts
/// the child; otherwise this is `spawn_tokio_contained`.
pub fn spawn_tokio_contained_planned(
    command: &mut tokio::process::Command,
    plan: ContainedStdioPlan,
    env_cleared: bool,
) -> std::io::Result<ContainedTokioChild> {
    if crate::platform::process::containment_is_initialized()
        && tokio::runtime::Handle::try_current().is_ok()
    {
        crate::platform::process::apply_originator(command);
        match crate::platform::selected::process::spawn_via_helper(command, &plan, env_cleared) {
            HelperOutcome::Spawned(child) => return Ok(child),
            HelperOutcome::Failed(error) => return Err(error),
            HelperOutcome::Unavailable => {}
        }
    }
    crate::platform::process::spawn_tokio_contained(command).map(ContainedTokioChild::from_tokio)
}
