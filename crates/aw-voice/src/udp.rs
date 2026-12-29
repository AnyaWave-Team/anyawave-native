use socket2::{Domain, Protocol, Socket, Type};
use std::net::{SocketAddr, UdpSocket};

pub fn bind() -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_send_buffer_size(1 << 20)?;
    s.set_nonblocking(false)?;
    // DSCP EF (46<<2) for voice
    s.set_tos(0xB8).ok();
    s.bind(&"0.0.0.0:0".parse::<SocketAddr>().unwrap().into())?;
    Ok(s.into())
}

/// Nothing is ever read from a voice connection once it stands, but Discord sends what the others in the room say (and
/// reports) all the same. It would fill up the receive buffer (200 KB a room) and stay there, so the kernel is told to throw
/// all of it away on arrival.
pub fn stop_listening(sock: &UdpSocket) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // BPF_RET | BPF_K with 0: keep nothing of any packet
        let mut nothing = libc::sock_filter { code: 0x06, jt: 0, jf: 0, k: 0 };
        let prog = libc::sock_fprog { len: 1, filter: &mut nothing };
        // SAFETY: the kernel copies the one instruction that `prog` points to before the call returns
        let r = unsafe { libc::setsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, libc::SO_ATTACH_FILTER, (&raw const prog).cast(), size_of::<libc::sock_fprog>() as libc::socklen_t) };
        if r != 0 { tracing::debug!("udp: incoming packets cannot be filtered here ({}), a small buffer has to do", std::io::Error::last_os_error()); }
    }
    // for systems without the filter; the kernel rounds it up to its minimum
    let _ = socket2::SockRef::from(sock).set_recv_buffer_size(4096);
    // what came before that
    if sock.set_nonblocking(true).is_ok() {
        let mut b = [0u8; 16];
        for _ in 0..10_000 { if sock.recv(&mut b).is_err() { break; } }
    }
}

/// Benchmark receiver socket on 127.0.0.1 with a big receive buffer and a short read timeout (so it can stop).
pub fn bind_loopback_rx(rcvbuf: usize) -> std::io::Result<(UdpSocket, SocketAddr)> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = s.set_recv_buffer_size(rcvbuf);   // the kernel may cap it (net.core.rmem_max); that is fine
    s.bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())?;
    let sock: UdpSocket = s.into();
    sock.set_read_timeout(Some(std::time::Duration::from_millis(100)))?;
    let addr = sock.local_addr()?;
    Ok((sock, addr))
}

/// Benchmark sender socket: bound to 127.0.0.1, `connect`ed to one receiver (the same call a voice connection makes).
pub fn bind_loopback_tx(to: SocketAddr) -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = s.set_send_buffer_size(1 << 20);
    s.bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())?;
    s.connect(&to.into())?;
    Ok(s.into())
}

/// Two packets that are ready at the same time. They leave as the two datagrams they are, but in one call, and go through the
/// kernel as one until the network card: that is half the work. `first` is only good for `clear` afterwards.
pub fn send_two(sock: &UdpSocket, first: &mut Vec<u8>, second: &[u8]) {
    #[cfg(target_os = "linux")]
    {
        let one = first.len();
        // the kernel cuts after every `one` bytes: only the last piece may be shorter
        if second.len() <= one && !second.is_empty() && together::works(sock) {
            first.extend_from_slice(second);
            if together::send(sock, first, one as u16).is_ok() { return; }
            first.truncate(one);
        }
    }
    let _ = sock.send(first);
    let _ = sock.send(second);
}

#[cfg(target_os = "linux")]
mod together {
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
    /// 0 = not asked yet, 1 = yes, 2 = no
    static WORKS: AtomicU8 = AtomicU8::new(0);

    /// A kernel before 4.18 does not refuse the request, it sends both as ONE datagram: so it is asked first.
    pub fn works(sock: &UdpSocket) -> bool {
        match WORKS.load(Relaxed) {
            0 => {
                let (mut v, mut len) = (0i32, std::mem::size_of::<i32>() as libc::socklen_t);
                // SAFETY: `v` and `len` are what the call may write to
                let ok = unsafe { libc::getsockopt(sock.as_raw_fd(), libc::SOL_UDP, libc::UDP_SEGMENT, &mut v as *mut i32 as *mut libc::c_void, &mut len) } == 0;
                WORKS.store(if ok { 1 } else { 2 }, Relaxed);
                tracing::debug!("udp: two packets in one call: {}", if ok { "yes" } else { "not on this kernel" });
                ok
            }
            w => w == 1,
        }
    }

    /// `all` as datagrams of `each` bytes, the last one may be shorter
    pub fn send(sock: &UdpSocket, all: &[u8], each: u16) -> std::io::Result<()> {
        #[repr(align(8))]
        struct Room([u8; 32]);
        let mut room = Room([0; 32]);
        let mut iov = libc::iovec { iov_base: all.as_ptr() as *mut libc::c_void, iov_len: all.len() };
        // SAFETY: the message points to `all`, `iov` and `room`, which live until the call is over; one header with 2 bytes
        // needs 24 of the 32 bytes at most
        let sent = unsafe {
            let mut m: libc::msghdr = std::mem::zeroed();
            m.msg_iov = &mut iov;
            m.msg_iovlen = 1;
            m.msg_control = room.0.as_mut_ptr() as *mut libc::c_void;
            m.msg_controllen = libc::CMSG_SPACE(2) as _;
            debug_assert!(m.msg_controllen as usize <= room.0.len());
            let c = libc::CMSG_FIRSTHDR(&m);
            (*c).cmsg_level = libc::SOL_UDP;
            (*c).cmsg_type = libc::UDP_SEGMENT;
            (*c).cmsg_len = libc::CMSG_LEN(2) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(c) as *mut u16, each);
            libc::sendmsg(sock.as_raw_fd(), &m, 0)
        };
        if sent >= 0 { return Ok(()); }
        let e = std::io::Error::last_os_error();
        // this network card or route cannot do it: not tried again. Anything else may be over the next time
        if matches!(e.raw_os_error(), Some(libc::EIO | libc::EINVAL | libc::ENOPROTOOPT | libc::EOPNOTSUPP)) {
            WORKS.store(2, Relaxed);
            tracing::debug!("udp: two packets in one call do not work here ({e}), they are sent one by one");
        }
        Err(e)
    }
}

/// IP discovery: 74-byte packet {type=1,len=70,ssrc,...}; reply carries our public ip:port.
pub fn discover(sock: &UdpSocket, to: SocketAddr, ssrc: u32) -> std::io::Result<(String, u16)> {
    let mut p = [0u8; 74];
    p[0..2].copy_from_slice(&1u16.to_be_bytes());
    p[2..4].copy_from_slice(&70u16.to_be_bytes());
    p[4..8].copy_from_slice(&ssrc.to_be_bytes());
    let mut last = std::io::Error::new(std::io::ErrorKind::TimedOut, "no ip discovery reply");
    for _ in 0..3 {
        sock.send_to(&p, to)?;
        // a few stray datagrams may arrive before the real reply
        for _ in 0..8 {
            let mut r = [0u8; 74];
            match sock.recv_from(&mut r) {
                Ok((n, from)) if from == to => if let Some(found) = parse_reply(&r[..n], ssrc) { return Ok(found) },
                Ok(_) => {}
                Err(e) => { last = e; break; }
            }
        }
    }
    Err(last)
}

fn parse_reply(r: &[u8], ssrc: u32) -> Option<(String, u16)> {
    if r.len() != 74 || r[0..2] != 2u16.to_be_bytes() || r[2..4] != 70u16.to_be_bytes() || r[4..8] != ssrc.to_be_bytes() { return None; }
    let end = r[8..72].iter().position(|&b| b == 0).unwrap_or(64);
    let ip = std::str::from_utf8(&r[8..8 + end]).ok()?;
    ip.parse::<std::net::IpAddr>().ok()?;
    Some((ip.to_string(), u16::from_be_bytes([r[72], r[73]])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_packets_arrive_as_two() {
        let (rx, to) = bind_loopback_rx(1 << 20).unwrap();
        let tx = bind_loopback_tx(to).unwrap();
        // the same length, the second shorter, the second longer, a very long one
        for (a, b) in [(532, 532), (532, 40), (40, 532), (1400, 1400), (60_000, 60_000)] {
            let (one, two) = (vec![1u8; a], vec![2u8; b]);
            send_two(&tx, &mut one.clone(), &two);
            let mut buf = vec![0u8; 65_536];
            for want in [&one, &two] { let n = rx.recv(&mut buf).unwrap(); assert!(buf[..n] == want[..], "{a} + {b}: {n} bytes, first {}", buf[0]); }
            assert!(rx.recv(&mut buf).is_err(), "{a} + {b}: nothing else");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn what_the_room_says_does_not_pile_up() {
        let (other, there) = bind_loopback_rx(1 << 20).unwrap();
        let sock = bind_loopback_tx(there).unwrap();
        let here = sock.local_addr().unwrap();
        let waiting = || { let mut n: libc::c_int = 0; assert_eq!(unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&sock), libc::FIONREAD, &mut n) }, 0); n };
        other.send_to(&[7; 300], here).unwrap();
        assert_eq!(waiting(), 300);
        stop_listening(&sock);
        for _ in 0..500 { other.send_to(&[7; 300], here).unwrap(); }
        assert_eq!((waiting(), sock.recv(&mut [0; 300]).map_err(|e| e.kind()).err()), (0, Some(std::io::ErrorKind::WouldBlock)));
        // it can still talk
        sock.send(b"hello").unwrap();
        let mut b = [0u8; 16];
        assert_eq!(other.recv(&mut b).unwrap(), 5);
    }

    #[test]
    fn only_a_matching_reply_is_accepted() {
        let mut r = [0u8; 74];
        r[1] = 2; r[3] = 70; r[7] = 9; r[8..15].copy_from_slice(b"1.2.3.4"); r[73] = 80;
        assert_eq!(parse_reply(&r, 9), Some(("1.2.3.4".into(), 80)));
        assert_eq!(parse_reply(&r, 8), None);
        r[1] = 1;
        assert_eq!(parse_reply(&r, 9), None);
    }
}
