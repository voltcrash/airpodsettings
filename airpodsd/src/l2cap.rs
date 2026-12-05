//! The AAP channel: a Bluetooth L2CAP SEQPACKET socket on PSM 0x1001.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

const AF_BLUETOOTH: libc::c_int = 31;
const BTPROTO_L2CAP: libc::c_int = 0;

/// `struct sockaddr_l2` from BlueZ's `l2cap.h`.
#[repr(C)]
struct SockaddrL2 {
    l2_family: libc::sa_family_t,
    l2_psm: u16,
    l2_bdaddr: [u8; 6],
    l2_cid: u16,
    l2_bdaddr_type: u8,
}

/// "74:77:86:2D:57:28" -> BlueZ's little-endian bdaddr_t.
pub fn parse_bdaddr(address: &str) -> io::Result<[u8; 6]> {
    let bad = || io::Error::new(io::ErrorKind::InvalidInput, "bad bluetooth address");
    let parts: Vec<&str> = address.split(':').collect();
    if parts.len() != 6 {
        return Err(bad());
    }
    let mut out = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty() || p.len() > 2 {
            return Err(bad());
        }
        out[5 - i] = u8::from_str_radix(p, 16).map_err(|_| bad())?;
    }
    Ok(out)
}

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

/// Wait for `events` on `fd`, up to `timeout`.
fn wait(fd: RawFd, events: libc::c_short, timeout: Duration) -> io::Result<()> {
    let mut pfd = libc::pollfd { fd, events, revents: 0 };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    loop {
        match unsafe { libc::poll(&mut pfd, 1, ms) } {
            0 => return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out")),
            n if n > 0 => return Ok(()),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

/// A connected packet socket. Non-blocking once `Aap::connect` returns.
pub struct Aap {
    fd: OwnedFd,
}

impl Aap {
    /// Wrap an existing packet socket (tests use a Unix SEQPACKET pair).
    #[cfg(test)]
    pub fn from_fd(fd: OwnedFd) -> Aap {
        Aap { fd }
    }

    /// Connect to `address` on `psm`, giving up after `timeout` like Python's
    /// `settimeout` + `connect`.
    pub fn connect(address: &str, psm: u16, timeout: Duration) -> io::Result<Aap> {
        let bdaddr = parse_bdaddr(address)?;
        let raw = cvt(unsafe {
            libc::socket(AF_BLUETOOTH, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, BTPROTO_L2CAP)
        })?;
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let addr = SockaddrL2 {
            l2_family: AF_BLUETOOTH as libc::sa_family_t,
            l2_psm: psm.to_le(),
            l2_bdaddr: bdaddr,
            l2_cid: 0,
            l2_bdaddr_type: 0, // BDADDR_BREDR
        };
        let r = unsafe {
            libc::connect(
                raw,
                &addr as *const SockaddrL2 as *const libc::sockaddr,
                std::mem::size_of::<SockaddrL2>() as libc::socklen_t,
            )
        };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINPROGRESS) {
                return Err(e);
            }
            wait(raw, libc::POLLOUT, timeout)?;
            let mut err: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            cvt(unsafe {
                libc::getsockopt(
                    raw,
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    &mut err as *mut libc::c_int as *mut libc::c_void,
                    &mut len,
                )
            })?;
            if err != 0 {
                return Err(io::Error::from_raw_os_error(err));
            }
        }
        Ok(Aap { fd })
    }

    /// Send one packet, waiting up to `timeout` for room (the handshake).
    pub fn send_wait(&self, data: &[u8], timeout: Duration) -> io::Result<()> {
        loop {
            match self.send(data) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait(self.as_raw_fd(), libc::POLLOUT, timeout)?,
                r => return r,
            }
        }
    }

    /// Send one packet without blocking.
    pub fn send(&self, data: &[u8]) -> io::Result<()> {
        let n = unsafe {
            libc::send(self.as_raw_fd(), data.as_ptr() as *const libc::c_void, data.len(), libc::MSG_NOSIGNAL)
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Receive one packet without blocking. Ok(0) means the peer closed.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe {
            libc::recv(self.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), libc::MSG_DONTWAIT)
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }
}

impl AsRawFd for Aap {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

#[cfg(test)]
pub fn seqpacket_pair() -> (Aap, OwnedFd) {
    let mut fds = [0; 2];
    let r = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) };
    assert_eq!(r, 0);
    unsafe { (Aap::from_fd(OwnedFd::from_raw_fd(fds[0])), OwnedFd::from_raw_fd(fds[1])) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sockaddr_matches_bluez_layout() {
        assert_eq!(std::mem::size_of::<SockaddrL2>(), 14);
    }

    #[test]
    fn bdaddr_is_reversed() {
        assert_eq!(parse_bdaddr("74:77:86:2D:57:28").unwrap(), [0x28, 0x57, 0x2d, 0x86, 0x77, 0x74]);
        assert!(parse_bdaddr("74:77:86:2D:57").is_err());
        assert!(parse_bdaddr("74:77:86:2D:57:ZZ").is_err());
        assert!(parse_bdaddr("74:77:86:2D:57:280").is_err());
    }

    #[test]
    fn packets_keep_their_boundaries() {
        let (a, b) = seqpacket_pair();
        a.send_wait(b"\x04\x00\x04\x00", Duration::from_secs(1)).unwrap();
        a.send(b"\x09\x00").unwrap();
        let mut buf = [0u8; 16];
        let n = unsafe { libc::recv(b.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, 16, 0) };
        assert_eq!(&buf[..n as usize], b"\x04\x00\x04\x00");
        let n = unsafe { libc::recv(b.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, 16, 0) };
        assert_eq!(&buf[..n as usize], b"\x09\x00");
        assert_eq!(a.recv(&mut buf).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(b);
        assert_eq!(a.recv(&mut buf).unwrap(), 0);
    }
}
