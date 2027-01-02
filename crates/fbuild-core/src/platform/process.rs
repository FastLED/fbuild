//! Neutral process, containment, and exit-interpretation APIs.

use std::ffi::OsStr;
use std::fs::File;
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
use std::sync::{OnceLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use crate::path::NormalizedPath;

static CONTAINMENT: OnceLock<running_process::ContainedProcessGroup> = OnceLock::new();

#[path = "contained_child.rs"]
mod contained_child;
pub(crate) use contained_child::HelperOutcome;
pub use contained_child::{
    ChildStdio, ContainedStdioPlan, ContainedTokioChild, spawn_tokio_contained_planned,
};

/// Native termination strength requested by caller-owned lifecycle policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Termination {
    /// Ask the process to exit cleanly where the host supports that operation.
    Graceful,
    /// Terminate the process immediately.
    Force,
}

/// Environment inheritance policy for a detached child.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DetachedEnvironment {
    /// Preserve the caller's environment, including command-specific overrides.
    Inherit,
    /// Start from an empty environment and retain only command-specific overrides.
    Clear,
}

/// Host-neutral standard-stream configuration for a contained child.
pub struct ContainedStdio<'a> {
    pub stdin: StdioSource<'a>,
    pub stdout: StdioSource<'a>,
    pub stderr: StdioSource<'a>,
}

impl Default for ContainedStdio<'_> {
    fn default() -> Self {
        Self {
            stdin: StdioSource::Null,
            stdout: StdioSource::Parent,
            stderr: StdioSource::Parent,
        }
    }
}

/// One standard stream supplied to a contained child.
pub enum StdioSource<'a> {
    Null,
    Parent,
    Pipe,
    #[doc(hidden)]
    _Lifetime(std::marker::PhantomData<&'a ()>),
}

/// Opaque handle for a contained child. Dropping it terminates the child tree.
pub struct ContainedChild {
    inner: running_process::SpawnedChild,
}

impl ContainedChild {
    pub fn id(&self) -> u32 {
        self.inner.id()
    }

    pub fn kill(&mut self) -> std::io::Result<()> {
        self.inner.kill()
    }

    pub fn wait(&mut self) -> std::io::Result<i32> {
        self.inner.wait()
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<i32>> {
        self.inner.try_wait()
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.inner.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.inner.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.inner.stderr.take()
    }
}

/// Configure the process-wide originator applied to contained children.
///
/// Lazy `get_or_init` rather than `OnceLock::set`: the first originator wins
/// and a later call is a no-op by construction instead of a silently ignored
/// `set` result (FastLED/fbuild#840, lint `require_oncelock_install_before_use`).
pub fn init_containment(originator: &str) -> std::io::Result<()> {
    if CONTAINMENT.get().is_none() {
        let group = running_process::ContainedProcessGroup::with_originator(originator)?;
        CONTAINMENT.get_or_init(|| group);
    }
    Ok(())
}

pub fn containment_is_initialized() -> bool {
    CONTAINMENT.get().is_some()
}

/// Hold the shared APE fork lock across a raw fork/exec that bypasses
/// running-process. Build the command before taking this guard, and release
/// it before waiting. The running-process spawn helpers acquire it themselves.
pub fn shared_fork_guard() -> RwLockReadGuard<'static, ()> {
    running_process::ape::fork_guard()
}

/// Construct a [`Command`] for `program`, routing an APE (cosmocc) image
/// through a loader on hosts that cannot exec APE natively (see
/// [`super::ape`]). Use in place of `Command::new` for any external tool.
///
/// A relative `program` path is resolved against the parent's working
/// directory; pass an absolute path when the child's `current_dir` differs.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    match super::ape::plan_launch(program.as_ref(), None, None) {
        Some(launch) => {
            // allow-direct-spawn: construction only; callers execute via spawn_contained/spawn_tokio_contained/spawn_detached.
            let mut command = Command::new(&launch.loader);
            command.arg(&launch.image);
            if let Some(path) = launch.child_path(std::env::var_os("PATH").as_deref()) {
                command.env("PATH", path);
            }
            command
        }
        // allow-direct-spawn: construction only; callers execute via spawn_contained/spawn_tokio_contained/spawn_detached.
        None => Command::new(program),
    }
}

/// Tokio counterpart of [`command`].
pub fn tokio_command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    match super::ape::plan_launch(program.as_ref(), None, None) {
        Some(launch) => {
            // allow-direct-spawn: construction only; callers execute via spawn_contained/spawn_tokio_contained/spawn_detached.
            let mut command = tokio::process::Command::new(&launch.loader);
            command.arg(&launch.image);
            if let Some(path) = launch.child_path(std::env::var_os("PATH").as_deref()) {
                command.env("PATH", path);
            }
            command
        }
        // allow-direct-spawn: construction only; callers execute via spawn_contained/spawn_tokio_contained/spawn_detached.
        None => tokio::process::Command::new(program),
    }
}

/// APE launch plan for a `run_command`-style spawn with its child cwd and env overlay.
pub(crate) fn ape_launch(
    program: &str,
    cwd: Option<&std::path::Path>,
    overlay: Option<&[(&str, &str)]>,
) -> Option<super::ape::ApeLaunch> {
    super::ape::plan_launch(OsStr::new(program), cwd, overlay)
}

/// Spawn a synchronous child using running-process's contained process tree.
pub fn spawn_contained(
    command: &mut Command,
    stdio: ContainedStdio<'_>,
) -> std::io::Result<ContainedChild> {
    spawn_contained_with_console(command, stdio, false)
}

/// Relaunch an interactive command in the caller's terminal.
pub fn spawn_contained_in_terminal(command: &mut Command) -> std::io::Result<ContainedChild> {
    spawn_contained_with_console(
        command,
        ContainedStdio {
            stdin: StdioSource::Parent,
            stdout: StdioSource::Parent,
            stderr: StdioSource::Parent,
        },
        true,
    )
}

fn spawn_contained_with_console(
    command: &mut Command,
    stdio: ContainedStdio<'_>,
    show_console: bool,
) -> std::io::Result<ContainedChild> {
    let stdio = running_process::SpawnStdio {
        stdin: into_running_stdio(stdio.stdin),
        stdout: into_running_stdio(stdio.stdout),
        stderr: into_running_stdio(stdio.stderr),
        show_console,
        ..running_process::SpawnStdio::default()
    };
    let inner = match CONTAINMENT.get() {
        Some(group) => group.spawn(command, stdio)?,
        None => running_process::spawn(command, stdio)?,
    };
    Ok(ContainedChild { inner })
}

fn into_running_stdio(source: StdioSource<'_>) -> running_process::StdioSource<'_> {
    match source {
        StdioSource::Null => running_process::StdioSource::Null,
        StdioSource::Parent => running_process::StdioSource::Parent,
        StdioSource::Pipe => running_process::StdioSource::Pipe,
        StdioSource::_Lifetime(_) => unreachable!("private lifetime marker"),
    }
}

/// Spawn a daemon that is detached from the caller and has sanitized handles.
///
/// The returned PID remains valid after the internal handle is dropped; callers
/// use the inspection and termination functions below for later lifecycle work.
pub fn spawn_detached(
    command: &mut Command,
    stderr: Option<&File>,
    environment: DetachedEnvironment,
) -> std::io::Result<u32> {
    super::selected::process::spawn_detached(command, stderr, environment)
}

/// Spawn a Tokio child with console suppression, kill-on-drop, and (after
/// [`init_containment`]) owner-death containment.
pub fn spawn_tokio_contained(
    command: &mut tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    if CONTAINMENT.get().is_some() {
        // Where owner-death is tied to the forking thread, the host forks
        // contained children on a thread that lives for the process (#1628).
        return super::selected::process::spawn_tokio_on_owner_thread(
            command,
            spawn_tokio_contained_here,
        );
    }
    spawn_tokio_contained_here(command)
}

/// Have the host kill the child `command` starts if this process dies first.
/// For one spawn in a process without containment; a contained process
/// already does this for every child.
pub(crate) fn tie_to_owner(command: &mut tokio::process::Command) -> std::io::Result<()> {
    if CONTAINMENT.get().is_some() {
        return Ok(());
    }
    super::selected::process::configure_tokio_owner_death(command)
}

/// Tag `command` with the containment originator, as every contained child is.
pub(crate) fn apply_originator(command: &mut tokio::process::Command) {
    if let Some(value) = CONTAINMENT.get().and_then(|group| group.originator_value()) {
        command.env(running_process::ORIGINATOR_ENV_VAR, value);
    }
}

/// Declare that this executable serves the hidden spawn-helper entry point
/// ([`run_spawn_helper_if_requested`] runs first in its `main`), so contained
/// spawns may route through a host spawn helper (FastLED/fbuild#2209).
/// Hosts without a helper ignore this.
pub fn enable_spawn_helper() {
    super::selected::process::enable_spawn_helper();
}

/// If this process was started as the host spawn helper, run it and return
/// its exit code. Call first thing in `main` of an image that calls
/// [`enable_spawn_helper`].
pub fn run_spawn_helper_if_requested() -> Option<i32> {
    super::selected::process::run_spawn_helper_if_requested()
}

/// Pid of the running host spawn helper, when one is serving this process.
pub fn spawn_helper_pid() -> Option<u32> {
    super::selected::process::spawn_helper_pid()
}

/// If this process was started as kernal-api's `posix_spawn` helper, run the
/// helper loop and exit. Call first thing in `main`, before any thread exists
/// (FastLED/fbuild#2392, upstream forge-ci/zccache#2374).
///
/// This is a *second*, independent helper: [`enable_spawn_helper`] covers the
/// `running-process` spawns fbuild makes itself, while this one covers the
/// compiler launches embedded zccache makes through `kernal_api`. Each is
/// selected by its own environment marker, so both checks coexist.
/// Whether this host OS runs kernal-api's `posix_spawn` helper for embedded
/// zccache compiler launches (`run_embedded_compiler_spawn_helper_if_requested`
/// is a no-op off Linux).
pub const fn embedded_compiler_spawn_helper_supported() -> bool {
    super::host::is_linux()
}

pub fn run_embedded_compiler_spawn_helper_if_requested() {
    kernal_api::spawn_helper::run_if_requested();
}

/// Start kernal-api's `posix_spawn` helper from this executable so embedded
/// zccache compiler launches do not `fork()` this (multi-threaded) process
/// (FastLED/fbuild#2392). Idempotent; a no-op off Linux and when
/// `KERNAL_API_SPAWN_HELPER_DISABLE=1`. A failure leaves those launches on the
/// in-process path.
pub fn enable_embedded_compiler_spawn_helper() -> std::io::Result<()> {
    kernal_api::spawn_helper::enable_current_exe()
}

/// Pid of kernal-api's spawn helper while it is alive, or `None` when inactive.
pub fn embedded_compiler_spawn_helper_pid() -> Option<u32> {
    kernal_api::spawn_helper::helper_pid()
}

fn spawn_tokio_contained_here(
    command: &mut tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    if CONTAINMENT.get().is_some() {
        apply_originator(command);
        super::selected::process::configure_tokio_owner_death(command)?;
    }
    let child =
        running_process::spawn_tokio(command, running_process::TokioSpawnOptions::default())?;
    if CONTAINMENT.get().is_some() {
        super::selected::process::after_tokio_spawn(&child)?;
    }
    Ok(child)
}

pub fn pid_is_alive(pid: u32) -> bool {
    pid != 0 && super::selected::process::pid_is_alive(pid)
}

pub fn pid_executable_path(pid: u32) -> Option<NormalizedPath> {
    if pid == 0 {
        return None;
    }
    super::selected::process::pid_executable_path(pid)
}

/// Fail-closed executable identity check used before signaling recorded PIDs.
pub fn pid_exe_stem_matches(pid: u32, expected_stem: &str) -> bool {
    let Some(path) = pid_executable_path(pid) else {
        return false;
    };
    let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
        return false;
    };
    super::selected::process::exe_stem_matches(stem, expected_stem)
}

/// One process as the host describes it now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessInfo {
    pub pid: u32,
    /// The live parent. `None` at the top of the tree, and when the recorded
    /// parent has exited and its pid may belong to something else.
    pub parent_pid: Option<u32>,
    /// Host process name: an executable stem or the kernel's short name.
    pub name: String,
    /// Opaque start stamp. A pid with a different stamp is a different
    /// process, also across a host reboot. Only equality is meaningful.
    pub start_stamp: String,
    /// The process has exited but its parent has not collected it yet.
    pub exited: bool,
}

/// Describe `pid`, or `None` when it does not exist or cannot be inspected.
pub fn process_info(pid: u32) -> Option<ProcessInfo> {
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    super::selected::process::process_info(pid)
}

/// Whether the process that was `pid` with `start_stamp` is gone: the pid is
/// free, is an uncollected exit, or now belongs to another process.
///
/// When the host cannot describe a live pid the answer is `false`: a caller
/// must not reclaim something from a process that may still be running.
pub fn process_is_gone(pid: u32, start_stamp: Option<&str>) -> bool {
    if !pid_is_alive(pid) {
        return true;
    }
    process_info(pid).is_some_and(|now| {
        now.exited || start_stamp.is_some_and(|recorded| recorded != now.start_stamp)
    })
}

/// Resident memory reported by the host for one process.
///
/// `resident_bytes` is the physical memory the process currently holds;
/// `peak_resident_bytes` is the high-water mark the host tracks for it, which
/// is the value a wedged process is judged by. The peak stays `None` where the
/// host does not expose a per-pid high-water mark (a non-self pid on macOS).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryUsage {
    pub resident_bytes: u64,
    pub peak_resident_bytes: Option<u64>,
}

/// Resident memory of `pid`, or `None` when this host cannot report it.
///
/// `None` is a real answer, not a stand-in for zero: a missing `/proc`, a
/// denied task port, or a recycled pid all mean "no measurement". Callers
/// report the absence instead of printing `0 B` (FastLED/fbuild#1785).
pub fn resident_memory(pid: u32) -> Option<MemoryUsage> {
    if pid == 0 {
        return None;
    }
    super::selected::process::resident_memory(pid)
}

/// Perform one native termination operation. Escalation timing stays with the caller.
pub fn terminate_pid(pid: u32, termination: Termination) -> std::io::Result<()> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "pid is outside fbuild's supported process-id range",
        ));
    }
    super::selected::process::terminate_pid(pid, termination)
}

/// Terminate `pid` together with the process tree it leads.
///
/// [`terminate_pid`] stops exactly one process. A compiler driver is not one
/// process: `cc` forks `collect2`, which forks `ld`, and the writer that
/// matters is the grandchild. Stopping only the driver leaves that writer
/// running after fbuild has already reported a terminal failure, so a retry
/// races a process that still owns the output file (FastLED/fbuild#1867).
///
/// The host implementation signals a process group only when the kernel
/// confirms `pid` leads it; an uncontained child that shares the caller's own
/// group degrades to the single-pid kill rather than taking the caller down.
/// Termination strength is passed through unchanged.
pub fn terminate_tree(pid: u32, termination: Termination) -> std::io::Result<()> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "pid is outside fbuild's supported process-id range",
        ));
    }
    super::selected::process::terminate_tree(pid, termination)
}

pub fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_is_alive(pid) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        crate::time::sleep_blocking(Duration::from_millis(50).min(remaining));
    }
    !pid_is_alive(pid)
}

/// How an elevated program launch ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ElevationOutcome {
    /// The user declined the elevation prompt; nothing ran. Expected user
    /// control flow, not a failure.
    Declined,
    /// The elevated program ran to completion with this exit code.
    Completed(u32),
}

/// Launch `program` with `parameters` through the host's elevation prompt
/// (Windows UAC "Run as administrator"), hiding the elevated window, and
/// wait for it to exit. Callers keep all policy: who may be elevated,
/// with which arguments, and what the result means.
///
/// Fails closed on hosts without an elevation mechanic; callers on those
/// hosts must route around this rather than attempt it.
pub fn launch_elevated(
    program: &std::ffi::OsStr,
    parameters: &str,
) -> std::io::Result<ElevationOutcome> {
    super::selected::process::launch_elevated(program, parameters)
}

/// Whether the host resolves executables through a system fallback search
/// path that a child process's PATH cannot suppress (Windows consults
/// `%WINDIR%`, home of the `py` launcher; Unix resolves strictly via
/// `PATH`). Tools that assert "empty PATH ⇒ executable not found" must
/// skip their strict assertion when this returns true for the probed name.
pub fn system_exe_fallback_resolves(exe_name: &str) -> bool {
    super::selected::process::system_exe_fallback_resolves(exe_name)
}

/// Normalize native signal/exception exits to fbuild's numeric exit-code contract.
pub fn exit_code(status: ExitStatus) -> i32 {
    super::selected::process::exit_code(status)
}

/// Bridge native daemon-shutdown notifications into the shared Tokio watch
/// channel. Hosts without an additional native notification source are a no-op.
pub fn register_daemon_shutdown_handler(
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) -> std::io::Result<()> {
    super::selected::process::register_daemon_shutdown_handler(shutdown_tx)
}

/// Resolve when the host asks the daemon process to terminate (SIGTERM on
/// Unix). Never resolves on hosts whose termination requests arrive through
/// [`register_daemon_shutdown_handler`] instead (Windows close/logoff/shutdown).
pub async fn daemon_terminate_signal() {
    super::selected::process::daemon_terminate_signal().await
}

/// How long a caller should wait after a successfully delivered graceful
/// daemon termination request before escalating to a forced kill.
pub fn daemon_graceful_termination_budget() -> Duration {
    super::selected::process::daemon_graceful_termination_budget()
}

/// Build the host-correct child environment while preserving caller overlays.
pub(crate) fn command_environment(
    program: &str,
    overlay: Option<&[(&str, &str)]>,
) -> Option<Vec<(String, String)>> {
    super::selected::process::command_environment(program, overlay)
}

#[cfg(test)]
pub(crate) struct PathProbe {
    pub path: NormalizedPath,
    pub bare_args: Vec<String>,
}

#[cfg(test)]
pub(crate) fn create_path_probe(directory: &std::path::Path) -> std::io::Result<PathProbe> {
    super::selected::process::create_path_probe(directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn current_process_can_be_inspected_through_the_facade() {
        let pid = std::process::id();
        assert!(pid_is_alive(pid));
        let image = pid_executable_path(pid).expect("current process image");
        let stem = image
            .file_stem()
            .and_then(|value| value.to_str())
            .expect("current process image stem");
        assert!(pid_exe_stem_matches(pid, stem));
    }

    #[test]
    fn process_info_describes_this_process_and_its_parent() {
        let pid = std::process::id();
        let info = process_info(pid).expect("current process info");
        assert_eq!(info.pid, pid);
        assert!(!info.name.is_empty());
        assert!(!info.exited);
        assert_eq!(
            process_info(pid).expect("second look").start_stamp,
            info.start_stamp,
            "the start stamp must not drift"
        );
        let parent = info.parent_pid.expect("the test runner is the parent");
        assert!(pid_is_alive(parent));
        assert_ne!(
            process_info(parent).expect("parent info").start_stamp,
            info.start_stamp
        );
    }

    #[test]
    fn a_process_is_gone_when_its_start_stamp_no_longer_matches() {
        let pid = std::process::id();
        let info = process_info(pid).expect("current process info");
        assert!(!process_is_gone(pid, None));
        assert!(!process_is_gone(pid, Some(&info.start_stamp)));
        assert!(
            process_is_gone(pid, Some("an earlier process with this pid")),
            "a reused pid is not the recorded process"
        );
    }

    #[test]
    fn a_collected_child_is_gone() {
        let image = crate::platform::executable::current_image().expect("test image");
        let mut list_tests = command(image);
        list_tests.arg("--list");
        let mut child = spawn_contained(
            &mut list_tests,
            ContainedStdio {
                stdin: StdioSource::Null,
                stdout: StdioSource::Null,
                stderr: StdioSource::Null,
            },
        )
        .expect("child starts");
        let pid = child.id();
        child.wait().expect("child exits");
        assert!(process_is_gone(pid, None));
    }

    #[test]
    fn invalid_pids_fail_closed() {
        assert!(process_info(0).is_none());
        assert!(process_info(u32::MAX).is_none());
        assert!(process_is_gone(0, None));
        assert!(process_is_gone(u32::MAX, None));
        assert!(!pid_is_alive(0));
        assert!(pid_executable_path(0).is_none());
        assert!(!pid_exe_stem_matches(0, "fbuild-daemon"));
        assert!(wait_for_pid_exit(0, Duration::ZERO));
    }

    #[test]
    fn current_process_reports_resident_memory() {
        let usage = resident_memory(std::process::id()).expect("current process resident memory");
        assert!(
            usage.resident_bytes > 0,
            "a live process holds at least one byte: {}",
            usage.resident_bytes
        );
        if let Some(peak) = usage.peak_resident_bytes {
            assert!(
                peak >= usage.resident_bytes,
                "peak {peak} must cover the current {usage}",
                usage = usage.resident_bytes
            );
        }
    }

    #[test]
    fn resident_memory_of_pid_zero_is_absent_not_zero() {
        assert!(resident_memory(0).is_none());
    }

    #[test]
    fn termination_modes_are_neutral_values() {
        assert_ne!(Termination::Graceful, Termination::Force);
    }

    #[test]
    fn termination_rejects_pid_values_that_would_wrap_on_posix() {
        let error = terminate_pid(u32::MAX, Termination::Force)
            .expect_err("oversized PID must fail before native dispatch");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}
