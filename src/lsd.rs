//! Local peer discovery (BEP 14): torrents are announced by multicast to the local network, and whoever announces
//! one of ours there is dialed. Private torrents take no part.
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 192, 152, 143);
const PORT: u16 = 6771;
/// Info hashes put in one datagram (they stay under a network frame), and read from one.
pub(crate) const MAX_HASHES: usize = 20;

#[derive(Debug, Clone)]
pub struct LsdConfig {
    /// Where to receive. The standard port, on every interface.
    pub listen: SocketAddr,
    /// Where to announce: the standard multicast group.
    pub send_to: SocketAddr,
    /// How often each torrent is announced.
    pub interval: Duration,
}
impl Default for LsdConfig {
    fn default() -> Self {
        LsdConfig {
            listen: (Ipv4Addr::UNSPECIFIED, PORT).into(),
            send_to: (GROUP, PORT).into(),
            interval: Duration::from_secs(5 * 60),
        }
    }
}

/// A socket receiving on `cfg.listen`, in the group when `cfg.send_to` is one. The port is shared with other
/// clients on this machine where the system allows it.
pub(crate) fn open(cfg: &LsdConfig) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::for_address(cfg.listen), Type::DGRAM, Some(Protocol::UDP))?;
    let group = match cfg.send_to.ip() {
        IpAddr::V4(g) if g.is_multicast() => Some(g),
        _ => None,
    };
    if group.is_some() {
        s.set_reuse_address(true)?;
    }
    s.bind(&cfg.listen.into())?;
    if let Some(g) = group {
        s.join_multicast_v4(&g, &Ipv4Addr::UNSPECIFIED)?;
        s.set_multicast_loop_v4(true)?; // two clients on one machine should find each other
        s.set_multicast_ttl_v4(1)?; // the local network and no further
    }
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s.into())
}

pub(crate) fn announcement(to: SocketAddr, port: u16, hashes: &[[u8; 20]], cookie: &str) -> Vec<u8> {
    let mut m = format!("BT-SEARCH * HTTP/1.1\r\nHost: {to}\r\nPort: {port}\r\n");
    for h in hashes {
        m.push_str("Infohash: ");
        h.iter().for_each(|b| m.push_str(&format!("{b:02x}")));
        m.push_str("\r\n");
    }
    m.push_str(&format!("cookie: {cookie}\r\n\r\n\r\n"));
    m.into_bytes()
}

#[derive(Debug, PartialEq, Eq)]
pub struct Announcement {
    pub port: u16,
    pub hashes: Vec<[u8; 20]>,
    pub cookie: Option<String>,
}

fn hash(s: &str) -> Option<[u8; 20]> {
    if s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0; 20];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// Read an announcement; `None` for anything else.
pub fn parse(data: &[u8]) -> Option<Announcement> {
    let text = std::str::from_utf8(data).ok()?;
    let mut lines = text.split("\r\n");
    if !lines.next()?.starts_with("BT-SEARCH * HTTP/") {
        return None;
    }
    let mut a = Announcement { port: 0, hashes: Vec::new(), cookie: None };
    for line in lines {
        let Some((key, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        if key.eq_ignore_ascii_case("port") {
            a.port = value.parse().ok()?;
        } else if key.eq_ignore_ascii_case("infohash") && a.hashes.len() < MAX_HASHES {
            a.hashes.extend(hash(value));
        } else if key.eq_ignore_ascii_case("cookie") {
            a.cookie = Some(value.to_string());
        }
    }
    (a.port != 0 && !a.hashes.is_empty()).then_some(a)
}

/// Is this sender on our own network? Anything else has no business announcing there.
pub(crate) fn is_local(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => a.is_private() || a.is_loopback() || a.is_link_local(),
        IpAddr::V6(a) => a.is_loopback() || a.is_unicast_link_local() || a.is_unique_local(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_we_send_is_what_we_read() {
        let m = announcement("239.192.152.143:6771".parse().unwrap(), 6881, &[[0xab; 20], [1; 20]], "me");
        let a = parse(&m).unwrap();
        assert_eq!((a.port, a.cookie.as_deref()), (6881, Some("me")));
        assert_eq!(a.hashes, [[0xab; 20], [1; 20]]);
        assert!(parse(b"BT-SEARCH * HTTP/1.1\r\nPort: 0\r\n\r\n").is_none());
        assert!(parse(b"BT-SEARCH * HTTP/1.1\r\nPort: 1\r\nInfohash: zz\r\n\r\n").is_none());
        assert!(parse(b"GET / HTTP/1.1\r\n\r\n").is_none());
        assert!(!is_local("8.8.8.8".parse().unwrap()) && is_local("192.168.0.9".parse().unwrap()));
    }
}
