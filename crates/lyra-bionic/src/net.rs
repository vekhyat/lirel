//! Linux sockets over Windows sockets: addresses, options and error numbers differ.

use crate::event::{ERR, HUP, IN, OUT};
use crate::fs::{EAGAIN, EINVAL, EIO};
use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Networking::WinSock as ws;

const AF_INET: u16 = 2;
/// Linux's number; Windows has [`ws::AF_INET6`].
const AF_INET6: u16 = 10;
const EINPROGRESS: i64 = 115;
const EALREADY: i64 = 114;
const ENOTCONN: i64 = 107;
const ENOPROTOOPT: i64 = 92;
const EAFNOSUPPORT: i64 = 97;

/// The Linux error number for a Windows Sockets one.
fn errno(code: i32) -> i64 {
    match code {
        10004 => 4,
        10013 => 13,
        10014 => 14,
        10022 => EINVAL,
        10024 => 24,
        10035 => EAGAIN,
        10036 => EINPROGRESS,
        10037 => 114,
        10038..=10044 => i64::from(code) - 9950,
        10045 => 95,
        10046 => 96,
        10047 => EAFNOSUPPORT,
        10048 => 98,
        10049 => 99,
        10050 => 100,
        10051 => 101,
        10052 => 102,
        10053 => 103,
        10054 => 104,
        10055 => 105,
        10056 => 106,
        10057 => ENOTCONN,
        10058 => 108,
        10060 => 110,
        10061 => 111,
        10064 => 112,
        10065 => 113,
        _ => EIO,
    }
}

fn last_error() -> i64 {
    // SAFETY: no preconditions.
    errno(unsafe { ws::WSAGetLastError() })
}

/// 0 or more as it is, a failure as minus the error number.
fn result(r: i32) -> i64 {
    if r < 0 { -last_error() } else { r.into() }
}

pub(crate) fn start() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        // SAFETY: an out slot; plain data.
        unsafe {
            let mut data = std::mem::zeroed();
            ws::WSAStartup(0x202, &mut data);
        }
    });
}

pub(crate) struct Socket {
    socket: ws::SOCKET,
    /// A non-blocking `connect` is in flight: use `select` while polling so Windows 10 builds
    /// before 2004 (1809-1909) report refused connects instead of stalling in `WSAPoll`.
    connecting: AtomicBool,
}

impl Drop for Socket {
    fn drop(&mut self) {
        // SAFETY: this socket, closed once.
        unsafe { ws::closesocket(self.socket) };
    }
}

/// Room for any address, as Windows lays it out.
type Address = [u8; 128];

/// A Linux address as Windows takes it: only the number of the IPv6 family differs.
unsafe fn to_windows(at: *const c_void, len: usize) -> Result<(Address, i32), i64> {
    let mut a = [0; 128];
    if at.is_null() || !(2..=128).contains(&len) {
        return Err(-EINVAL);
    }
    // SAFETY: the caller's address of `len` bytes.
    unsafe { ptr::copy_nonoverlapping(at.cast(), a.as_mut_ptr(), len) };
    match u16::from_le_bytes([a[0], a[1]]) {
        AF_INET6 => a[..2].copy_from_slice(&ws::AF_INET6.to_le_bytes()),
        AF_INET | 0 => {}
        _ => return Err(-EAFNOSUPPORT),
    }
    Ok((a, len as i32))
}

/// Writes a Windows address to the caller's buffer the way Linux does.
unsafe fn from_windows(mut a: Address, len: i32, out: *mut c_void, out_len: *mut u32) {
    if out.is_null() || out_len.is_null() {
        return;
    }
    if u16::from_le_bytes([a[0], a[1]]) == ws::AF_INET6 {
        a[..2].copy_from_slice(&AF_INET6.to_le_bytes());
    }
    // SAFETY: the caller's buffer of `*out_len` bytes.
    unsafe {
        let n = (len.max(0) as usize).min(*out_len as usize);
        ptr::copy_nonoverlapping(a.as_ptr(), out.cast(), n);
        *out_len = len as u32;
    }
}

const SOCK_NONBLOCK: u64 = 0x800;
const MSG_DONTWAIT: u64 = 0x40;
/// `MSG_OOB`, `MSG_PEEK` and `MSG_DONTROUTE` mean the same on both.
const MSG_COMMON: u64 = 7;

impl Socket {
    fn adopt(socket: ws::SOCKET) -> Socket {
        Socket {
            socket,
            connecting: AtomicBool::new(false),
        }
    }

    pub(crate) fn new(family: u64, kind: u64, protocol: u64) -> Result<Socket, i64> {
        start();
        let family = match family as u16 {
            AF_INET => ws::AF_INET,
            AF_INET6 => ws::AF_INET6,
            _ => return Err(-EAFNOSUPPORT),
        };
        // SAFETY: plain values.
        let s = unsafe { ws::socket(family.into(), (kind & 0xf) as i32, protocol as i32) };
        if s == ws::INVALID_SOCKET {
            return Err(-last_error());
        }
        let socket = Socket::adopt(s);
        if kind & 0xf == ws::SOCK_STREAM as u64 {
            socket.notice_dead_connections();
        }
        if kind & SOCK_NONBLOCK != 0 {
            socket.set_nonblocking(true);
        }
        Ok(socket)
    }

    /// Ends a connection whose other end stopped answering, within seconds. Apple's libraries
    /// keep connections open between requests and would wait on a dead one for up to 20 seconds
    /// (see `UNACKNOWLEDGED` in lyra-fairplay, which does this on Linux).
    fn notice_dead_connections(&self) {
        let tcp = ws::IPPROTO_TCP;
        for (level, option, value) in [
            (ws::SOL_SOCKET, ws::SO_KEEPALIVE, 1),
            (tcp, ws::TCP_KEEPIDLE, 2),
            (tcp, ws::TCP_KEEPINTVL, 1),
            (tcp, ws::TCP_KEEPCNT, 3),
            (tcp, ws::TCP_MAXRT, 4),
        ] {
            let _ = self.set(level, option, &i32::to_le_bytes(value));
        }
    }

    pub(crate) fn set_nonblocking(&self, on: bool) {
        let mut value = u32::from(on);
        // SAFETY: an open socket and a word on the stack.
        unsafe { ws::ioctlsocket(self.socket, ws::FIONBIO, &mut value) };
    }

    pub(crate) fn available(&self) -> Result<u32, i64> {
        let mut n = 0;
        // SAFETY: an open socket and an out slot.
        match unsafe { ws::ioctlsocket(self.socket, ws::FIONREAD, &mut n) } {
            0 => Ok(n),
            _ => Err(-last_error()),
        }
    }

    /// The `events` (`poll`'s numbers) that are ready within `ms` milliseconds, below zero for
    /// no limit.
    pub(crate) fn poll(&self, events: u32, ms: i32) -> u32 {
        if self.connecting.load(Ordering::Acquire) {
            return self.poll_connecting(events, ms);
        }
        self.poll_wsapoll(events, ms)
    }

    fn poll_wsapoll(&self, events: u32, ms: i32) -> u32 {
        let mut want = 0;
        if events & IN != 0 {
            want |= ws::POLLRDNORM;
        }
        if events & OUT != 0 {
            want |= ws::POLLWRNORM;
        }
        let mut fd = ws::WSAPOLLFD {
            fd: self.socket,
            events: want,
            revents: 0,
        };
        // SAFETY: one entry.
        if unsafe { ws::WSAPoll(&mut fd, 1, ms) } < 0 {
            return ERR;
        }
        let has = |bit: i16, linux: u32| if fd.revents & bit != 0 { linux } else { 0 };
        // A connection the other end closed reads as readable too, as on Linux.
        has(ws::POLLRDNORM, IN)
            | has(ws::POLLWRNORM, OUT)
            | has(ws::POLLERR, ERR)
            | has(ws::POLLHUP, HUP | events & IN)
    }

    /// Waits for a non-blocking `connect` to complete using Winsock `select()`, which reports
    /// refused connects via `exceptfds` on all Windows 10 builds (including 1809-1909, where
    /// `WSAPoll` silently times out). Always monitors `writefds` regardless of `events` so
    /// completion is detected even for `events == 0` or `IN`, then delegates established-socket
    /// readiness (including hangups and OOB) to `WSAPoll`.
    fn poll_connecting(&self, events: u32, ms: i32) -> u32 {
        let start = (ms > 0).then(std::time::Instant::now);
        let mut write = ws::FD_SET::default();
        let mut except = ws::FD_SET::default();
        write.fd_count = 1;
        write.fd_array[0] = self.socket;
        except.fd_count = 1;
        except.fd_array[0] = self.socket;
        let tv = (ms >= 0).then(|| ws::TIMEVAL {
            tv_sec: ms / 1000,
            tv_usec: (ms % 1000) * 1000,
        });
        let tv_ptr = tv.as_ref().map_or(ptr::null(), ptr::from_ref);
        // SAFETY: valid FD_SETs containing one open socket and an optional TIMEVAL.
        let n = unsafe { ws::select(0, ptr::null_mut(), &raw mut write, &raw mut except, tv_ptr) };
        if n < 0 {
            self.connecting.store(false, Ordering::Release);
            return ERR;
        }
        if n == 0 {
            return 0;
        }
        self.connecting.store(false, Ordering::Release);
        if write.fd_count != 0 {
            let left = match start {
                Some(t) => {
                    let elapsed = t.elapsed().as_millis().min(ms as u128) as i32;
                    ms - elapsed
                }
                None => ms,
            };
            return self.poll_wsapoll(events, left);
        }
        ERR | HUP | (events & OUT)
    }

    pub(crate) unsafe fn connect(&self, at: *const c_void, len: usize) -> i64 {
        // SAFETY: the caller's address.
        let (address, len) = match unsafe { to_windows(at, len) } {
            Ok(a) => a,
            Err(e) => return e,
        };
        // SAFETY: an open socket and a whole address.
        match result(unsafe { ws::connect(self.socket, address.as_ptr().cast(), len) }) {
            // Windows says "would block" where Linux says "in progress".
            e if e == -EAGAIN => {
                self.connecting.store(true, Ordering::Release);
                -EINPROGRESS
            }
            e if e == -EALREADY => e,
            r => {
                self.connecting.store(false, Ordering::Release);
                r
            }
        }
    }

    pub(crate) unsafe fn bind(&self, at: *const c_void, len: usize) -> i64 {
        // SAFETY: the caller's address.
        match unsafe { to_windows(at, len) } {
            // SAFETY: an open socket and a whole address.
            Ok((a, n)) => result(unsafe { ws::bind(self.socket, a.as_ptr().cast(), n) }),
            Err(e) => e,
        }
    }

    pub(crate) fn listen(&self, backlog: i32) -> i64 {
        // SAFETY: an open socket.
        result(unsafe { ws::listen(self.socket, backlog) })
    }

    pub(crate) unsafe fn accept(
        &self,
        out: *mut c_void,
        out_len: *mut u32,
        flags: u64,
    ) -> Result<Socket, i64> {
        let (mut a, mut len) = ([0; 128], 128);
        // SAFETY: an open socket and room for any address.
        let s = unsafe { ws::accept(self.socket, a.as_mut_ptr().cast(), &mut len) };
        if s == ws::INVALID_SOCKET {
            return Err(-last_error());
        }
        // SAFETY: the caller's buffer.
        unsafe { from_windows(a, len, out, out_len) };
        let socket = Socket::adopt(s);
        socket.set_nonblocking(flags & SOCK_NONBLOCK != 0);
        Ok(socket)
    }

    pub(crate) unsafe fn name(&self, peer: bool, out: *mut c_void, out_len: *mut u32) -> i64 {
        let (mut a, mut len): (Address, i32) = ([0; 128], 128);
        let at = a.as_mut_ptr().cast();
        // SAFETY: an open socket and room for any address.
        let r = result(unsafe {
            if peer {
                ws::getpeername(self.socket, at, &mut len)
            } else {
                ws::getsockname(self.socket, at, &mut len)
            }
        });
        if r == 0 {
            // SAFETY: the caller's buffer.
            unsafe { from_windows(a, len, out, out_len) };
        }
        r
    }

    pub(crate) unsafe fn send(
        &self,
        data: &[u8],
        flags: u64,
        to: *const c_void,
        to_len: usize,
    ) -> i64 {
        if flags & MSG_DONTWAIT != 0 && self.poll(OUT, 0) == 0 {
            return -EAGAIN;
        }
        let (at, len) = (data.as_ptr(), data.len().min(i32::MAX as usize) as i32);
        let flags = (flags & MSG_COMMON) as i32;
        // SAFETY: an open socket, the caller's data and address.
        let r = unsafe {
            if to.is_null() {
                result(ws::send(self.socket, at, len, flags))
            } else {
                match to_windows(to, to_len) {
                    Ok((a, n)) => result(ws::sendto(
                        self.socket,
                        at,
                        len,
                        flags,
                        a.as_ptr().cast(),
                        n,
                    )),
                    Err(e) => e,
                }
            }
        };
        if r >= 0 {
            self.connecting.store(false, Ordering::Release);
        }
        r
    }

    pub(crate) unsafe fn receive(
        &self,
        buf: &mut [u8],
        flags: u64,
        from: *mut c_void,
        from_len: *mut u32,
    ) -> i64 {
        if flags & MSG_DONTWAIT != 0 && self.poll(IN, 0) == 0 {
            return -EAGAIN;
        }
        let (at, len) = (buf.as_mut_ptr(), buf.len().min(i32::MAX as usize) as i32);
        let flags = (flags & MSG_COMMON) as i32;
        let (mut a, mut n): (Address, i32) = ([0; 128], 128);
        // SAFETY: an open socket and the caller's buffers.
        let r = unsafe {
            if from.is_null() {
                result(ws::recv(self.socket, at, len, flags))
            } else {
                let to = a.as_mut_ptr().cast();
                let r = result(ws::recvfrom(self.socket, at, len, flags, to, &mut n));
                if r >= 0 {
                    from_windows(a, n, from, from_len);
                }
                r
            }
        };
        if r >= 0 {
            self.connecting.store(false, Ordering::Release);
        }
        r
    }

    pub(crate) fn shutdown(&self, how: i32) -> i64 {
        // SAFETY: an open socket.
        result(unsafe { ws::shutdown(self.socket, how) })
    }

    fn set(&self, level: i32, option: i32, value: &[u8]) -> i64 {
        // SAFETY: an open socket and a value of the length given.
        result(unsafe {
            ws::setsockopt(
                self.socket,
                level,
                option,
                value.as_ptr(),
                value.len() as i32,
            )
        })
    }

    pub(crate) fn set_option(&self, level: u64, option: u64, value: &[u8]) -> i64 {
        let Some((level, option)) = windows_option(level, option) else {
            return -ENOPROTOOPT;
        };
        if is_timeout(level, option) {
            // Linux takes seconds and microseconds, Windows milliseconds.
            let word = |i: usize| {
                value
                    .get(i * 8..i * 8 + 8)
                    .map(|b| i64::from_le_bytes(b.try_into().expect("8 bytes")))
            };
            let (Some(s), Some(us)) = (word(0), word(1)) else {
                return -EINVAL;
            };
            let ms = (s * 1000 + (us + 999) / 1000).clamp(0, i64::from(i32::MAX));
            return self.set(level, option, &(ms as u32).to_le_bytes());
        }
        self.set(level, option, value)
    }

    pub(crate) unsafe fn option(
        &self,
        level: u64,
        option: u64,
        out: *mut c_void,
        out_len: *mut u32,
    ) -> i64 {
        let Some((level, option)) = windows_option(level, option) else {
            return -ENOPROTOOPT;
        };
        let (mut value, mut len) = ([0u8; 128], 128);
        // SAFETY: an open socket and out slots.
        let r = result(unsafe {
            ws::getsockopt(self.socket, level, option, value.as_mut_ptr(), &mut len)
        });
        if r < 0 {
            return r;
        }
        if (level, option) == (ws::SOL_SOCKET, ws::SO_ERROR) {
            let code = i32::from_le_bytes([value[0], value[1], value[2], value[3]]);
            let linux = if code == 0 { 0 } else { errno(code) as i32 };
            value[..4].copy_from_slice(&linux.to_le_bytes());
        }
        // SAFETY: the caller's buffer of `*out_len` bytes.
        unsafe {
            // Windows answers yes-or-no options with one byte in places; callers want an int.
            let n = (len.max(4) as usize).min(*out_len as usize);
            ptr::copy_nonoverlapping(value.as_ptr(), out.cast(), n);
            *out_len = n as u32;
        }
        0
    }
}

fn is_timeout(level: i32, option: i32) -> bool {
    level == ws::SOL_SOCKET && matches!(option, ws::SO_RCVTIMEO | ws::SO_SNDTIMEO)
}

/// Linux's level and option numbers as Windows has them.
fn windows_option(level: u64, option: u64) -> Option<(i32, i32)> {
    let socket = |o| Some((ws::SOL_SOCKET, o));
    match (level, option) {
        (1, 2) => socket(ws::SO_REUSEADDR),
        (1, 3) => socket(ws::SO_TYPE),
        (1, 4) => socket(ws::SO_ERROR),
        (1, 7) => socket(ws::SO_SNDBUF),
        (1, 8) => socket(ws::SO_RCVBUF),
        (1, 9) => socket(ws::SO_KEEPALIVE),
        (1, 20) => socket(ws::SO_RCVTIMEO),
        (1, 21) => socket(ws::SO_SNDTIMEO),
        (6, 1) => Some((ws::IPPROTO_TCP, ws::TCP_NODELAY)),
        (6, 4) => Some((ws::IPPROTO_TCP, ws::TCP_KEEPIDLE)),
        (6, 5) => Some((ws::IPPROTO_TCP, ws::TCP_KEEPINTVL)),
        (6, 6) => Some((ws::IPPROTO_TCP, ws::TCP_KEEPCNT)),
        (41, 26) => Some((ws::IPPROTO_IPV6, ws::IPV6_V6ONLY)),
        _ => None,
    }
}

/// Two connected sockets, for `socketpair` and `pipe`: Windows has neither for sockets, so they
/// meet on the loopback address.
pub(crate) fn pair() -> std::io::Result<(Socket, Socket)> {
    use std::net::{TcpListener, TcpStream};
    use std::os::windows::io::IntoRawSocket;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let one = TcpStream::connect(listener.local_addr()?)?;
    let other = loop {
        // Another program may connect first.
        let (other, from) = listener.accept()?;
        if from == one.local_addr()? {
            break other;
        }
    };
    one.set_nodelay(true)?;
    other.set_nodelay(true)?;
    let adopt = |s: TcpStream| Socket::adopt(s.into_raw_socket() as ws::SOCKET);
    Ok((adopt(one), adopt(other)))
}

/// `gethostbyname` has no caller that matters: name lookups go through
/// `getaddrinfo`, which the caller of [`crate::load`] provides.
pub(crate) unsafe extern "sysv64" fn gethostbyname(name: *const c_char) -> *mut c_void {
    // SAFETY: a NUL-terminated name.
    log::debug!("gethostbyname({:?})", unsafe { CStr::from_ptr(name) });
    ptr::null_mut()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_reports_readable_writable_and_eof() {
        let (a, b) = pair().unwrap();
        assert_ne!(a.poll(OUT, 0) & OUT, 0);
        assert_eq!(b.poll(IN, 0), 0);

        // SAFETY: no destination address for a connected socket.
        assert_eq!(unsafe { a.send(b"hi", 0, ptr::null(), 0) }, 2);
        assert_ne!(b.poll(IN, 1000) & IN, 0);

        let mut buf = [0u8; 4];
        // SAFETY: writable buffer of 4 bytes, no peer address requested.
        assert_eq!(
            unsafe { b.receive(&mut buf, 0, ptr::null_mut(), ptr::null_mut()) },
            2
        );
        assert_eq!(&buf[..2], b"hi");

        drop(a);
        assert_ne!(b.poll(IN, 1000) & IN, 0);
        // SAFETY: writable buffer of 4 bytes, no peer address requested.
        assert_eq!(
            unsafe { b.receive(&mut buf, 0, ptr::null_mut(), ptr::null_mut()) },
            0
        );
        // Established sockets keep `WSAPoll`, so hangups are still reported even with `events == 0`.
        assert_eq!(b.shutdown(1), 0);
        assert_ne!(b.poll(0, 1000) & HUP, 0);
    }

    #[test]
    fn poll_transitions_connected_nonblocking_socket_back_to_wsapoll() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();

        let client = Socket::new(
            u64::from(AF_INET),
            ws::SOCK_STREAM as u64 | SOCK_NONBLOCK,
            0,
        )
        .unwrap();
        let mut addr = [0u8; 16];
        addr[..2].copy_from_slice(&AF_INET.to_le_bytes());
        addr[2..4].copy_from_slice(&port.to_be_bytes());
        addr[4..8].copy_from_slice(&[127, 0, 0, 1]);
        // SAFETY: valid 16-byte Linux sockaddr_in for the listening loopback socket.
        let rc = unsafe { client.connect(addr.as_ptr().cast(), addr.len()) };
        assert_eq!(rc, -EINPROGRESS, "expected non-blocking connect in flight");
        assert!(client.connecting.load(Ordering::Acquire));
        let (server, _) = listener.accept().unwrap();
        let revents = client.poll(OUT, 2000);
        assert_ne!(revents & OUT, 0, "expected OUT, got {revents:#x}");
        assert_eq!(revents & ERR, 0, "unexpected ERR: {revents:#x}");
        assert!(!client.connecting.load(Ordering::Acquire));

        drop(server);
        assert_ne!(client.poll(IN, 1000) & IN, 0);
        assert_eq!(client.shutdown(1), 0);
        assert_ne!(client.poll(0, 1000) & HUP, 0);
    }

    #[test]
    fn poll_reports_hangup_when_peer_closes_before_first_poll() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();

        let client = Socket::new(
            u64::from(AF_INET),
            ws::SOCK_STREAM as u64 | SOCK_NONBLOCK,
            0,
        )
        .unwrap();
        let mut addr = [0u8; 16];
        addr[..2].copy_from_slice(&AF_INET.to_le_bytes());
        addr[2..4].copy_from_slice(&port.to_be_bytes());
        addr[4..8].copy_from_slice(&[127, 0, 0, 1]);
        // SAFETY: valid 16-byte Linux sockaddr_in for the listening loopback socket.
        let rc = unsafe { client.connect(addr.as_ptr().cast(), addr.len()) };
        assert_eq!(rc, -EINPROGRESS, "expected non-blocking connect in flight");
        assert!(client.connecting.load(Ordering::Acquire));
        let (server, _) = listener.accept().unwrap();
        drop(server);

        let revents = client.poll(0, 1000);
        assert_ne!(revents & HUP, 0, "expected HUP, got {revents:#x}");
        assert!(!client.connecting.load(Ordering::Acquire));
    }

    #[test]
    fn poll_does_not_misreport_oob_data_before_first_poll_as_connect_error() {
        use std::os::windows::io::AsRawSocket;

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();

        let client = Socket::new(
            u64::from(AF_INET),
            ws::SOCK_STREAM as u64 | SOCK_NONBLOCK,
            0,
        )
        .unwrap();
        let mut addr = [0u8; 16];
        addr[..2].copy_from_slice(&AF_INET.to_le_bytes());
        addr[2..4].copy_from_slice(&port.to_be_bytes());
        addr[4..8].copy_from_slice(&[127, 0, 0, 1]);
        // SAFETY: valid 16-byte Linux sockaddr_in for the listening loopback socket.
        let rc = unsafe { client.connect(addr.as_ptr().cast(), addr.len()) };
        assert_eq!(rc, -EINPROGRESS, "expected non-blocking connect in flight");
        assert!(client.connecting.load(Ordering::Acquire));
        let (server, _) = listener.accept().unwrap();
        // SAFETY: live server socket and 1-byte urgent payload.
        assert_eq!(
            unsafe {
                ws::send(
                    server.as_raw_socket() as ws::SOCKET,
                    b"!".as_ptr(),
                    1,
                    ws::MSG_OOB,
                )
            },
            1
        );
        // Wait deterministically for the urgent byte to arrive before calling `client.poll`.
        let mut oob = ws::FD_SET {
            fd_count: 1,
            ..Default::default()
        };
        oob.fd_array[0] = client.socket;
        let tv = ws::TIMEVAL {
            tv_sec: 1,
            tv_usec: 0,
        };
        // SAFETY: valid FD_SET containing the live client socket and a 1s TIMEVAL.
        assert_eq!(
            unsafe {
                ws::select(
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &raw mut oob,
                    &raw const tv,
                )
            },
            1
        );

        let revents = client.poll(OUT, 1000);
        assert_ne!(revents & OUT, 0, "expected OUT, got {revents:#x}");
        assert_eq!(
            revents & (ERR | HUP),
            0,
            "unexpected error flags: {revents:#x}"
        );
        assert!(!client.connecting.load(Ordering::Acquire));

        let (mut err, mut len) = (0i32, size_of::<i32>() as u32);
        // SAFETY: valid output buffer for SO_ERROR.
        assert_eq!(
            unsafe { client.option(1, 4, (&raw mut err).cast(), &mut len) },
            0
        );
        assert_eq!(err, 0);
        drop(server);
    }

    #[test]
    fn poll_reports_refused_nonblocking_connect() {
        const ETIMEDOUT: i32 = 110;
        const ECONNREFUSED: i32 = 111;

        // Bind a TCP socket without calling `listen()` so the port stays reserved (no reuse race)
        // while rejecting incoming connections with RST.
        let holder = Socket::new(u64::from(AF_INET), ws::SOCK_STREAM as u64, 0).unwrap();
        let mut bind_addr = [0u8; 16];
        bind_addr[..2].copy_from_slice(&AF_INET.to_le_bytes());
        bind_addr[4..8].copy_from_slice(&[127, 0, 0, 1]);
        // SAFETY: valid 16-byte Linux sockaddr_in for 127.0.0.1:0.
        assert_eq!(
            unsafe { holder.bind(bind_addr.as_ptr().cast(), bind_addr.len()) },
            0
        );
        let (mut bound, mut bound_len) = ([0u8; 16], 16u32);
        // SAFETY: valid 16-byte output buffer for getsockname.
        assert_eq!(
            unsafe { holder.name(false, bound.as_mut_ptr().cast(), &mut bound_len) },
            0
        );

        let s = Socket::new(
            u64::from(AF_INET),
            ws::SOCK_STREAM as u64 | SOCK_NONBLOCK,
            0,
        )
        .unwrap();
        // SAFETY: valid 16-byte Linux sockaddr_in returned by `holder.name`.
        let rc = unsafe { s.connect(bound.as_ptr().cast(), bound_len as usize) };
        assert_eq!(rc, -EINPROGRESS, "expected non-blocking connect in flight");
        assert!(s.connecting.load(Ordering::Acquire));

        let revents = s.poll(OUT, 5000);
        assert_ne!(revents & ERR, 0, "expected ERR, got {revents:#x}");
        assert_ne!(revents & HUP, 0, "expected HUP, got {revents:#x}");
        assert_ne!(revents & OUT, 0, "expected OUT with ERR, got {revents:#x}");
        assert!(!s.connecting.load(Ordering::Acquire));

        let (mut err, mut len) = (0i32, size_of::<i32>() as u32);
        // SAFETY: valid output buffer for SO_ERROR.
        assert_eq!(
            unsafe { s.option(1, 4, (&raw mut err).cast(), &mut len) },
            0
        );
        // `notice_dead_connections` sets `TCP_MAXRT`, which makes Winsock report a refused
        // connect as `WSAETIMEDOUT` (`110`) on native Windows instead of `WSAECONNREFUSED` (`111`).
        assert!(
            matches!(err, ETIMEDOUT | ECONNREFUSED),
            "expected ECONNREFUSED or ETIMEDOUT, got {err}"
        );
        drop(holder);
    }
}
