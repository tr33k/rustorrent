//! UPnP port mapping: ask the home router to forward our ports, so peers on the internet can
//! connect to us.
//!
//! The router is found by multicast (SSDP), described by an XML file, and told what to do with
//! SOAP over HTTP: the small slice of each that this needs. Everything the network says is
//! untrusted: we only talk to a device on a private address, and only at the address it answered
//! from, so a forged reply cannot send our requests elsewhere.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::{timeout, Instant};

/// The largest answer we will read from a router.
const MAX_REPLY: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpnpConfig {
    /// Where the search is sent: the SSDP multicast group.
    pub ssdp: SocketAddr,
    /// How long to wait for a router to answer.
    pub search_timeout: Duration,
    /// Limit on each request to the router.
    pub request_timeout: Duration,
    /// How long a mapping lasts if we vanish without removing it; renewed at half this.
    pub lease: Duration,
    /// How long to wait after a failure before trying again.
    pub retry: Duration,
}

impl Default for UpnpConfig {
    fn default() -> Self {
        UpnpConfig {
            ssdp: SocketAddr::from(([239, 255, 255, 250], 1900)),
            search_timeout: Duration::from_secs(3),
            request_timeout: Duration::from_secs(2),
            lease: Duration::from_secs(3600),
            retry: Duration::from_secs(300),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Tcp,
    Udp,
}
impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Protocol::Tcp => "TCP",
            Protocol::Udp => "UDP",
        }
    }
}

#[derive(Debug)]
pub enum UpnpError {
    /// Nothing that can map ports answered.
    NoGateway,
    Io(io::Error),
    /// The router's answer made no sense.
    Bad(&'static str),
    /// The router refused: its UPnP error code and description.
    Refused(u16, String),
}
impl std::fmt::Display for UpnpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpnpError::NoGateway => write!(f, "no router answered (UPnP may be switched off in its settings)"),
            UpnpError::Io(e) => write!(f, "i/o: {e}"),
            UpnpError::Bad(what) => write!(f, "unusable reply from the router: {what}"),
            UpnpError::Refused(718, _) => {
                write!(f, "the port is already forwarded to another device; pick another port")
            }
            UpnpError::Refused(606, _) => write!(f, "the router does not allow this device to forward ports"),
            UpnpError::Refused(code, text) => write!(f, "the router refused (error {code} {text})"),
        }
    }
}
impl std::error::Error for UpnpError {}
impl From<io::Error> for UpnpError {
    fn from(e: io::Error) -> Self {
        UpnpError::Io(e)
    }
}

/// The addresses a home router can have. Anything else is not somebody we should be configuring.
fn is_local(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local() || ip.is_loopback()
}

/// Left to itself the system may send multicast out of a virtual adapter (a VPN, a hypervisor, Wi-Fi
/// Direct) where no router is, so send it from the address that holds the default route.
async fn search_socket(to: SocketAddr) -> io::Result<UdpSocket> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    if !to.ip().is_multicast() {
        return Ok(sock);
    }
    // connecting sends nothing: it only asks which of our addresses faces the internet
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    let out = probe.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).await.and_then(|()| probe.local_addr());
    let std = sock.into_std()?;
    if let Ok(IpAddr::V4(ip)) = out.map(|a| a.ip()) {
        socket2::SockRef::from(&std).set_multicast_if_v4(&ip)?;
    }
    UdpSocket::from_std(std)
}

/// `http://a.b.c.d[:port]/path` only: no names, so nothing is ever resolved.
fn parse_url(url: &str) -> Option<(SocketAddr, String)> {
    let rest = url.trim().strip_prefix("http://")?;
    let (host, path) = rest.find('/').map_or((rest, "/"), |i| rest.split_at(i));
    let addr = host.parse::<SocketAddr>().ok().or_else(|| Some(SocketAddr::new(host.parse().ok()?, 80)))?;
    path.chars().all(|c| c.is_ascii_graphic()).then(|| (addr, path.to_string()))
}

/// The text of the first `<name>...</name>`.
fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let start = xml.find(&format!("<{name}>"))? + name.len() + 2;
    let end = xml[start..].find(&format!("</{name}>"))?;
    Some(xml[start..start + end].trim())
}

/// The connection service in a device description: its type and control address.
fn find_service(xml: &str) -> Option<(&str, &str)> {
    xml.split("<service>").skip(1).find_map(|block| {
        let kind = tag(block, "serviceType")?;
        let wanted = kind.contains(":service:WANIPConnection:") || kind.contains(":service:WANPPPConnection:");
        // the type is copied into request headers
        (wanted && kind.chars().all(|c| c.is_ascii_graphic())).then_some((kind, tag(block, "controlURL")?))
    })
}

fn dechunk(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = body.windows(2).position(|w| w == b"\r\n")?;
        let size = std::str::from_utf8(&body[..line]).ok()?.split(';').next()?.trim();
        let size = usize::from_str_radix(size, 16).ok()?;
        if size == 0 {
            return Some(out);
        }
        body = body.get(line + 2..)?;
        out.extend_from_slice(body.get(..size)?);
        body = body.get(size + 2..)?;
    }
}

/// `(status, body)` once the reply is complete, `None` while it is not.
fn parse_reply(raw: &[u8], closed: bool) -> Option<(u16, Vec<u8>)> {
    let head_end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..head_end]).ok()?.to_ascii_lowercase();
    let status = head.split_whitespace().nth(1)?.parse().ok()?;
    let body = &raw[head_end + 4..];
    let header = |name: &str| head.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':').map(str::trim));
    if header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        return dechunk(body).map(|b| (status, b));
    }
    match header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        Some(n) => body.get(..n).map(|b| (status, b.to_vec())),
        None => closed.then(|| (status, body.to_vec())),
    }
}

async fn http(addr: SocketAddr, request: &[u8], limit: Duration) -> Result<(u16, String), UpnpError> {
    let exchange = async {
        let mut s = TcpStream::connect(addr).await?;
        s.write_all(request).await?;
        let mut raw = Vec::new();
        loop {
            let n = s.read_buf(&mut raw).await?;
            if let Some((status, body)) = parse_reply(&raw, n == 0) {
                return Ok((status, String::from_utf8_lossy(&body).into_owned()));
            }
            if n == 0 || raw.len() > MAX_REPLY {
                return Err(UpnpError::Bad("truncated or oversized"));
            }
        }
    };
    timeout(limit, exchange).await.map_err(|_| UpnpError::Io(io::ErrorKind::TimedOut.into()))?
}

/// A router that can map ports.
#[derive(Debug, Clone)]
pub struct Gateway {
    addr: SocketAddr,
    path: String,
    service: String,
    /// Our address as the router sees it: where it must forward to.
    local: IpAddr,
    limit: Duration,
}

impl Gateway {
    /// Search the local network for a router.
    pub async fn discover(cfg: &UpnpConfig) -> Result<Gateway, UpnpError> {
        let sock = search_socket(cfg.ssdp).await?;
        for target in [
            "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
            "urn:schemas-upnp-org:service:WANIPConnection:1",
            "urn:schemas-upnp-org:service:WANPPPConnection:1",
        ] {
            let m = format!(
                "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {target}\r\n\r\n"
            );
            sock.send_to(m.as_bytes(), cfg.ssdp).await?;
        }
        let end = Instant::now() + cfg.search_timeout;
        let mut tried = Vec::new();
        let mut last = UpnpError::NoGateway;
        let mut buf = [0u8; 2048];
        while let Ok(got) = tokio::time::timeout_at(end, sock.recv_from(&mut buf)).await {
            // Windows reports an ICMP "nobody there" as a receive error
            let Ok((n, from)) = got else { continue };
            let reply = String::from_utf8_lossy(&buf[..n]);
            let location = reply.lines().find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.eq_ignore_ascii_case("location").then_some(value.trim())
            });
            let Some((addr, path)) = location.and_then(parse_url) else { continue };
            let SocketAddr::V4(v4) = addr else { continue };
            if addr.ip() != from.ip() || !is_local(*v4.ip()) || tried.contains(&(addr, path.clone())) {
                continue;
            }
            tried.push((addr, path.clone()));
            match Self::describe(addr, &path, cfg.request_timeout).await {
                Ok(g) => return Ok(g),
                Err(e) => last = e,
            }
            if tried.len() >= 8 {
                break;
            }
        }
        Err(last)
    }

    async fn describe(addr: SocketAddr, path: &str, limit: Duration) -> Result<Gateway, UpnpError> {
        let get = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        let (status, xml) = http(addr, get.as_bytes(), limit).await?;
        if status != 200 {
            return Err(UpnpError::Bad("no device description"));
        }
        let (service, control) = find_service(&xml).ok_or(UpnpError::Bad("no connection service"))?;
        let path = if control.starts_with("http://") {
            let (a, p) = parse_url(control).ok_or(UpnpError::Bad("control address"))?;
            if a.ip() != addr.ip() {
                return Err(UpnpError::Bad("control address is somewhere else"));
            }
            return Self::at(a, p, service, limit).await;
        } else if control.chars().all(|c| c.is_ascii_graphic()) {
            format!("/{}", control.trim_start_matches('/'))
        } else {
            return Err(UpnpError::Bad("control address"));
        };
        Self::at(addr, path, service, limit).await
    }

    async fn at(addr: SocketAddr, path: String, service: &str, limit: Duration) -> Result<Gateway, UpnpError> {
        // no packet is sent: this only asks which of our addresses faces the router
        let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        probe.connect(addr).await?;
        let local = probe.local_addr()?.ip();
        Ok(Gateway { addr, path, service: service.to_string(), local, limit })
    }

    pub fn local_ip(&self) -> IpAddr {
        self.local
    }

    async fn call(&self, action: &str, arguments: &[(&str, String)]) -> Result<String, UpnpError> {
        let args: String = arguments.iter().map(|(k, v)| format!("<{k}>{v}</{k}>")).collect();
        let body = format!(
            "<?xml version=\"1.0\"?>\r\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
             <u:{action} xmlns:u=\"{}\">{args}</u:{action}></s:Body></s:Envelope>\r\n",
            self.service
        );
        let request = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\n\
             SOAPAction: \"{}#{action}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.path,
            self.addr,
            self.service,
            body.len()
        );
        let (status, reply) = http(self.addr, request.as_bytes(), self.limit).await?;
        if status == 200 {
            return Ok(reply);
        }
        match tag(&reply, "errorCode").and_then(|c| c.parse().ok()) {
            Some(code) => {
                let text = tag(&reply, "errorDescription").unwrap_or("").chars().filter(|&c| crate::printable(c));
                Err(UpnpError::Refused(code, text.take(80).collect()))
            }
            None => Err(UpnpError::Bad("error without a code")),
        }
    }

    /// Forward the router's `port` to our `port`. A `lease` of zero never expires.
    pub async fn add(&self, protocol: Protocol, port: u16, lease: Duration) -> Result<(), UpnpError> {
        let args = [
            ("NewRemoteHost", String::new()),
            ("NewExternalPort", port.to_string()),
            ("NewProtocol", protocol.name().to_string()),
            ("NewInternalPort", port.to_string()),
            ("NewInternalClient", self.local.to_string()),
            ("NewEnabled", "1".to_string()),
            ("NewPortMappingDescription", "rustorrent".to_string()),
            ("NewLeaseDuration", lease.as_secs().min(u64::from(u32::MAX)).to_string()),
        ];
        self.call("AddPortMapping", &args).await.map(drop)
    }

    pub async fn delete(&self, protocol: Protocol, port: u16) -> Result<(), UpnpError> {
        let args = [
            ("NewRemoteHost", String::new()),
            ("NewExternalPort", port.to_string()),
            ("NewProtocol", protocol.name().to_string()),
        ];
        self.call("DeletePortMapping", &args).await.map(drop)
    }

    /// The router's address on the internet side, as it reports it.
    pub async fn external_ip(&self) -> Result<IpAddr, UpnpError> {
        let reply = self.call("GetExternalIPAddress", &[]).await?;
        tag(&reply, "NewExternalIPAddress").and_then(|s| s.parse().ok()).ok_or(UpnpError::Bad("no external address"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_addresses_are_accepted_as_urls() {
        assert_eq!(
            parse_url("http://192.168.1.1:5000/a.xml"),
            Some(("192.168.1.1:5000".parse().unwrap(), "/a.xml".into()))
        );
        assert_eq!(parse_url("http://10.0.0.1"), Some(("10.0.0.1:80".parse().unwrap(), "/".into())));
        for bad in ["https://10.0.0.1/", "http://router.local/", "ftp://10.0.0.1/", "http://10.0.0.1/a b", "10.0.0.1"] {
            assert!(parse_url(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn replies_are_complete_by_length_chunks_or_close() {
        let by_length = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc";
        assert_eq!(parse_reply(by_length, false), Some((200, b"abc".to_vec())));
        assert_eq!(parse_reply(&by_length[..by_length.len() - 1], false), None);
        let chunked = b"HTTP/1.1 500 X\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n1\r\nc\r\n0\r\n\r\n";
        assert_eq!(parse_reply(chunked, false), Some((500, b"abc".to_vec())));
        let by_close = b"HTTP/1.0 200 OK\r\n\r\nabc";
        assert_eq!(parse_reply(by_close, false), None);
        assert_eq!(parse_reply(by_close, true), Some((200, b"abc".to_vec())));
        assert_eq!(dechunk(b"ffffffffffffffff\r\nx"), None);
    }

    #[test]
    fn the_connection_service_is_found_among_others() {
        let xml = "<root><service><serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType>\
                   <controlURL>/no</controlURL></service><service>\
                   <serviceType>urn:schemas-upnp-org:service:WANIPConnection:2</serviceType>\
                   <controlURL> /yes </controlURL></service></root>";
        assert_eq!(find_service(xml), Some(("urn:schemas-upnp-org:service:WANIPConnection:2", "/yes")));
        assert_eq!(find_service("<root/>"), None);
        for private in ["192.168.0.1", "10.1.2.3", "172.16.0.1", "169.254.1.1"] {
            assert!(is_local(private.parse().unwrap()));
        }
        assert!(!is_local("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn replies_from_strangers_never_panic() {
        let seeds: [&[u8]; 3] = [
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
            b"<service><serviceType>urn:x:service:WANIPConnection:1</serviceType><controlURL>/c</controlURL></service>",
        ];
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n.max(1) as u64) as usize
        };
        for i in 0..60_000 {
            let mut v = seeds[i % 3].to_vec();
            for _ in 0..=next(5) {
                let at = next(v.len() + 1);
                match next(4) {
                    0 => v.truncate(at),
                    1 => v.insert(at, next(256) as u8),
                    2 => {
                        v.splice(at..at, *b"ffffffffffffffff\r\n");
                    }
                    _ if at < v.len() => v[at] ^= next(256) as u8,
                    _ => {}
                }
            }
            let text = String::from_utf8_lossy(&v);
            let _ = (parse_reply(&v, true), parse_reply(&v, false), find_service(&text), parse_url(&text));
        }
    }
}
