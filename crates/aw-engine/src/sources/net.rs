//! Outbound network guard (SSRF). The filter sits in the DNS resolver, so it covers the first URL,
//! every redirect and every HLS segment, and the address that is checked is the one connected to.
//! AW_ALLOW_PRIVATE=1 turns it off (only for a trusted LAN media server).
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};

fn public_v4(a: Ipv4Addr) -> bool {
    let [x, y, z, _] = a.octets();
    !(a.is_private() || a.is_loopback() || a.is_link_local() || a.is_multicast() || a.is_broadcast() || a.is_documentation()
        || x == 0 || x >= 240 || (x == 100 && (64..128).contains(&y)) || (x == 192 && y == 0 && z == 0) || (x == 198 && (y == 18 || y == 19)))
}

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => public_v4(a),
        IpAddr::V6(a) => {
            let s = a.segments();
            let tail = |i: usize| Ipv4Addr::new((s[i] >> 8) as u8, s[i] as u8, (s[i + 1] >> 8) as u8, s[i + 1] as u8);
            if let Some(v4) = a.to_ipv4_mapped() { return public_v4(v4); }
            if s[0] == 0x0064 && s[1] == 0xff9b { return public_v4(tail(6)); }   // NAT64
            if s[0] == 0x2002 { return public_v4(tail(1)); }                     // 6to4
            (s[0] & 0xe000) == 0x2000 && !(s[0] == 0x2001 && (s[1] == 0x0db8 || s[1] == 0))   // global unicast only
        }
    }
}

/// YouTube often refuses the IPv6 addresses of hosting companies (HTTP 403 after some seconds) and answers the IPv4
/// address of the same server, so IPv4 is tried first there. IPv6 stays as the second choice. The addresses of the audio
/// (googlevideo.com) are only good for the IP address that asked for them, so yt-dlp and this have to go the same way.
fn wants_v4_first(netloc: &str) -> bool {
    let host = netloc.rsplit_once(':').map_or(netloc, |(h, _)| h).to_ascii_lowercase();
    ["youtube.com", "googlevideo.com"].iter().any(|d| host == *d || host.strip_suffix(d).is_some_and(|h| h.ends_with('.')))
}

/// Is there a way out over IPv4? Only looks at the routes, nothing is sent.
pub fn has_ipv4() -> bool {
    std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| s.connect("192.0.2.1:9")).is_ok()
}

pub fn resolve(netloc: &str) -> io::Result<Vec<SocketAddr>> {
    let mut all: Vec<SocketAddr> = netloc.to_socket_addrs()?.collect();
    if std::env::var("AW_ALLOW_PRIVATE").map(|v| v != "1").unwrap_or(true) {
        // unit tests run their fake servers on 127.0.0.1
        all.retain(|a| is_public(a.ip()) || (cfg!(test) && a.ip().is_loopback()));
    }
    if wants_v4_first(netloc) { all.sort_by_key(SocketAddr::is_ipv6); }
    if all.is_empty() { return Err(io::Error::new(io::ErrorKind::PermissionDenied, "address is private or reserved")); }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_youtube_is_asked_over_ipv4_first() {
        for h in ["music.youtube.com:443", "www.YouTube.com:443", "youtube.com:443", "rr3---sn-abc.googlevideo.com:443"] { assert!(wants_v4_first(h), "{h}"); }
        for h in ["notyoutube.com:443", "notgooglevideo.com:443", "youtube.com.example.org:443", "api-v2.soundcloud.com:443"] { assert!(!wants_v4_first(h), "{h}"); }
    }

    #[test]
    fn blocks_internal_addresses() {
        for a in ["127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.169.254", "100.64.0.1", "0.0.0.0",
                  "::1", "fe80::1", "fd00::1", "::ffff:127.0.0.1", "64:ff9b::a00:1", "2002:7f00:1::"] {
            assert!(!is_public(a.parse().unwrap()), "{a}");
        }
        for a in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] { assert!(is_public(a.parse().unwrap()), "{a}"); }
    }
}
