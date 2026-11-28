//! The spawn helper process itself (FastLED/fbuild#2209).
//!
//! A small, single-threaded process the daemon starts with `posix_spawn`. It
//! forks every contained child from its own tiny address space, so the large
//! multi-threaded daemon never forks. Each child gets `setpgid(0, 0)` and a
//! `PR_SET_PDEATHSIG(SIGKILL)` tied to this process's only thread, and this
//! process carries its own parent-death signal tied to the daemon. A dead
//! daemon therefore takes the helper and, through it, every child down.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Stdio};

use super::spawn_helper_wire::{self as wire, Reply, Request, SpawnRequest};

/// Hidden first argument that turns an fbuild image into the spawn helper.
pub(crate) const HELPER_ARG: &str = "__fbuild-spawn-helper";

struct Live {
    child: Child,
    pidfd: OwnedFd,
}

/// Run the helper if this process was started as one; returns its exit code.
pub(crate) fn run_if_requested() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != HELPER_ARG {
        return None;
    }
    let owner = args.next()?.to_str()?.parse::<i32>().ok()?;
    // The daemon hands the helper its socket as stdin.
    // SAFETY: fd 0 is the socket the daemon installed; nothing else owns it.
    let socket = unsafe { OwnedFd::from_raw_fd(0) };
    Some(serve(socket, owner))
}

fn serve(socket: OwnedFd, owner: i32) -> i32 {
    // SAFETY: plain prctl/getppid calls on this process.
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
            return 2;
        }
        // The daemon may have died before the signal was armed.
        if libc::getppid() != owner {
            return 1;
        }
    }
    if pidfd_open(std::process::id() as i32).is_err() {
        // Without pidfds the helper cannot wait on children and requests;
        // the daemon sees EOF before `Ready` and keeps spawning in-process.
        return 3;
    }
    if wire::send(socket.as_fd(), &Reply::Ready.encode(), &[]).is_err() {
        return 4;
    }
    let mut live: HashMap<u64, Live> = HashMap::new();
    let code = event_loop(socket.as_fd(), &mut live);
    kill_all(&mut live);
    code
}

fn event_loop(socket: BorrowedFd<'_>, live: &mut HashMap<u64, Live>) -> i32 {
    let mut buffer = Vec::new();
    loop {
        let mut ids = Vec::with_capacity(live.len());
        let mut polls = vec![libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        for (id, entry) in live.iter() {
            ids.push(*id);
            polls.push(libc::pollfd {
                fd: entry.pidfd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // SAFETY: `polls` is a live array of `polls.len()` entries.
        let rc = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, -1) };
        if rc == -1 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return 5;
        }
        for (index, id) in ids.iter().enumerate() {
            if polls[index + 1].revents != 0 {
                reap(socket, live, *id);
            }
        }
        if polls[0].revents != 0 && !handle_request(socket, live, &mut buffer) {
            return 0;
        }
    }
}

/// Serve one request; `false` once the daemon has gone away.
fn handle_request(
    socket: BorrowedFd<'_>,
    live: &mut HashMap<u64, Live>,
    buffer: &mut Vec<u8>,
) -> bool {
    let fds = match wire::recv(socket, buffer) {
        Ok(Some(fds)) => fds,
        Ok(None) | Err(_) => return false,
    };
    match Request::decode(buffer) {
        Some(Request::Spawn(request)) => {
            let id = request.id;
            let reply = match spawn(request, fds) {
                Ok(entry) => {
                    let pid = entry.child.id();
                    live.insert(id, entry);
                    Reply::Spawned { id, pid }
                }
                Err(error) => Reply::Failed {
                    id,
                    errno: error.raw_os_error().unwrap_or(libc::EINVAL),
                },
            };
            wire::send(socket, &reply.encode(), &[]).is_ok()
        }
        Some(Request::Kill { id }) => {
            if let Some(entry) = live.get_mut(&id) {
                // Unreaped, so the pid cannot have been recycled.
                let _ = entry.child.kill();
            }
            true
        }
        // A malformed request means the peer is not a daemon we understand.
        None => false,
    }
}

fn spawn(request: SpawnRequest, fds: Vec<OwnedFd>) -> std::io::Result<Live> {
    let [stdin, stdout, stderr]: [OwnedFd; wire::STDIO_FDS] = fds
        .try_into()
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EBADF))?;
    // allow-direct-spawn: the spawn helper is the containment mechanism; it forks from its own small image.
    let mut command = std::process::Command::new(&request.program);
    command
        .args(&request.args)
        .env_clear()
        .envs(request.env)
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    if let Some(cwd) = &request.cwd {
        command.current_dir(cwd);
    }
    let helper = std::process::id() as i32;
    // SAFETY: the closure calls only async-signal-safe libc functions and
    // allocates nothing.
    unsafe {
        command.pre_exec(move || {
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != helper {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    match pidfd_open(child.id() as i32) {
        Ok(pidfd) => Ok(Live { child, pidfd }),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(error)
        }
    }
}

fn reap(socket: BorrowedFd<'_>, live: &mut HashMap<u64, Live>, id: u64) {
    let Some(entry) = live.get_mut(&id) else {
        return;
    };
    if let Ok(Some(status)) = entry.child.try_wait() {
        live.remove(&id);
        let _ = wire::send(
            socket,
            &Reply::Exited {
                id,
                status: status.into_raw(),
            }
            .encode(),
            &[],
        );
    }
}

/// The daemon is gone: stop every child's process group and reap it.
fn kill_all(live: &mut HashMap<u64, Live>) {
    for entry in live.values_mut() {
        let pid = entry.child.id() as i32;
        // SAFETY: the child is unreaped, so `pid` still names it and the
        // group it leads.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let _ = entry.child.kill();
        let _ = entry.child.wait();
    }
    live.clear();
}

fn pidfd_open(pid: i32) -> std::io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes a pid and flags and returns a new descriptor.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the kernel returned a fresh descriptor we now own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}
