//! TCP and UDP sockets, mapped onto non-blocking host sockets.

use super::fd::{Kind, OpenFile, PipeEnd};
use super::sys::{Sys, EAGAIN, EBADF, EINVAL, O_CLOEXEC, O_NONBLOCK};
use super::{Kernel, Proc};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::cell::Cell;
use std::io;
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::os::fd::AsRawFd;
use std::rc::Rc;

const EPIPE: i64 = 32;
const ENOTSOCK: i64 = 88;
const EAFNOSUPPORT: i64 = 97;
const EISCONN: i64 = 106;
const ENOTCONN: i64 = 107;
const EALREADY: i64 = 114;
const EINPROGRESS: i64 = 115;
const AF_INET: u16 = 2;
const AF_INET6: u16 = 10;
const MAX_DATAGRAM: usize = 1 << 17;

pub struct Sock {
    pub socket: Socket,
    ipv6: bool,
    stream: bool,
    connecting: Cell<bool>,
}

fn errno(e: &io::Error) -> i64 {
    if e.kind() == io::ErrorKind::WouldBlock {
        return EAGAIN;
    }
    match e.raw_os_error() {
        Some(libc::EINPROGRESS) => EINPROGRESS,
        Some(libc::EALREADY) => EALREADY,
        Some(libc::ECONNREFUSED) => 111,
        Some(libc::ECONNRESET) => 104,
        Some(libc::ECONNABORTED) => 103,
        Some(libc::ETIMEDOUT) => 110,
        Some(libc::ENETUNREACH) => 101,
        Some(libc::ENETDOWN) => 100,
        Some(libc::EHOSTUNREACH) => 113,
        Some(libc::EADDRINUSE) => 98,
        Some(libc::EADDRNOTAVAIL) => 99,
        Some(libc::EMSGSIZE) => 90,
        Some(libc::ENOTCONN) => ENOTCONN,
        Some(libc::EISCONN) => EISCONN,
        Some(libc::EPIPE) => EPIPE,
        Some(libc::EACCES) => 13,
        Some(libc::EAFNOSUPPORT) => EAFNOSUPPORT,
        _ => EINVAL,
    }
}

/// `poll` the host socket without waiting: `(readable, writable, hung_up)`.
pub fn readiness(s: &Sock) -> (bool, bool, bool) {
    let mut p = libc::pollfd { fd: s.socket.as_raw_fd(), events: libc::POLLIN | libc::POLLOUT, revents: 0 };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut p, 1, 0) };
    (
        p.revents & libc::POLLIN != 0,
        p.revents & libc::POLLOUT != 0,
        p.revents & (libc::POLLHUP | libc::POLLERR) != 0,
    )
}

fn read_addr(p: &Proc, at: u64, len: u64) -> Option<SocketAddr> {
    if at == 0 || len < 8 {
        return None;
    }
    let family = p.cpu.mem.load_u16(at);
    let port = u16::from_be_bytes([p.cpu.mem.read_u8(at + 2), p.cpu.mem.read_u8(at + 3)]);
    match family {
        AF_INET => {
            let ip: [u8; 4] = p.cpu.mem.read_bytes(at + 4, 4).try_into().ok()?;
            Some(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(ip), port)))
        }
        AF_INET6 if len >= 28 => {
            let ip: [u8; 16] = p.cpu.mem.read_bytes(at + 8, 16).try_into().ok()?;
            Some(SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(ip), port, 0, p.cpu.mem.load_u32(at + 24))))
        }
        _ => None,
    }
}

/// Store a Linux `sockaddr`, updating the value-result length at `len_at`.
fn write_addr(p: &mut Proc, addr: Option<SocketAddr>, at: u64, len_at: u64) {
    if at == 0 || len_at == 0 {
        return;
    }
    let mut b = Vec::new();
    match addr {
        Some(SocketAddr::V4(a)) => {
            b.extend(AF_INET.to_le_bytes());
            b.extend(a.port().to_be_bytes());
            b.extend(a.ip().octets());
            b.resize(16, 0);
        }
        Some(SocketAddr::V6(a)) => {
            b.extend(AF_INET6.to_le_bytes());
            b.extend(a.port().to_be_bytes());
            b.extend(a.flowinfo().to_le_bytes());
            b.extend(a.ip().octets());
            b.extend(a.scope_id().to_le_bytes());
        }
        None => {}
    }
    let room = p.cpu.mem.load_u32(len_at) as usize;
    p.cpu.mem.write_bytes(at, &b[..b.len().min(room)]);
    p.cpu.mem.store_u32(len_at, b.len() as u32);
}

fn sock_of(p: &Proc, fd: u64) -> Result<Rc<OpenFile>, i64> {
    let file = p.fds.get(&(fd as i32)).ok_or(-EBADF)?.file.clone();
    Ok(file)
}

/// Send `data`; `None` means "would block".
pub fn send(s: &Sock, data: &[u8], to: Option<SocketAddr>) -> Result<Option<usize>, i64> {
    let r = match to {
        Some(a) if !s.stream => s.socket.send_to(data, &SockAddr::from(a)),
        _ => s.socket.send(data),
    };
    match r {
        Ok(n) => Ok(Some(n)),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(-errno(&e)),
    }
}

/// Receive up to `max` bytes; `None` means "would block".
pub fn recv(s: &Sock, max: usize, peek: bool) -> Result<Option<(Vec<u8>, Option<SocketAddr>)>, i64> {
    let mut buf = vec![MaybeUninit::<u8>::new(0); max.min(MAX_DATAGRAM)];
    let flags = if peek { libc::MSG_PEEK } else { 0 };
    match s.socket.recv_from_with_flags(&mut buf, flags) {
        Ok((n, from)) => {
            // SAFETY: every element was initialised above.
            let data = buf[..n].iter().map(|b| unsafe { b.assume_init() }).collect();
            Ok(Some((data, from.as_socket())))
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(-errno(&e)),
    }
}

struct Msg {
    name: u64,
    name_len: u64,
    iov: Vec<(u64, u64)>,
    control_len_at: u64,
    flags_at: u64,
}

fn msghdr(p: &Proc, at: u64) -> Msg {
    Msg {
        name: p.cpu.mem.load_u64(at),
        name_len: at + 8,
        iov: Kernel::iovecs(p, p.cpu.mem.load_u64(at + 16), p.cpu.mem.load_u64(at + 24)),
        control_len_at: at + 40,
        flags_at: at + 48,
    }
}

impl Kernel {
    fn would_block(file: &OpenFile, flags: u64) -> Sys {
        const MSG_DONTWAIT: u64 = 0x40;
        if file.flags.get() & O_NONBLOCK != 0 || flags & MSG_DONTWAIT != 0 {
            Sys::Ret(-EAGAIN)
        } else {
            Sys::Block
        }
    }

    fn socket_call(&mut self, p: &mut Proc, nr: u64, a: [u64; 6]) -> Result<Sys, i64> {
        const MSG_PEEK: u64 = 2;
        if nr == 198 {
            let (domain, ipv6) = match a[0] as u16 {
                AF_INET => (Domain::IPV4, false),
                AF_INET6 => (Domain::IPV6, true),
                _ => return Err(-EAFNOSUPPORT),
            };
            let (kind, stream) = match a[1] & 0xf {
                1 => (Type::STREAM, true),
                2 => (Type::DGRAM, false),
                _ => return Err(-EINVAL),
            };
            let proto = if stream { Protocol::TCP } else { Protocol::UDP };
            let socket = Socket::new(domain, kind, Some(proto)).map_err(|e| -errno(&e))?;
            socket.set_nonblocking(true).map_err(|e| -errno(&e))?;
            let sock = Sock { socket, ipv6, stream, connecting: Cell::new(false) };
            let file = OpenFile::new(Kind::Socket(sock), 2 | a[1] as u32 & O_NONBLOCK, "");
            return Ok(Sys::Ret(p.add_fd(file, a[1] as u32 & O_CLOEXEC != 0)));
        }
        if nr == 199 {
            // Only AF_UNIX pairs exist: two crossed pipes.
            if a[0] != 1 {
                return Err(-EAFNOSUPPORT);
            }
            let (r1, w1) = PipeEnd::pair();
            let (r2, w2) = PipeEnd::pair();
            let flags = 2 | a[1] as u32 & O_NONBLOCK;
            let cloexec = a[1] as u32 & O_CLOEXEC != 0;
            let x = p.add_fd(OpenFile::new(Kind::Duplex(r1, w2), flags, ""), cloexec);
            let y = p.add_fd(OpenFile::new(Kind::Duplex(r2, w1), flags, ""), cloexec);
            p.cpu.mem.store_u32(a[3], x as u32);
            p.cpu.mem.store_u32(a[3] + 4, y as u32);
            return Ok(Sys::Ret(0));
        }
        let file = sock_of(p, a[0])?;
        if let Kind::Duplex(..) = file.kind {
            // `send`/`recv` on a socket pair.
            return Ok(match nr {
                206 => self.sys_write(p, a[0] as i32, &[(a[1], a[2])]),
                207 => self.sys_read(p, a[0] as i32, &[(a[1], a[2])]),
                210 => Sys::Ret(0),
                _ => Sys::Ret(-EINVAL),
            });
        }
        let Kind::Socket(s) = &file.kind else { return Err(-ENOTSOCK) };
        let io = |r: io::Result<()>| r.map(|()| Sys::Ret(0)).map_err(|e| -errno(&e));
        match nr {
            200 => io(s.socket.bind(&read_addr(p, a[1], a[2]).ok_or(-EINVAL)?.into())),
            201 => io(s.socket.listen(a[1].min(128) as i32)),
            202 | 242 => match s.socket.accept() {
                Ok((socket, from)) => {
                    socket.set_nonblocking(true).map_err(|e| -errno(&e))?;
                    let flags = if nr == 242 { a[3] as u32 } else { 0 };
                    let sock = Sock { socket, ipv6: s.ipv6, stream: true, connecting: Cell::new(false) };
                    write_addr(p, from.as_socket(), a[1], a[2]);
                    let new = OpenFile::new(Kind::Socket(sock), 2 | flags & O_NONBLOCK, "");
                    Ok(Sys::Ret(p.add_fd(new, flags & O_CLOEXEC != 0)))
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Self::would_block(&file, 0)),
                Err(e) => Err(-errno(&e)),
            },
            203 => {
                let nonblock = file.flags.get() & O_NONBLOCK != 0;
                if s.connecting.get() {
                    let (_, writable, hup) = readiness(s);
                    if !writable && !hup {
                        return Ok(if nonblock { Sys::Ret(-EALREADY) } else { Sys::Block });
                    }
                    s.connecting.set(false);
                    return match s.socket.take_error() {
                        Ok(None) => Ok(Sys::Ret(0)),
                        Ok(Some(e)) | Err(e) => Err(-errno(&e)),
                    };
                }
                let addr = read_addr(p, a[1], a[2]).ok_or(-EAFNOSUPPORT)?;
                match s.socket.connect(&addr.into()) {
                    Ok(()) => Ok(Sys::Ret(0)),
                    Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => {
                        s.connecting.set(true);
                        Ok(if nonblock { Sys::Ret(-EINPROGRESS) } else { Sys::Block })
                    }
                    Err(e) => Err(-errno(&e)),
                }
            }
            204 | 205 => {
                let addr = if nr == 204 { s.socket.local_addr() } else { s.socket.peer_addr() };
                let addr = addr.map_err(|e| -errno(&e))?.as_socket();
                write_addr(p, addr, a[1], a[2]);
                Ok(Sys::Ret(0))
            }
            206 => {
                let data = p.cpu.mem.read_bytes(a[1], (a[2] as usize).min(MAX_DATAGRAM));
                let to = read_addr(p, a[4], a[5]);
                Ok(match send(s, &data, to)? {
                    Some(n) => Sys::Ret(n as i64),
                    None => Self::would_block(&file, a[3]),
                })
            }
            207 => Ok(match recv(s, a[2] as usize, a[3] & MSG_PEEK != 0)? {
                Some((data, from)) => {
                    p.cpu.mem.write_bytes(a[1], &data);
                    write_addr(p, from, a[4], a[5]);
                    Sys::Ret(data.len() as i64)
                }
                None => Self::would_block(&file, a[3]),
            }),
            208 => Ok(Sys::Ret(0)), // options are tuning hints; the defaults work
            209 => {
                // Only SOL_SOCKET SO_ERROR and SO_TYPE carry information.
                let value = match (a[1], a[2]) {
                    (1, 4) => s.socket.take_error().ok().flatten().map_or(0, |e| errno(&e) as u32),
                    (1, 3) => if s.stream { 1 } else { 2 },
                    _ => 0,
                };
                p.cpu.mem.store_u32(a[3], value);
                p.cpu.mem.store_u32(a[4], 4);
                Ok(Sys::Ret(0))
            }
            210 => {
                let how = match a[1] {
                    0 => std::net::Shutdown::Read,
                    1 => std::net::Shutdown::Write,
                    _ => std::net::Shutdown::Both,
                };
                io(s.socket.shutdown(how))
            }
            211 | 269 => {
                // sendmsg, or sendmmsg (which the DNS resolver uses).
                let count = if nr == 269 { a[2].min(64) } else { 1 };
                let flags = if nr == 269 { a[3] } else { a[2] };
                let mut sent = 0;
                for i in 0..count {
                    let at = a[1] + i * 64;
                    let m = msghdr(p, at);
                    let mut data = Vec::new();
                    for (base, len) in &m.iov {
                        data.extend(p.cpu.mem.read_bytes(*base, (*len as usize).min(MAX_DATAGRAM - data.len())));
                    }
                    let to = read_addr(p, m.name, p.cpu.mem.load_u32(m.name_len) as u64);
                    match send(s, &data, to) {
                        Ok(Some(n)) => {
                            if nr == 211 {
                                return Ok(Sys::Ret(n as i64));
                            }
                            p.cpu.mem.store_u32(at + 56, n as u32);
                            sent += 1;
                        }
                        Ok(None) if sent == 0 => return Ok(Self::would_block(&file, flags)),
                        Err(e) if sent == 0 => return Err(e),
                        _ => break,
                    }
                }
                Ok(Sys::Ret(sent))
            }
            212 | 243 => {
                let count = if nr == 243 { a[2].min(64) } else { 1 };
                let flags = if nr == 243 { a[3] } else { a[2] };
                let mut got = 0;
                for i in 0..count {
                    let at = a[1] + i * 64;
                    let m = msghdr(p, at);
                    let room = m.iov.iter().fold(0u64, |t, v| t.saturating_add(v.1)) as usize;
                    match recv(s, room, flags & MSG_PEEK != 0) {
                        Ok(Some((data, from))) => {
                            let mut done = 0;
                            for (base, len) in &m.iov {
                                let n = (*len as usize).min(data.len() - done);
                                p.cpu.mem.write_bytes(*base, &data[done..done + n]);
                                done += n;
                            }
                            if m.name != 0 {
                                write_addr(p, from, m.name, m.name_len);
                            }
                            p.cpu.mem.store_u64(m.control_len_at, 0);
                            p.cpu.mem.store_u32(m.flags_at, 0);
                            if nr == 212 {
                                return Ok(Sys::Ret(done as i64));
                            }
                            p.cpu.mem.store_u32(at + 56, done as u32);
                            got += 1;
                        }
                        Ok(None) if got == 0 => return Ok(Self::would_block(&file, flags)),
                        Err(e) if got == 0 => return Err(e),
                        _ => break,
                    }
                }
                Ok(Sys::Ret(got))
            }
            _ => Err(-EINVAL),
        }
    }

    pub(super) fn sys_socket(&mut self, p: &mut Proc, nr: u64, a: [u64; 6]) -> Sys {
        self.socket_call(p, nr, a).unwrap_or_else(Sys::Ret)
    }
}
