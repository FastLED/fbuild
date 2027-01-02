use std::sync::OnceLock;

use crate::path::NormalizedPath;
use crate::platform::process::{DetachedEnvironment, Termination};

type Handle = *mut std::ffi::c_void;

#[derive(Clone, Copy)]
struct JobHandle(Handle);

// SAFETY: a Windows kernel HANDLE is an opaque process-wide value; this wrapper
// never dereferences it, and the intentionally leaked job outlives all threads.
unsafe impl Send for JobHandle {}
// SAFETY: all operations on the shared job handle are kernel-synchronized.
unsafe impl Sync for JobHandle {}

static TOKIO_JOB: OnceLock<JobHandle> = OnceLock::new();
static SHUTDOWN_TX: OnceLock<tokio::sync::watch::Sender<bool>> = OnceLock::new();

/// Windows delivers termination requests as console control events, which
/// `register_daemon_shutdown_handler` already routes to graceful shutdown.
pub(crate) async fn daemon_terminate_signal() {
    std::future::pending::<()>().await
}

/// Resident memory of `pid` from `GetProcessMemoryInfo`.
///
/// `PROCESS_QUERY_LIMITED_INFORMATION` is the narrowest right that answers
/// this for another user's process, and is what Vista+ grants without
/// elevation. A failed open (protected or recycled pid) yields `None`
/// (FastLED/fbuild#1785).
pub(crate) fn resident_memory(pid: u32) -> Option<crate::platform::process::MemoryUsage> {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    // SAFETY: the handle is closed on every path that obtains one, and the
    // counters struct is passed with its own byte length.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut counters = ProcessMemoryCounters {
            cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
            ..ProcessMemoryCounters::default()
        };
        let reported = GetProcessMemoryInfo(process, &mut counters, counters.cb);
        CloseHandle(process);
        if reported == 0 {
            return None;
        }
        Some(crate::platform::process::MemoryUsage {
            resident_bytes: counters.working_set_size as u64,
            peak_resident_bytes: Some(counters.peak_working_set_size as u64),
        })
    }
}

pub(crate) fn daemon_graceful_termination_budget() -> std::time::Duration {
    std::time::Duration::from_secs(5)
}

pub(crate) fn register_daemon_shutdown_handler(
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) -> std::io::Result<()> {
    SHUTDOWN_TX.get_or_init(|| shutdown_tx);
    // SAFETY: the callback has the required system ABI and process lifetime.
    let registered = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), 1) };
    if registered == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

unsafe extern "system" fn console_ctrl_handler(control_type: u32) -> i32 {
    if is_shutdown_control_event(control_type) {
        if let Some(shutdown_tx) = SHUTDOWN_TX.get() {
            let _ = shutdown_tx.send(true);
            // Windows gives close handlers about five seconds and shutdown
            // handlers longer. Hold the native callback while the neutral
            // daemon shutdown path runs; normal process exit cuts this short.
            crate::time::sleep_blocking(std::time::Duration::from_millis(3500));
        }
        1
    } else {
        0
    }
}

const fn is_shutdown_control_event(control_type: u32) -> bool {
    matches!(control_type, 2 | 5 | 6)
}

pub(crate) fn configure_tokio_owner_death(
    _command: &mut tokio::process::Command,
) -> std::io::Result<()> {
    Ok(())
}

/// Windows consults system directories (notably `%WINDIR%`, home of the
/// `py` launcher) through a fallback exe-search that survives any child
/// PATH override. Report whether `exe_name` would so resolve.
pub(crate) fn system_exe_fallback_resolves(exe_name: &str) -> bool {
    let bare = exe_name.strip_suffix(".exe").unwrap_or(exe_name);
    let windir =
        std::env::var_os("WINDIR").unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
    std::path::Path::new(&windir)
        .join(format!("{bare}.exe"))
        .exists()
}

/// Windows elevation mechanic: `ShellExecuteExW` with the `runas` verb,
/// a hidden window, and `SEE_MASK_NOCLOSEPROCESS` so the caller can wait
/// for the elevated child and read its exit code.
pub(crate) fn launch_elevated(
    program: &std::ffi::OsStr,
    parameters: &str,
) -> std::io::Result<super::super::process::ElevationOutcome> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_CANCELLED, GetLastError, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    fn wide(value: &std::ffi::OsStr) -> Vec<u16> {
        value.encode_wide().chain(Some(0)).collect()
    }

    let program_wide = wide(program);
    let verb_wide = wide(std::ffi::OsStr::new("runas"));
    let parameters_wide = wide(std::ffi::OsStr::new(parameters));
    // SAFETY: all pointer fields target NUL-terminated buffers that remain
    // alive through ShellExecuteExW; zero is the documented initialization
    // for unused structure fields.
    let mut execute: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    execute.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    execute.fMask = SEE_MASK_NOCLOSEPROCESS;
    execute.lpVerb = verb_wide.as_ptr();
    execute.lpFile = program_wide.as_ptr();
    execute.lpParameters = parameters_wide.as_ptr();
    execute.nShow = SW_HIDE;
    // SAFETY: `execute` is fully initialized as described above; the caller
    // owns the choice of program and parameters.
    if unsafe { ShellExecuteExW(&mut execute) } == 0 {
        // SAFETY: GetLastError reads thread-local state immediately after
        // ShellExecuteExW's documented failure return.
        let error = unsafe { GetLastError() };
        if error == ERROR_CANCELLED {
            return Ok(super::super::process::ElevationOutcome::Declined);
        }
        return Err(std::io::Error::from_raw_os_error(error as i32));
    }
    if execute.hProcess.is_null() {
        return Err(std::io::Error::other(
            "elevated launch returned no process handle",
        ));
    }
    // SAFETY: hProcess was requested through SEE_MASK_NOCLOSEPROCESS and
    // belongs to this caller. The handle is closed on every path below.
    let wait = unsafe { WaitForSingleObject(execute.hProcess, INFINITE) };
    if wait != WAIT_OBJECT_0 {
        // SAFETY: closes the valid owned process handle before returning.
        unsafe { CloseHandle(execute.hProcess) };
        return Err(std::io::Error::other(format!(
            "elevated launch wait failed ({wait})"
        )));
    }
    let mut exit_code = 1u32;
    // SAFETY: valid completed process handle and writable local exit code.
    let got_exit_code = unsafe { GetExitCodeProcess(execute.hProcess, &mut exit_code) };
    // SAFETY: closes the valid owned process handle exactly once.
    unsafe { CloseHandle(execute.hProcess) };
    if got_exit_code == 0 {
        return Err(std::io::Error::other(
            "cannot read elevated process exit status",
        ));
    }
    Ok(super::super::process::ElevationOutcome::Completed(
        exit_code,
    ))
}

/// Owner-death here is not tied to the forking thread, so contained children
/// fork on the caller's thread as before (FastLED/fbuild#1628 is Linux-only).
pub(crate) fn spawn_tokio_on_owner_thread(
    command: &mut tokio::process::Command,
    spawn: fn(&mut tokio::process::Command) -> std::io::Result<tokio::process::Child>,
) -> std::io::Result<tokio::process::Child> {
    spawn(command)
}

pub(crate) fn after_tokio_spawn(child: &tokio::process::Child) -> std::io::Result<()> {
    let Some(raw) = child.raw_handle() else {
        return Ok(());
    };
    let job = ensure_job()?;
    // SAFETY: `raw` is borrowed from the live Tokio child and `job` is the
    // process-lifetime handle returned by `ensure_job`.
    let ok = unsafe { AssignProcessToJobObject(job, raw) };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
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
    // SAFETY: OpenProcess accepts a numeric PID and returns an owned handle.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let mut code = 0;
    // SAFETY: `handle` is live and `code` is a writable local value.
    let ok = unsafe { GetExitCodeProcess(handle, &mut code) };
    // SAFETY: close the owned handle exactly once after its final use.
    unsafe { CloseHandle(handle) };
    ok != 0 && code == STILL_ACTIVE
}

/// Creation time of `pid` in 100 ns ticks. It identifies a process for as long
/// as the host keeps its pid, and differs for whatever reuses the pid later.
fn creation_time(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    // SAFETY: OpenProcess accepts a numeric PID and returns an owned handle.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: `handle` is live and all four out-pointers are writable locals.
    let ok = unsafe {
        windows_sys::Win32::System::Threading::GetProcessTimes(
            handle,
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    // SAFETY: close the owned handle exactly once after its final use.
    unsafe { CloseHandle(handle) };
    (ok != 0).then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// Parent pid and image name from a process snapshot.
fn snapshot_entry(pid: u32) -> Option<(u32, String)> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    // SAFETY: the call takes no pointers and returns an owned handle.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: an all-zero PROCESSENTRY32W is a valid value of plain integers.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: the snapshot is live and `entry` carries its own size.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    let mut found = None;
    while more {
        if entry.th32ProcessID == pid {
            let len = entry
                .szExeFile
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(entry.szExeFile.len());
            let image = String::from_utf16_lossy(&entry.szExeFile[..len]);
            found = Some((entry.th32ParentProcessID, image));
            break;
        }
        // SAFETY: as for the first call.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: close the owned handle exactly once after its final use.
    unsafe { CloseHandle(snapshot) };
    found
}

/// Windows never clears a recorded parent pid, so the parent is reported only
/// when the process now holding that pid was created no later than the child.
pub(crate) fn process_info(pid: u32) -> Option<crate::platform::process::ProcessInfo> {
    let created = creation_time(pid)?;
    let (parent, image) = snapshot_entry(pid)?;
    let parent_pid = (parent != 0 && creation_time(parent).is_some_and(|time| time <= created))
        .then_some(parent);
    Some(crate::platform::process::ProcessInfo {
        pid,
        parent_pid,
        name: image
            .strip_suffix(".exe")
            .or_else(|| image.strip_suffix(".EXE"))
            .unwrap_or(&image)
            .to_string(),
        start_stamp: created.to_string(),
        exited: !pid_is_alive(pid),
    })
}

pub(crate) fn pid_executable_path(pid: u32) -> Option<NormalizedPath> {
    // SAFETY: OpenProcess accepts a numeric PID and returns an owned handle.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut buffer = vec![0_u16; 1024];
    let mut size = buffer.len() as u32;
    // SAFETY: the buffer has `size` writable u16 elements and both out-pointers
    // remain valid for the duration of the call.
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size) };
    // SAFETY: close the owned handle exactly once after its final use.
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return None;
    }
    let image = String::from_utf16_lossy(&buffer[..size as usize]);
    (!image.is_empty()).then(|| NormalizedPath::from(image))
}

pub(crate) fn exe_stem_matches(actual: &str, expected: &str) -> bool {
    actual.eq_ignore_ascii_case(expected)
}

pub(crate) fn terminate_pid(pid: u32, _termination: Termination) -> std::io::Result<()> {
    // SAFETY: OpenProcess accepts a numeric PID and returns an owned handle.
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `handle` is live and was opened with PROCESS_TERMINATE access.
    let ok = unsafe { TerminateProcess(handle, 1) };
    // SAFETY: close the owned handle exactly once after its final use.
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Terminate `pid` -- and, on Windows, the tree it owns.
///
/// Windows containment is a Job Object created at spawn time; fbuild's
/// contained async spawn path does not retain that handle, so no tree-wide
/// kill is reachable from a bare pid here. The caller still gets the process
/// itself stopped, and the tree keeps the `KILL_ON_JOB_CLOSE` guarantee the
/// spawn path establishes. The handle handoff for a per-command tree kill is
/// the Windows half of FastLED/fbuild#1867.
///
/// A pid the host cannot resolve is a successful no-op, matching the Unix
/// contract: `OpenProcess` reports a vanished pid as `ERROR_INVALID_PARAMETER`.
pub(crate) fn terminate_tree(pid: u32, termination: Termination) -> std::io::Result<()> {
    const ERROR_INVALID_PARAMETER: i32 = 87;
    match terminate_pid(pid, termination) {
        Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER) => Ok(()),
        result => result,
    }
}

pub(crate) fn exit_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(-1)
}

pub(crate) fn command_environment(
    program: &str,
    overlay: Option<&[(&str, &str)]>,
) -> Option<Vec<(String, String)>> {
    let mut environment: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    if let Some(executable_dir) = std::path::Path::new(program).parent() {
        let executable_dir = executable_dir.to_string_lossy();
        if !executable_dir.is_empty() {
            let current_path = environment
                .get("PATH")
                .or_else(|| environment.get("Path"))
                .cloned()
                .unwrap_or_default();
            environment.insert(
                "PATH".to_string(),
                format!("{executable_dir};{current_path}"),
            );
        }
    }
    if environment.contains_key("MSYSTEM") || environment.contains_key("MSYS") {
        strip_msys_environment(&mut environment);
    }
    if let Some(overlay) = overlay {
        for (key, value) in overlay {
            environment.retain(|existing, _| !existing.eq_ignore_ascii_case(key));
            environment.insert((*key).to_string(), (*value).to_string());
        }
    }
    Some(environment.into_iter().collect())
}

fn strip_msys_environment(environment: &mut std::collections::BTreeMap<String, String>) {
    const PREFIXES: &[&str] = &["MSYS", "MINGW", "CHERE", "ORIGINAL_PATH"];
    const EXACT: &[&str] = &[
        "SHELL",
        "SHLVL",
        "TERM",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "TMPDIR",
        "TMP",
        "TEMP",
        "_",
        "!",
        "POSIXLY_CORRECT",
        "EXECIGNORE",
        "HOSTTYPE",
        "MACHTYPE",
        "OSTYPE",
        "CONFIG_SITE",
    ];
    environment.retain(|key, _| {
        !PREFIXES.iter().any(|prefix| key.starts_with(prefix)) && !EXACT.contains(&key.as_str())
    });
    if let Some(path) = environment.get("PATH").cloned() {
        let filtered = path
            .split(';')
            .filter(|entry| {
                let lower = entry.to_lowercase();
                !entry.starts_with('/')
                    && !lower.contains("\\msys")
                    && !lower.contains("/msys")
                    && !lower.contains("/usr/")
            })
            .collect::<Vec<_>>()
            .join(";");
        environment.insert("PATH".to_string(), filtered);
    }
}

#[cfg(test)]
pub(crate) fn create_path_probe(
    directory: &std::path::Path,
) -> std::io::Result<super::super::process::PathProbe> {
    let system_root = std::env::var_os("SystemRoot").ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "SystemRoot is not set")
    })?;
    let source = std::path::Path::new(&system_root)
        .join("System32")
        .join("cmd.exe");
    let path = directory.join("fbuild_1219_probe.exe");
    std::fs::copy(source, &path)?;
    Ok(super::super::process::PathProbe {
        path: path.into(),
        bare_args: vec![
            "fbuild_1219_probe".to_string(),
            "/C".to_string(),
            "echo overlay-marker".to_string(),
        ],
    })
}

fn ensure_job() -> std::io::Result<Handle> {
    if let Some(job) = TOKIO_JOB.get() {
        return Ok(job.0);
    }
    // SAFETY: null security/name pointers request documented defaults and the
    // returned handle is retained for the process lifetime.
    let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
    if job.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let mut info = JobObjectExtendedLimitInformation::default();
    info.basic_limit_information.limit_flags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    // SAFETY: `info` has the ABI layout declared below and remains writable for
    // the exact byte length supplied; `job` is a live owned job handle.
    let ok = unsafe {
        SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            (&mut info as *mut JobObjectExtendedLimitInformation).cast(),
            std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
        )
    };
    if ok == 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: configuration failed, so this thread still solely owns the
        // valid job handle and closes it exactly once before returning.
        unsafe { CloseHandle(job) };
        return Err(error);
    }
    // Lazy `get_or_init` rather than `OnceLock::set`: the loser of the race is
    // visible as a different handle, so the extra job must still be closed
    // exactly once (FastLED/fbuild#840, lint
    // `require_oncelock_install_before_use`).
    let installed = TOKIO_JOB.get_or_init(|| JobHandle(job));
    if installed.0 != job {
        // SAFETY: another thread installed the process-lifetime job first;
        // `job` is the valid, unshared handle created by this thread.
        unsafe { CloseHandle(job) };
    }
    Ok(installed.0)
}

const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const STILL_ACTIVE: u32 = 259;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0800;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

/// `PROCESS_MEMORY_COUNTERS` from `psapi.h`, at the `usize` width Windows uses
/// for `SIZE_T`.
#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetProcessMemoryInfo(
        process: Handle,
        counters: *mut ProcessMemoryCounters,
        counters_len: u32,
    ) -> i32;
    fn SetConsoleCtrlHandler(
        handler_routine: Option<unsafe extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
    fn CreateJobObjectW(security_attrs: Handle, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, info_class: i32, info: Handle, info_len: u32) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn OpenProcess(desired_access: u32, inherit: i32, pid: u32) -> Handle;
    fn CloseHandle(handle: Handle) -> i32;
    fn GetExitCodeProcess(handle: Handle, exit_code: *mut u32) -> i32;
    fn QueryFullProcessImageNameW(
        handle: Handle,
        flags: u32,
        buffer: *mut u16,
        size: *mut u32,
    ) -> i32;
    fn TerminateProcess(handle: Handle, exit_code: u32) -> i32;
}

/// No spawn helper on this host: contained children spawn in-process.
pub(crate) enum HelperChild {}

impl HelperChild {
    pub(crate) fn id(&self) -> Option<u32> {
        match *self {}
    }

    pub(crate) async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match *self {}
    }

    pub(crate) fn start_kill(&mut self) -> std::io::Result<()> {
        match *self {}
    }
}

pub(crate) fn spawn_via_helper(
    _command: &tokio::process::Command,
    _plan: &crate::platform::process::ContainedStdioPlan,
    _env_cleared: bool,
) -> crate::platform::process::HelperOutcome<crate::platform::process::ContainedTokioChild> {
    crate::platform::process::HelperOutcome::Unavailable
}

pub(crate) fn enable_spawn_helper() {}

pub(crate) fn run_spawn_helper_if_requested() -> Option<i32> {
    None
}

pub(crate) fn spawn_helper_pid() -> Option<u32> {
    None
}

#[cfg(test)]
mod shutdown_handler_tests {
    #[test]
    fn only_close_logoff_and_shutdown_are_bridged() {
        for event in [2, 5, 6] {
            assert!(super::is_shutdown_control_event(event));
        }
        for event in [0, 1, 3, 4, 7] {
            assert!(!super::is_shutdown_control_event(event));
        }
    }
}
