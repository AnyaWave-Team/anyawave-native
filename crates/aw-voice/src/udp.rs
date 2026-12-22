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
    fn only_a_matching_reply_is_accepted() {
        let mut r = [0u8; 74];
        r[1] = 2; r[3] = 70; r[7] = 9; r[8..15].copy_from_slice(b"1.2.3.4"); r[73] = 80;
        assert_eq!(parse_reply(&r, 9), Some(("1.2.3.4".into(), 80)));
        assert_eq!(parse_reply(&r, 8), None);
        r[1] = 1;
        assert_eq!(parse_reply(&r, 9), None);
    }
}
