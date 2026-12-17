//! Daemon side of the Linux spawn helper (FastLED/fbuild#2209).
//!
//! Owner-death on Linux needs code in the child before `exec`
//! (`setpgid` + `PR_SET_PDEATHSIG`), and any `pre_exec` hook makes std fork the
//! whole daemon instead of using `posix_spawn`. Forking a large multi-threaded
//! process serializes on glibc's fork lock and stalls every faulting thread on
//! `mmap_lock` while the page tables are copied.
//!
//! The helper moves that fork into a tiny process. On the first contained
//! spawn a dedicated thread `posix_spawn`s this same image with
//! [`HELPER_ARG`](super::spawn_helper_server::HELPER_ARG); the thread then
//! stays alive for the process (the helper's own parent-death signal is tied
//! to it, the #1628 rule) reading helper replies. Spawn requests carry argv,
//! the complete environment, cwd and the three stdio descriptors. The daemon
//! keeps its usual handle shape: the pid, a group it leads, pipes, an async
//! wait, and kill. When the helper cannot be used the caller spawns in-process
//! exactly as before.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use super::spawn_helper_server::HELPER_ARG;
use super::spawn_helper_wire::{self as wire, Reply, Request, SpawnRequest};
use crate::platform::process::{ChildStdio, ContainedStdioPlan, HelperOutcome};
use crate::wait_watchdog::WaitTicket;

/// Maximum time `start()` waits for the spawn-helper process to report Ready.
const HELPER_START_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum time `try_spawn()` waits for the spawn-helper to fork one child
/// before falling back to in-process spawn (FastLED/fbuild#2422).
const HELPER_SPAWN_TIMEOUT: Duration = Duration::from_secs(30);

/// Set once the running image is known to serve [`HELPER_ARG`].
static ENABLED: AtomicBool = AtomicBool::new(false);
/// `None` once startup failed; contained spawns then stay in-process.
static HELPER: OnceLock<Option<Arc<Helper>>> = OnceLock::new();

pub(crate) fn enable() {
    ENABLED.store(true, Ordering::Release);
}

pub(crate) fn run_if_requested() -> Option<i32> {
    super::spawn_helper_server::run_if_requested()
}

/// Pid of the running helper, if one was started and is still serving.
pub(crate) fn helper_pid() -> Option<u32> {
    HELPER
        .get()?
        .as_ref()
        .filter(|helper| helper.alive.load(Ordering::Acquire))
        .map(|helper| helper.pid)
}

/// A one-shot value handed from the reader thread to a blocked caller.
struct Slot<T> {
    value: Mutex<Option<T>>,
    ready: Condvar,
}

impl<T> Slot<T> {
    fn new() -> Self {
        Self {
            value: Mutex::new(None),
            ready: Condvar::new(),
        }
    }
    fn fill(&self, value: T) {
        *self.value.lock().unwrap_or_else(PoisonError::into_inner) = Some(value);
        self.ready.notify_all();
    }
    fn take_timeout(&self, timeout: Duration) -> Option<T> {
        let _ticket = WaitTicket::enter("spawn_helper::Slot", timeout);
        let deadline = Instant::now() + timeout;
        let mut value = self.value.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(value) = value.take() {
                return Some(value);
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

/// What the reader thread reports for a spawn request.
enum Started {
    Pid(u32),
    Errno(i32),
    HelperGone,
}

struct Pending {
    started: Option<Arc<Slot<Started>>>,
    exited: Option<tokio::sync::oneshot::Sender<i32>>,
}

struct Helper {
    socket: OwnedFd,
    pid: u32,
    null: OwnedFd,
    next_id: AtomicU64,
    alive: AtomicBool,
    pending: Mutex<HashMap<u64, Pending>>,
}

impl Helper {
    fn pending(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Pending>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn dispatch(&self, reply: Reply) {
        let mut pending = self.pending();
        match reply {
            Reply::Ready => {}
            Reply::Spawned { id, pid } => {
                if let Some(slot) = pending.get_mut(&id).and_then(|p| p.started.take()) {
                    slot.fill(Started::Pid(pid));
                }
            }
            Reply::Failed { id, errno } => {
                if let Some(slot) = pending.remove(&id).and_then(|p| p.started) {
                    slot.fill(Started::Errno(errno));
                }
            }
            Reply::Exited { id, status } => {
                if let Some(sender) = pending.remove(&id).and_then(|p| p.exited) {
                    let _ = sender.send(status);
                }
            }
        }
    }

    /// The helper is gone: fail every caller still waiting on it.
    fn shut_down(&self) {
        self.alive.store(false, Ordering::Release);
        for (_, entry) in self.pending().drain() {
            if let Some(slot) = entry.started {
                slot.fill(Started::HelperGone);
            }
        }
    }

    fn kill(&self, id: u64) {
        let _ = wire::send(self.socket.as_fd(), &Request::Kill { id }.encode(), &[]);
    }
}

fn helper() -> Option<Arc<Helper>> {
    if !ENABLED.load(Ordering::Acquire) {
        return None;
    }
    let helper = HELPER.get_or_init(|| match start() {
        Ok(helper) => Some(helper),
        Err(error) => {
            tracing::warn!(
                "spawn helper unavailable ({error}); contained children fork in-process"
            );
            None
        }
    });
    helper
        .as_ref()
        .filter(|helper| helper.alive.load(Ordering::Acquire))
        .cloned()
}

/// Start the helper from a thread that lives as long as the daemon: the
/// helper's parent-death signal fires when the thread that spawned it exits.
fn start() -> std::io::Result<Arc<Helper>> {
    let started = Arc::new(Slot::<std::io::Result<Arc<Helper>>>::new());
    let reply = Arc::clone(&started);
    std::thread::Builder::new()
        .name("fbuild-spawn-helper".to_string())
        .spawn(move || match launch() {
            Ok((helper, child)) => {
                reply.fill(Ok(Arc::clone(&helper)));
                read_replies(&helper);
                helper.shut_down();
                reap_helper(child);
            }
            Err(error) => reply.fill(Err(error)),
        })?;
    started
        .take_timeout(HELPER_START_TIMEOUT)
        .unwrap_or_else(|| {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "spawn helper did not become ready within {}s (FastLED/fbuild#2422)",
                    HELPER_START_TIMEOUT.as_secs()
                ),
            ))
        })
}

fn launch() -> std::io::Result<(Arc<Helper>, std::process::Child)> {
    let (daemon_end, helper_end) = wire::socketpair()?;
    wire::grow_send_buffer(daemon_end.as_fd());
    let null = OwnedFd::from(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")?,
    );
    // No `pre_exec` here, so std uses `posix_spawn`: the daemon is not forked.
    // allow-direct-spawn: starting the spawn helper; containment is armed by the helper itself.
    let mut command = std::process::Command::new("/proc/self/exe");
    command
        .arg0("fbuild-daemon")
        .arg(HELPER_ARG)
        .arg(std::process::id().to_string())
        .stdin(std::process::Stdio::from(helper_end))
        .stdout(std::process::Stdio::null());
    let mut child = command.spawn()?;
    let mut buffer = Vec::new();
    match wire::recv(daemon_end.as_fd(), &mut buffer) {
        Ok(Some(_)) if Reply::decode(&buffer) == Some(Reply::Ready) => {}
        other => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(match other {
                Err(error) => error,
                _ => std::io::Error::other("spawn helper exited before it was ready"),
            });
        }
    }
    let helper = Arc::new(Helper {
        socket: daemon_end,
        pid: child.id(),
        null,
        next_id: AtomicU64::new(1),
        alive: AtomicBool::new(true),
        pending: Mutex::new(HashMap::new()),
    });
    Ok((helper, child))
}

fn read_replies(helper: &Helper) {
    let mut buffer = Vec::new();
    while let Ok(Some(_)) = wire::recv(helper.socket.as_fd(), &mut buffer) {
        match Reply::decode(&buffer) {
            Some(reply) => helper.dispatch(reply),
            None => break,
        }
    }
}

fn reap_helper(mut child: std::process::Child) {
    let _ = child.kill();
    let status = child.wait();
    tracing::warn!(
        ?status,
        "spawn helper exited; contained children fork in-process from now on"
    );
}

/// A child the helper started and still owns.
pub(crate) struct HelperChild {
    helper: Arc<Helper>,
    id: u64,
    pid: u32,
    exited: Option<tokio::sync::oneshot::Receiver<i32>>,
    status: Option<ExitStatus>,
}

impl HelperChild {
    pub(crate) fn id(&self) -> Option<u32> {
        self.status.is_none().then_some(self.pid)
    }

    pub(crate) async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        let Some(receiver) = self.exited.as_mut() else {
            return Err(std::io::Error::other("spawn helper lost the child"));
        };
        match receiver.await {
            Ok(raw) => {
                let status = ExitStatus::from_raw(raw);
                self.status = Some(status);
                self.exited = None;
                Ok(status)
            }
            Err(_) => {
                self.exited = None;
                Err(std::io::Error::other(
                    "spawn helper exited before reporting the child's status",
                ))
            }
        }
    }

    pub(crate) fn start_kill(&mut self) -> std::io::Result<()> {
        if self.status.is_none() {
            self.helper.kill(self.id);
        }
        Ok(())
    }
}

impl Drop for HelperChild {
    // kill-on-drop, the same contract `spawn_tokio_contained` children have.
    fn drop(&mut self) {
        let _ = self.start_kill();
    }
}

/// The parent ends of the pipes created for one spawn.
#[derive(Default)]
pub(crate) struct ParentPipes {
    pub(crate) stdin: Option<OwnedFd>,
    pub(crate) stdout: Option<OwnedFd>,
    pub(crate) stderr: Option<OwnedFd>,
}

/// Spawn `command` through the helper, or report it unavailable.
pub(crate) fn try_spawn(
    command: &tokio::process::Command,
    plan: &ContainedStdioPlan,
    env_cleared: bool,
) -> HelperOutcome<(HelperChild, ParentPipes)> {
    let Some(helper) = helper() else {
        return HelperOutcome::Unavailable;
    };
    let id = helper.next_id.fetch_add(1, Ordering::Relaxed);
    let request = Request::Spawn(build_request(id, command.as_std(), env_cleared));
    let mut pipes = ParentPipes::default();
    let child_ends = match stdio_fds(&helper, plan, &mut pipes) {
        Ok(ends) => ends,
        Err(_) => return HelperOutcome::Unavailable,
    };
    let started = Arc::new(Slot::new());
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    helper.pending().insert(
        id,
        Pending {
            started: Some(Arc::clone(&started)),
            exited: Some(exit_tx),
        },
    );
    let raw: Vec<RawFd> = child_ends.iter().map(|fd| fd.as_raw_fd()).collect();
    if wire::send(helper.socket.as_fd(), &request.encode(), &raw).is_err() {
        // EMSGSIZE (an environment too large for one message) or a dead helper.
        helper.pending().remove(&id);
        return HelperOutcome::Unavailable;
    }
    drop(child_ends);
    match started.take_timeout(HELPER_SPAWN_TIMEOUT) {
        Some(Started::Pid(pid)) => HelperOutcome::Spawned((
            HelperChild {
                helper,
                id,
                pid,
                exited: Some(exit_rx),
                status: None,
            },
            pipes,
        )),
        Some(Started::Errno(errno)) => {
            HelperOutcome::Failed(std::io::Error::from_raw_os_error(errno))
        }
        Some(Started::HelperGone) => HelperOutcome::Unavailable,
        None => {
            helper.pending().remove(&id);
            tracing::warn!(
                request_id = id,
                timeout_secs = HELPER_SPAWN_TIMEOUT.as_secs(),
                "spawn helper timed out waiting for fork reply; falling back to in-process spawn"
            );
            HelperOutcome::Unavailable
        }
    }
}

/// Child-side descriptors for stdin, stdout, stderr; parent pipe ends go to `pipes`.
fn stdio_fds(
    helper: &Helper,
    plan: &ContainedStdioPlan,
    pipes: &mut ParentPipes,
) -> std::io::Result<Vec<OwnedFd>> {
    let mut ends = Vec::with_capacity(wire::STDIO_FDS);
    for (index, kind) in [plan.stdin, plan.stdout, plan.stderr]
        .into_iter()
        .enumerate()
    {
        let end = match kind {
            ChildStdio::Null => helper.null.try_clone()?,
            ChildStdio::Inherit => {
                // SAFETY: 0/1/2 are this process's standard streams; borrowing
                // them only for the duration of the clone.
                unsafe { std::os::fd::BorrowedFd::borrow_raw(index as RawFd) }
                    .try_clone_to_owned()?
            }
            ChildStdio::Piped => {
                let (read, write) = pipe()?;
                let (parent, child) = if index == 0 {
                    (write, read)
                } else {
                    (read, write)
                };
                match index {
                    0 => pipes.stdin = Some(parent),
                    1 => pipes.stdout = Some(parent),
                    _ => pipes.stderr = Some(parent),
                }
                child
            }
        };
        ends.push(end);
    }
    Ok(ends)
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` is a valid two-element out-array.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fresh descriptors returned by the kernel.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Everything the helper needs to reproduce `command`'s exec: the helper
/// never inherits its own environment, so the full child environment is sent.
fn build_request(id: u64, command: &std::process::Command, env_cleared: bool) -> SpawnRequest {
    let mut env: std::collections::BTreeMap<OsString, OsString> = if env_cleared {
        std::collections::BTreeMap::new()
    } else {
        std::env::vars_os().collect()
    };
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => env.insert(key.to_owned(), value.to_owned()),
            None => env.remove(key),
        };
    }
    SpawnRequest {
        id,
        program: command.get_program().to_owned(),
        args: command.get_args().map(ToOwned::to_owned).collect(),
        cwd: command
            .get_current_dir()
            .map(|dir| dir.as_os_str().to_owned()),
        env: env.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_carries_the_full_environment_with_overrides() {
        // allow-direct-spawn: builds a request only; nothing is spawned.
        let mut command = std::process::Command::new("cc");
        command
            .arg("-c")
            .current_dir("/tmp")
            .env("FBUILD_2209_PROBE", "1");
        let request = build_request(9, &command, false);
        assert_eq!(request.program, "cc");
        assert_eq!(request.args, vec![OsString::from("-c")]);
        assert_eq!(request.cwd, Some(OsString::from("/tmp")));
        assert!(
            request
                .env
                .contains(&("FBUILD_2209_PROBE".into(), "1".into()))
        );
        assert!(request.env.len() > 1, "inherited environment must be sent");

        let cleared = build_request(10, &command, true);
        assert_eq!(cleared.env, vec![("FBUILD_2209_PROBE".into(), "1".into())]);
    }

    #[test]
    fn slot_times_out_when_unfilled() {
        let slot: Slot<u32> = Slot::new();
        let started = Instant::now();
        assert!(slot.take_timeout(Duration::from_millis(40)).is_none());
        assert!(started.elapsed() >= Duration::from_millis(35));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn slot_returns_value_when_filled() {
        let slot = Arc::new(Slot::<u32>::new());
        let producer = Arc::clone(&slot);
        let handle = std::thread::spawn(move || {
            producer.fill(77);
        });
        assert_eq!(slot.take_timeout(Duration::from_secs(2)), Some(77));
        handle.join().unwrap();
    }
}
