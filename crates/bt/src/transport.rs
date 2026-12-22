//! Packet transport for AAP: a kernel L2CAP socket, or anything else that yields a SEQPACKET fd.
use futures_util::future::BoxFuture;
use std::{
    io,
    mem::size_of,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};
use tokio::io::{Interest, unix::AsyncFd};

/// AirPods leave out sensor services whose descriptor does not fit the peer's MTU. Heart rate is
/// 921 bytes and the kernel default is 672, so this has to be set before connecting.
pub const RECEIVE_MTU: u16 = 2048;
const AAP_PSM: u16 = 0x1001;

pub trait Transport: Send + Sync + 'static {
    /// `adapter` is the local adapter's address. Dropping the future aborts the attempt.
    fn connect<'a>(&'a self, adapter: &'a str, addr: &'a str) -> BoxFuture<'a, io::Result<SeqPacket>>;
}

/// A connected, non-blocking SOCK_SEQPACKET socket: one read or write is one packet.
pub struct SeqPacket(AsyncFd<OwnedFd>);

impl SeqPacket {
    /// Needs a tokio runtime.
    pub fn new(fd: OwnedFd) -> io::Result<Self> {
        // SAFETY: plain fcntl on a descriptor we own.
        unsafe {
            let flags = check(libc::fcntl(fd.as_raw_fd(), libc::F_GETFL))?;
            check(libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK))?;
        }
        // SAFETY: `OwnedFd` always returns the same open descriptor until it is dropped.
        Ok(Self(unsafe { AsyncFd::register(fd) }?))
    }

    /// Cancel safe. A closed connection is an `UnexpectedEof` error.
    pub async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self
            .0
            .async_io(Interest::READABLE, |fd| {
                // SAFETY: the pointer and length describe `buf`.
                check_len(unsafe {
                    libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0)
                })
            })
            .await?;
        if n == 0 { Err(io::ErrorKind::UnexpectedEof.into()) } else { Ok(n) }
    }

    pub async fn send(&self, packet: &[u8]) -> io::Result<()> {
        self.0
            .async_io(Interest::WRITABLE, |fd| {
                // SAFETY: the pointer and length describe `packet`.
                check_len(unsafe {
                    libc::send(fd.as_raw_fd(), packet.as_ptr().cast(), packet.len(), libc::MSG_NOSIGNAL)
                })
            })
            .await
            .map(drop)
    }
}

fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

fn check_len(r: libc::ssize_t) -> io::Result<usize> {
    usize::try_from(r).map_err(|_| io::Error::last_os_error())
}

/// The real thing: BR/EDR L2CAP, PSM 0x1001.
pub struct L2cap;

// From <bluetooth/bluetooth.h> and <bluetooth/l2cap.h>; libc does not have these.
const BTPROTO_L2CAP: libc::c_int = 0;
const SOL_L2CAP: libc::c_int = 6;
const L2CAP_OPTIONS: libc::c_int = 1;

#[repr(C)]
#[derive(Default)]
struct L2capOptions {
    omtu: u16,
    imtu: u16,
    flush_to: u16,
    mode: u8,
    fcs: u8,
    max_tx: u8,
    txwin_size: u16,
}

#[repr(C)]
struct SockaddrL2 {
    family: libc::sa_family_t,
    psm: u16,
    bdaddr: [u8; 6],
    cid: u16,
    bdaddr_type: u8,
}

impl SockaddrL2 {
    fn new(addr: &str, psm: u16) -> io::Result<Self> {
        let bdaddr = parse_bdaddr(addr)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad Bluetooth address"))?;
        let family = libc::AF_BLUETOOTH as libc::sa_family_t;
        Ok(Self { family, psm: psm.to_le(), bdaddr, cid: 0, bdaddr_type: 0 })
    }
    fn as_ptr(&self) -> *const libc::sockaddr {
        (self as *const Self).cast()
    }
    const LEN: libc::socklen_t = size_of::<Self>() as libc::socklen_t;
}

/// Kernel order: least significant byte first.
fn parse_bdaddr(addr: &str) -> Option<[u8; 6]> {
    let mut out = [0; 6];
    let mut parts = addr.split(':');
    for byte in out.iter_mut().rev() {
        let part = parts.next().filter(|p| p.len() == 2)?;
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    parts.next().is_none().then_some(out)
}

fn options(fd: &OwnedFd) -> io::Result<L2capOptions> {
    let mut options = L2capOptions::default();
    let mut len = size_of::<L2capOptions>() as libc::socklen_t;
    // SAFETY: `len` is the size of the buffer the pointer refers to.
    check(unsafe {
        libc::getsockopt(fd.as_raw_fd(), SOL_L2CAP, L2CAP_OPTIONS, (&raw mut options).cast(), &mut len)
    })?;
    Ok(options)
}

fn open_socket() -> io::Result<OwnedFd> {
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: a fresh descriptor that nobody else owns.
    let fd = unsafe {
        OwnedFd::from_raw_fd(check(libc::socket(libc::AF_BLUETOOTH, kind, BTPROTO_L2CAP))?)
    };
    let mut options = options(&fd)?;
    options.imtu = RECEIVE_MTU;
    // SAFETY: pointer and length describe `options`.
    check(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            SOL_L2CAP,
            L2CAP_OPTIONS,
            (&raw const options).cast(),
            size_of::<L2capOptions>() as libc::socklen_t,
        )
    })?;
    Ok(fd)
}

impl Transport for L2cap {
    fn connect<'a>(&'a self, adapter: &'a str, addr: &'a str) -> BoxFuture<'a, io::Result<SeqPacket>> {
        Box::pin(async move {
            let fd = open_socket()?;
            let local = SockaddrL2::new(adapter, 0)?;
            let peer = SockaddrL2::new(addr, AAP_PSM)?;
            // SAFETY: both addresses outlive the calls and carry their own length.
            unsafe {
                check(libc::bind(fd.as_raw_fd(), local.as_ptr(), SockaddrL2::LEN))?;
                if libc::connect(fd.as_raw_fd(), peer.as_ptr(), SockaddrL2::LEN) < 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(libc::EINPROGRESS) {
                        return Err(e);
                    }
                }
            }
            // Registered after connect(): an unconnected Bluetooth socket polls as writable.
            let socket = SeqPacket::new(fd)?;
            drop(socket.0.writable().await?);
            match socket_error(socket.0.get_ref())? {
                0 => Ok(socket),
                e => Err(io::Error::from_raw_os_error(e)),
            }
        })
    }
}

fn socket_error(fd: &OwnedFd) -> io::Result<libc::c_int> {
    let mut error: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `len` is the size of `error`.
    check(unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&raw mut error).cast(),
            &mut len,
        )
    })?;
    Ok(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bdaddr_is_reversed_and_validated() {
        assert_eq!(parse_bdaddr("01:23:45:67:89:AB"), Some([0xAB, 0x89, 0x67, 0x45, 0x23, 0x01]));
        for bad in ["", "01:23:45:67:89", "01:23:45:67:89:AB:CD", "01:23:45:67:89:XY", "1:23:45:67:89:AB"] {
            assert_eq!(parse_bdaddr(bad), None, "{bad}");
        }
    }

    #[test]
    fn layouts_match_the_kernel() {
        assert_eq!(size_of::<L2capOptions>(), 12);
        assert_eq!(size_of::<SockaddrL2>(), 14);
    }

    /// Only creates a socket and reads the option back; nothing goes on the air.
    #[test]
    fn mtu_is_set_before_connecting() {
        match open_socket() {
            Ok(fd) => assert_eq!(options(&fd).unwrap().imtu, RECEIVE_MTU),
            Err(e) => eprintln!("skipped, no Bluetooth sockets here: {e}"),
        }
    }
}
