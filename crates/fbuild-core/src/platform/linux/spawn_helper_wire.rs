//! Wire format between the daemon and its spawn helper (FastLED/fbuild#2209).
//!
//! The channel is a `SOCK_SEQPACKET` socketpair, so every `sendmsg` arrives as
//! exactly one message and the child's three stdio descriptors ride along with
//! the spawn request as `SCM_RIGHTS`. Messages are a tag byte followed by
//! fixed-width little-endian integers and length-prefixed byte strings.

use std::ffi::{OsStr, OsString};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

/// Descriptors attached to one spawn request: stdin, stdout, stderr.
pub(super) const STDIO_FDS: usize = 3;

const TAG_READY: u8 = 0;
const TAG_SPAWN: u8 = 1;
const TAG_KILL: u8 = 2;
const TAG_SPAWNED: u8 = 3;
const TAG_FAILED: u8 = 4;
const TAG_EXITED: u8 = 5;

/// One child the daemon asks the helper to start.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SpawnRequest {
    pub(super) id: u64,
    pub(super) program: OsString,
    pub(super) args: Vec<OsString>,
    pub(super) cwd: Option<OsString>,
    /// The child's complete environment; the helper's own is never inherited.
    pub(super) env: Vec<(OsString, OsString)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Request {
    Spawn(SpawnRequest),
    Kill { id: u64 },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reply {
    /// The helper is set up (owner-death armed) and serving requests.
    Ready,
    Spawned {
        id: u64,
        pid: u32,
    },
    Failed {
        id: u64,
        errno: i32,
    },
    /// Raw `waitpid` status of a reaped child.
    Exited {
        id: u64,
        status: i32,
    },
}

struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }
    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    fn bytes(&mut self, value: &OsStr) {
        let bytes = value.as_bytes();
        self.u32(bytes.len() as u32);
        self.0.extend_from_slice(bytes);
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)?.try_into().ok().map(u32::from_le_bytes)
    }
    fn i32(&mut self) -> Option<i32> {
        self.take(4)?.try_into().ok().map(i32::from_le_bytes)
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8)?.try_into().ok().map(u64::from_le_bytes)
    }
    fn bytes(&mut self) -> Option<OsString> {
        let len = self.u32()? as usize;
        self.take(len).map(|b| OsString::from_vec(b.to_vec()))
    }
    fn list(&mut self) -> Option<Vec<OsString>> {
        let count = self.u32()? as usize;
        (0..count).map(|_| self.bytes()).collect()
    }
}

impl Request {
    pub(super) fn encode(&self) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        match self {
            Request::Kill { id } => {
                w.u8(TAG_KILL);
                w.u64(*id);
            }
            Request::Spawn(spawn) => {
                w.u8(TAG_SPAWN);
                w.u64(spawn.id);
                w.bytes(&spawn.program);
                w.u32(spawn.args.len() as u32);
                spawn.args.iter().for_each(|arg| w.bytes(arg));
                match &spawn.cwd {
                    Some(cwd) => {
                        w.u8(1);
                        w.bytes(cwd);
                    }
                    None => w.u8(0),
                }
                w.u32(spawn.env.len() as u32);
                for (key, value) in &spawn.env {
                    w.bytes(key);
                    w.bytes(value);
                }
            }
        }
        w.0
    }

    pub(super) fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader(bytes);
        let request = match r.u8()? {
            TAG_KILL => Request::Kill { id: r.u64()? },
            TAG_SPAWN => {
                let id = r.u64()?;
                let program = r.bytes()?;
                let args = r.list()?;
                let cwd = match r.u8()? {
                    0 => None,
                    _ => Some(r.bytes()?),
                };
                let count = r.u32()? as usize;
                let env = (0..count)
                    .map(|_| Some((r.bytes()?, r.bytes()?)))
                    .collect::<Option<Vec<_>>>()?;
                Request::Spawn(SpawnRequest {
                    id,
                    program,
                    args,
                    cwd,
                    env,
                })
            }
            _ => return None,
        };
        r.0.is_empty().then_some(request)
    }
}

impl Reply {
    pub(super) fn encode(&self) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        match *self {
            Reply::Ready => w.u8(TAG_READY),
            Reply::Spawned { id, pid } => {
                w.u8(TAG_SPAWNED);
                w.u64(id);
                w.u32(pid);
            }
            Reply::Failed { id, errno } => {
                w.u8(TAG_FAILED);
                w.u64(id);
                w.u32(errno as u32);
            }
            Reply::Exited { id, status } => {
                w.u8(TAG_EXITED);
                w.u64(id);
                w.u32(status as u32);
            }
        }
        w.0
    }

    pub(super) fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader(bytes);
        let reply = match r.u8()? {
            TAG_READY => Reply::Ready,
            TAG_SPAWNED => Reply::Spawned {
                id: r.u64()?,
                pid: r.u32()?,
            },
            TAG_FAILED => Reply::Failed {
                id: r.u64()?,
                errno: r.i32()?,
            },
            TAG_EXITED => Reply::Exited {
                id: r.u64()?,
                status: r.i32()?,
            },
            _ => return None,
        };
        r.0.is_empty().then_some(reply)
    }
}

/// A connected `SOCK_SEQPACKET` pair, both ends close-on-exec.
pub(super) fn socketpair() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` is a valid two-element out-array for the call.
    let rc = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    if rc == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the kernel just returned two fresh descriptors we now own.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Raise the send buffer so a large argv/environment still fits one message.
/// The kernel caps the request at `wmem_max`; a message that still does not
/// fit fails with `EMSGSIZE` and the caller falls back to an in-process spawn.
pub(super) fn grow_send_buffer(socket: BorrowedFd<'_>) {
    let size: libc::c_int = 8 * 1024 * 1024;
    // SAFETY: `size` outlives the call and its length is passed exactly.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const size).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// Send one message, attaching `fds` as `SCM_RIGHTS` when non-empty.
pub(super) fn send(socket: BorrowedFd<'_>, bytes: &[u8], fds: &[RawFd]) -> std::io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr() as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    let fd_bytes = std::mem::size_of_val(fds) as u32;
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
    let mut control = vec![0u8; if fds.is_empty() { 0 } else { space }];
    // SAFETY: zeroed msghdr is a valid empty header; fields are filled below.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = control.len() as _;
        // SAFETY: `control` is CMSG_SPACE bytes for `fds`, so the first header
        // and its data area are in bounds.
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&raw const msg);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(fd_bytes) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr(),
                libc::CMSG_DATA(header).cast::<RawFd>(),
                fds.len(),
            );
        }
    }
    loop {
        // SAFETY: `msg` points at live buffers for the duration of the call.
        let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const msg, libc::MSG_NOSIGNAL) };
        if sent >= 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Receive one message into `buffer`. `Ok(None)` is end-of-stream: the peer
/// closed its end. Descriptors arrive close-on-exec.
pub(super) fn recv(
    socket: BorrowedFd<'_>,
    buffer: &mut Vec<u8>,
) -> std::io::Result<Option<Vec<OwnedFd>>> {
    let length = peek_length(socket)?;
    if length == 0 {
        return Ok(None);
    }
    buffer.resize(length, 0);
    let mut iov = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE((STDIO_FDS * std::mem::size_of::<RawFd>()) as u32) };
    let mut control = vec![0u8; space as usize];
    // SAFETY: zeroed msghdr is a valid empty header; fields are filled below.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = control.len() as _;
    let received = loop {
        // SAFETY: `msg` points at live buffers for the duration of the call.
        let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n >= 0 {
            break n as usize;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    buffer.truncate(received);
    // SAFETY: `msg` was filled by recvmsg; the CMSG walk stays inside it.
    Ok(Some(unsafe { collect_fds(&msg) }))
}

/// Size of the next message without consuming it; `0` means end-of-stream.
fn peek_length(socket: BorrowedFd<'_>) -> std::io::Result<usize> {
    loop {
        // SAFETY: a zero-length peek writes nothing; MSG_TRUNC reports the
        // real length of the pending packet.
        let n = unsafe {
            libc::recv(
                socket.as_raw_fd(),
                std::ptr::null_mut(),
                0,
                libc::MSG_PEEK | libc::MSG_TRUNC,
            )
        };
        if n >= 0 {
            return Ok(n as usize);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// # Safety
/// `msg` must have been populated by a successful `recvmsg`.
unsafe fn collect_fds(msg: &libc::msghdr) -> Vec<OwnedFd> {
    let mut fds = Vec::new();
    // SAFETY: caller guarantees `msg` came from recvmsg.
    let mut header = unsafe { libc::CMSG_FIRSTHDR(msg) };
    while !header.is_null() {
        // SAFETY: non-null headers returned by CMSG_* lie inside the control buffer.
        unsafe {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data_len = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let count = data_len / std::mem::size_of::<RawFd>();
                let data = libc::CMSG_DATA(header).cast::<RawFd>();
                for index in 0..count {
                    fds.push(OwnedFd::from_raw_fd(data.add(index).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(msg, header);
        }
    }
    fds
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;

    #[test]
    fn spawn_request_round_trips() {
        let request = Request::Spawn(SpawnRequest {
            id: 7,
            program: "cc".into(),
            args: vec!["-c".into(), "a b.c".into()],
            cwd: Some("/tmp/x".into()),
            env: vec![("PATH".into(), "/bin".into()), ("EMPTY".into(), "".into())],
        });
        assert_eq!(Request::decode(&request.encode()), Some(request));
        let kill = Request::Kill { id: u64::MAX };
        assert_eq!(Request::decode(&kill.encode()), Some(kill));
    }

    #[test]
    fn replies_round_trip_and_reject_garbage() {
        for reply in [
            Reply::Ready,
            Reply::Spawned { id: 1, pid: 42 },
            Reply::Failed { id: 2, errno: 26 },
            Reply::Exited { id: 3, status: -1 },
        ] {
            assert_eq!(Reply::decode(&reply.encode()), Some(reply));
        }
        assert_eq!(Reply::decode(&[99]), None);
        assert_eq!(Reply::decode(&[TAG_SPAWNED, 1]), None);
    }

    #[test]
    fn descriptors_cross_the_socketpair() {
        let (a, b) = socketpair().expect("socketpair");
        let file = std::fs::File::open("/dev/null").expect("open /dev/null");
        send(a.as_fd(), b"hi", &[file.as_raw_fd(); 3]).expect("send");
        let mut buffer = Vec::new();
        let fds = recv(b.as_fd(), &mut buffer)
            .expect("recv")
            .expect("message");
        assert_eq!(buffer, b"hi");
        assert_eq!(fds.len(), 3);
        drop(a);
        assert!(recv(b.as_fd(), &mut buffer).expect("eof").is_none());
    }
}
