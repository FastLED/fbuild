use std::os::unix::process::ExitStatusExt;

#[cfg(test)]
#[path = "process_tests.rs"]
mod tests;

use crate::path::NormalizedPath;
use crate::platform::process::{DetachedEnvironment, Termination};

pub(crate) use super::owner_thread::spawn_tokio_on_owner_thread;

pub(crate) use super::spawn_helper::HelperChild;

/// Start `command` through the spawn helper so the daemon never forks
/// (FastLED/fbuild#2209).
pub(crate) fn spawn_via_helper(
    command: &tokio::process::Command,
    plan: &crate::platform::process::ContainedStdioPlan,
    env_cleared: bool,
) -> crate::platform::process::HelperOutcome<crate::platform::process::ContainedTokioChild> {
    use crate::platform::process::{ContainedTokioChild, HelperOutcome};
    let (child, pipes) = match super::spawn_helper::try_spawn(command, plan, env_cleared) {
        HelperOutcome::Spawned(spawned) => spawned,
        HelperOutcome::Failed(error) => return HelperOutcome::Failed(error),
        HelperOutcome::Unavailable => return HelperOutcome::Unavailable,
    };
    let converted = (|| -> std::io::Result<_> {
        let stdin = pipes
            .stdin
            .map(|fd| tokio::process::ChildStdin::from_std(std::process::ChildStdin::from(fd)))
            .transpose()?;
        let stdout = pipes
            .stdout
            .map(|fd| tokio::process::ChildStdout::from_std(std::process::ChildStdout::from(fd)))
            .transpose()?;
        let stderr = pipes
            .stderr
            .map(|fd| tokio::process::ChildStderr::from_std(std::process::ChildStderr::from(fd)))
            .transpose()?;
        Ok((stdin, stdout, stderr))
    })();
    match converted {
        Ok((stdin, stdout, stderr)) => HelperOutcome::Spawned(ContainedTokioChild::from_helper(
            child, stdin, stdout, stderr,
        )),
        // Dropping `child` kills it.
        Err(error) => HelperOutcome::Failed(error),
    }
}

pub(crate) fn enable_spawn_helper() {
    super::spawn_helper::enable();
}

pub(crate) fn run_spawn_helper_if_requested() -> Option<i32> {
    super::spawn_helper::run_if_requested()
}

pub(crate) fn spawn_helper_pid() -> Option<u32> {
    super::spawn_helper::helper_pid()
}

pub(crate) fn register_daemon_shutdown_handler(
    _shutdown_tx: tokio::sync::watch::Sender<bool>,
) -> std::io::Result<()> {
    Ok(())
}

pub(crate) async fn daemon_terminate_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut sigterm) => {
            sigterm.recv().await;
        }
        Err(error) => {
            tracing::warn!(
                "cannot install SIGTERM handler ({error}); SIGTERM will kill the daemon without a flush"
            );
            std::future::pending::<()>().await
        }
    }
}

/// Resident memory of `pid` from `/proc/<pid>/status`.
///
/// `VmRSS` is the current resident set and `VmHWM` the high-water mark. Both
/// are accounted in KiB. A process that is gone, or a kernel without the
/// field, yields `None` rather than a zero (FastLED/fbuild#1785).
pub(crate) fn resident_memory(pid: u32) -> Option<crate::platform::process::MemoryUsage> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let mut resident_bytes = None;
    let mut peak_resident_bytes = None;
    for line in status.lines() {
        if let Some(value) = line.strip_prefix("VmRSS:") {
            resident_bytes = parse_status_kib(value);
        } else if let Some(value) = line.strip_prefix("VmHWM:") {
            peak_resident_bytes = parse_status_kib(value);
        }
    }
    Some(crate::platform::process::MemoryUsage {
        resident_bytes: resident_bytes?,
        peak_resident_bytes,
    })
}

/// Parse the `"   1234 kB"` tail of a `/proc/<pid>/status` memory line.
///
/// Bare `kB` is 1024 bytes on Linux; anything else is not a size we can name,
/// so it is reported as absent.
fn parse_status_kib(value: &str) -> Option<u64> {
    let mut fields = value.split_whitespace();
    let amount: u64 = fields.next()?.parse().ok()?;
    if fields.next()? != "kB" {
        return None;
    }
    amount.checked_mul(1024)
}

pub(crate) fn daemon_graceful_termination_budget() -> std::time::Duration {
    std::time::Duration::from_secs(crate::daemon_health::TERMINATE_EXIT_BUDGET.as_secs() + 1)
}

pub(crate) fn configure_tokio_owner_death(
    command: &mut tokio::process::Command,
) -> std::io::Result<()> {
    // SAFETY: the pre-exec closure calls only async-signal-safe libc operations,
    // performs no allocation, and exits immediately if the parent already died.
    unsafe {
        command.pre_exec(|| {
            if setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if prctl(PR_SET_PDEATHSIG, SIGKILL) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if getppid() == 1 {
                _exit(1);
            }
            Ok(())
        });
    }
    Ok(())
}

pub(crate) fn after_tokio_spawn(_child: &tokio::process::Child) -> std::io::Result<()> {
    Ok(())
}

/// Unix resolves executables strictly via `PATH`; there is no system
/// fallback directory a child PATH cannot suppress.
pub(crate) fn system_exe_fallback_resolves(_exe_name: &str) -> bool {
    false
}

/// Linux has no single elevation mechanic; callers must not attempt this
/// and should route around it.
pub(crate) fn launch_elevated(
    _program: &std::ffi::OsStr,
    _parameters: &str,
) -> std::io::Result<super::super::process::ElevationOutcome> {
    Err(std::io::Error::other(
        "elevated process launch is a Windows-only mechanic",
    ))
}

pub(crate) fn spawn_detached(
    command: &mut std::process::Command,
    stderr: Option<&std::fs::File>,
    environment: DetachedEnvironment,
) -> std::io::Result<u32> {
    let stderr = match stderr {
        Some(file) => running_process::DaemonStdioSource::File(file),
        None => running_process::DaemonStdioSource::Null,
    };
    let child = running_process::spawn_daemon_with_stdio_and_env_policy(
        command,
        running_process::DaemonStdio {
            stdout: running_process::DaemonStdioSource::Null,
            stderr,
        },
        match environment {
            DetachedEnvironment::Inherit => running_process::EnvironmentPolicy::Inherit,
            DetachedEnvironment::Clear => running_process::EnvironmentPolicy::Clear,
        },
    )?;
    Ok(child.id())
}

pub(crate) fn pid_is_alive(pid: u32) -> bool {
    if pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: the range check above makes the cast lossless; signal 0 only probes.
    let result = unsafe { kill(pid as i32, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(EPERM)
}

/// Facts from `/proc/<pid>/stat`. The start stamp pairs the kernel's start
/// tick with the boot id: ticks restart at every boot, and wall-clock start
/// times shift whenever the clock is corrected.
pub(crate) fn process_info(pid: u32) -> Option<crate::platform::process::ProcessInfo> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name is in parentheses and may itself contain spaces or `)`.
    let (head, tail) = stat.rsplit_once(')')?;
    let (_, name) = head.split_once('(')?;
    let fields: Vec<&str> = tail.split_whitespace().collect();
    let parent: u32 = fields.get(1)?.parse().ok()?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    Some(crate::platform::process::ProcessInfo {
        pid,
        parent_pid: (parent != 0).then_some(parent),
        name: name.to_string(),
        start_stamp: format!("{}:{}", boot.trim(), fields.get(19)?),
        exited: matches!(*fields.first()?, "Z" | "X" | "x"),
    })
}

pub(crate) fn pid_executable_path(pid: u32) -> Option<NormalizedPath> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(Into::into)
}

pub(crate) fn exe_stem_matches(actual: &str, expected: &str) -> bool {
    actual == expected
}

pub(crate) fn terminate_pid(pid: u32, termination: Termination) -> std::io::Result<()> {
    if pid > i32::MAX as u32 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "pid is outside the host process-id range",
        ));
    }
    let signal = match termination {
        Termination::Graceful => SIGTERM,
        Termination::Force => SIGKILL,
    };
    // SAFETY: both facade and local checks make the PID cast lossless, and the
    // signal is one of the two constants selected above.
    let result = unsafe { kill(pid as i32, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Terminate `pid` together with every process in the group it leads.
///
/// Contained children are put in a group they lead (`setpgid(0, 0)` in
/// [`configure_tokio_owner_death`]), so a compiler driver's whole tree --
/// `cc` -> `collect2` -> `ld` -- answers to one group signal. The group is
/// signalled only when the kernel confirms `pid` leads it: an uncontained
/// child shares fbuild's own group, and signalling that would take this
/// process down with it. A tree that is already gone is a successful no-op,
/// matching the containment contract for a finished command
/// (FastLED/fbuild#1867).
pub(crate) fn terminate_tree(pid: u32, termination: Termination) -> std::io::Result<()> {
    if pid > i32::MAX as u32 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "pid is outside the host process-id range",
        ));
    }
    let signal = match termination {
        Termination::Graceful => SIGTERM,
        Termination::Force => SIGKILL,
    };
    // SAFETY: `getpgid` only reads kernel state for a pid; the cast is
    // lossless under the range check above.
    let group = unsafe { getpgid(pid as i32) };
    if group != pid as i32 {
        return terminate_pid_or_gone(pid, termination);
    }
    // SAFETY: the kernel confirmed `pid` leads this group, and the signal is
    // one of the two constants selected above.
    if unsafe { kill(-group, signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(ESRCH) {
        return Ok(());
    }
    Err(error)
}

/// Single-pid termination that treats a vanished pid as already stopped.
fn terminate_pid_or_gone(pid: u32, termination: Termination) -> std::io::Result<()> {
    match terminate_pid(pid, termination) {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(ESRCH) => Ok(()),
        Err(error) => Err(error),
    }
}

const EPERM: i32 = 1;
const ESRCH: i32 = 3;
const SIGKILL: i32 = 9;
const SIGTERM: i32 = 15;
const PR_SET_PDEATHSIG: i32 = 1;

unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
    fn getpgid(pid: i32) -> i32;
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn prctl(option: i32, ...) -> i32;
    fn getppid() -> i32;
    fn _exit(status: i32) -> !;
}

pub(crate) fn exit_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| -status.signal().unwrap_or(1))
}

pub(crate) fn command_environment(
    _program: &str,
    overlay: Option<&[(&str, &str)]>,
) -> Option<Vec<(String, String)>> {
    overlay.filter(|values| !values.is_empty()).map(|values| {
        let mut environment: std::collections::BTreeMap<String, String> =
            std::env::vars().collect();
        environment.extend(
            values
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string())),
        );
        environment.into_iter().collect()
    })
}

#[cfg(test)]
pub(crate) fn create_path_probe(
    directory: &std::path::Path,
) -> std::io::Result<super::super::process::PathProbe> {
    let path = directory.join("fbuild_1219_probe");
    std::fs::write(&path, "#!/bin/sh\necho overlay-marker\n")?;
    super::fs::set_executable(&path)?;
    Ok(super::super::process::PathProbe {
        path: path.into(),
        bare_args: vec!["fbuild_1219_probe".to_string()],
    })
}
