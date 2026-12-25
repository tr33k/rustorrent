//! Tracker client: HTTP (BEP 3/23) and UDP (BEP 15) announces, with multi-tracker tiers (BEP 12).
//!
//! `https://` trackers need the `https` cargo feature (on by default), which uses the operating
//! system's TLS stack and trusted roots; without it they are reported as [`TrackerError::Unsupported`].
//! Certificates and host names are always verified. Extra trusted roots (a private tracker's own CA)
//! go in [`TlsConfig`]. A redirect from `https://` to `http://` is refused.
use crate::bencode::{self, Value};
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

// Only here so the build is told this pinned dependency is intentional (see Cargo.toml).
#[cfg(all(windows, feature = "https"))]
extern crate schannel as _;

/// How HTTPS trackers are verified.
#[derive(Debug, Clone, Default)]
pub struct TlsConfig {
    /// Extra trusted root certificates (PEM or DER), added to the system's own. Use for a tracker
    /// run with a private certificate authority. Verification is never switched off.
    pub extra_roots: Vec<Vec<u8>>,
    /// Reach HTTP(S) trackers and web seeds through this proxy. UDP trackers are then not used. The engine sets
    /// this from `EngineConfig::proxy`.
    pub proxy: Option<crate::proxy::Proxy>,
}

/// Largest HTTP response we will buffer.
const MAX_RESPONSE: usize = 1 << 20;
const MAX_REDIRECTS: usize = 3;
const USER_AGENT: &str = concat!("rustorrent/", env!("CARGO_PKG_VERSION"));

#[derive(Debug)]
pub enum TrackerError {
    /// The tracker answered with an explicit failure reason.
    Failure(String),
    /// Malformed or truncated reply.
    Protocol(&'static str),
    BadUrl(String),
    /// A scheme we do not speak (e.g. https, ws).
    Unsupported(String),
    Timeout,
    Io(io::Error),
    /// TLS handshake or certificate failure (untrusted, expired or wrong host name...).
    Tls(String),
}
impl fmt::Display for TrackerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TrackerError::Failure(s) => write!(f, "tracker refused: {s}"),
            TrackerError::Protocol(s) => write!(f, "bad tracker reply: {s}"),
            TrackerError::BadUrl(s) => write!(f, "bad tracker url: {s}"),
            TrackerError::Unsupported(s) => write!(f, "unsupported tracker scheme: {s}"),
            TrackerError::Timeout => write!(f, "tracker timed out"),
            TrackerError::Io(e) => write!(f, "tracker i/o error: {e}"),
            TrackerError::Tls(s) => write!(f, "tracker tls error: {s}"),
        }
    }
}
impl std::error::Error for TrackerError {}
impl From<io::Error> for TrackerError {
    fn from(e: io::Error) -> Self {
        TrackerError::Io(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    None,
    Started,
    Completed,
    Stopped,
}
impl Event {
    fn http(self) -> Option<&'static str> {
        match self {
            Event::None => None,
            Event::Started => Some("started"),
            Event::Completed => Some("completed"),
            Event::Stopped => Some("stopped"),
        }
    }
    fn udp(self) -> u32 {
        match self {
            Event::None => 0,
            Event::Completed => 1,
            Event::Started => 2,
            Event::Stopped => 3,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AnnounceParams {
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
    /// Port we accept connections on (0 if we do not listen).
    pub port: u16,
    pub uploaded: u64,
    pub downloaded: u64,
    /// Bytes still missing.
    pub left: u64,
    pub event: Event,
    pub num_want: u32,
    /// Random per-session value some trackers use to recognise us across address changes.
    pub key: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnnounceResponse {
    /// Seconds until the next regular announce.
    pub interval: u32,
    pub min_interval: Option<u32>,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub peers: Vec<SocketAddr>,
    pub warning: Option<String>,
}

/// Announce to one tracker URL. `http://`, `https://` (with the `https` feature) and `udp://` are supported.
pub async fn announce(url: &str, p: &AnnounceParams, limit: Duration) -> Result<AnnounceResponse, TrackerError> {
    announce_with(url, p, limit, &TlsConfig::default()).await
}

/// [`announce`] with extra trust settings for HTTPS trackers.
pub async fn announce_with(
    url: &str,
    p: &AnnounceParams,
    limit: Duration,
    tls: &TlsConfig,
) -> Result<AnnounceResponse, TrackerError> {
    let scheme = url.split_once("://").map(|(s, _)| s.to_ascii_lowercase());
    match scheme.as_deref() {
        Some("http") => timeout(limit, http_announce(url, p, tls)).await.map_err(|_| TrackerError::Timeout)?,
        Some("https") if cfg!(feature = "https") => {
            timeout(limit, http_announce(url, p, tls)).await.map_err(|_| TrackerError::Timeout)?
        }
        // sending it directly would give away the address the proxy is there to hide
        Some("udp") if tls.proxy.is_some() => Err(TrackerError::Unsupported("udp trackers through a proxy".into())),
        Some("udp") => udp_announce(url, p, limit).await,
        Some(other) => Err(TrackerError::Unsupported(other.to_string())),
        None => Err(TrackerError::BadUrl(url.chars().take(80).collect())),
    }
}

// ------------------------------------------------------------------ shared

/// Peers we never want to dial: port 0, unspecified, multicast, broadcast.
fn dialable(a: &SocketAddr) -> bool {
    a.port() != 0
        && match a.ip() {
            IpAddr::V4(v) => !(v.is_unspecified() || v.is_multicast() || v.is_broadcast()),
            IpAddr::V6(v) => !(v.is_unspecified() || v.is_multicast()),
        }
}

fn push_compact_v4(out: &mut Vec<SocketAddr>, b: &[u8]) {
    for c in b.as_chunks::<6>().0 {
        let a = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(c[0], c[1], c[2], c[3])), u16::from_be_bytes([c[4], c[5]]));
        if dialable(&a) {
            out.push(a);
        }
    }
}
fn push_compact_v6(out: &mut Vec<SocketAddr>, b: &[u8]) {
    for c in b.as_chunks::<18>().0 {
        let mut ip = [0u8; 16];
        ip.copy_from_slice(&c[..16]);
        let a = SocketAddr::new(IpAddr::V6(Ipv6Addr::from(ip)), u16::from_be_bytes([c[16], c[17]]));
        if dialable(&a) {
            out.push(a);
        }
    }
}

fn clamp_u32(v: i64) -> Option<u32> {
    u32::try_from(v).ok()
}

/// Parse a bencoded HTTP tracker reply.
pub fn parse_http_body(body: &[u8]) -> Result<AnnounceResponse, TrackerError> {
    let v = bencode::decode(body).map_err(|_| TrackerError::Protocol("reply is not valid bencode"))?;
    if v.as_dict().is_none() {
        return Err(TrackerError::Protocol("reply is not a dictionary"));
    }
    if let Some(r) = v.get(b"failure reason").and_then(Value::as_bytes) {
        return Err(TrackerError::Failure(shown(&String::from_utf8_lossy(r), 200)));
    }
    let int = |k: &[u8]| v.get(k).and_then(Value::as_int).and_then(clamp_u32);
    let mut peers = Vec::new();
    match v.get(b"peers") {
        Some(Value::Bytes(b)) => push_compact_v4(&mut peers, b),
        Some(Value::List(l)) => {
            for item in l.iter().take(5000) {
                let ip = item.get(b"ip").and_then(Value::as_bytes).and_then(|b| std::str::from_utf8(b).ok());
                let port = item.get(b"port").and_then(Value::as_int).and_then(|p| u16::try_from(p).ok());
                if let (Some(ip), Some(port)) = (ip, port) {
                    if let Ok(ip) = ip.parse::<IpAddr>() {
                        let a = SocketAddr::new(ip, port);
                        if dialable(&a) {
                            peers.push(a);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    if let Some(Value::Bytes(b)) = v.get(b"peers6") {
        push_compact_v6(&mut peers, b);
    }
    Ok(AnnounceResponse {
        interval: int(b"interval").unwrap_or(1800),
        min_interval: int(b"min interval"),
        seeders: int(b"complete"),
        leechers: int(b"incomplete"),
        peers,
        warning: v
            .get(b"warning message")
            .and_then(Value::as_bytes)
            .map(|b| String::from_utf8_lossy(b).chars().take(200).collect()),
    })
}

// ------------------------------------------------------------------ HTTP

/// At most `max` characters of a stranger's text, safe to print.
fn shown(s: &str, max: usize) -> String {
    s.chars().filter(|&c| crate::printable(c)).take(max).collect()
}

/// An address on this machine or its own link, where a torrent has no business sending chosen requests.
pub(crate) fn is_local_service(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => v.is_loopback() || v.is_link_local() || v.is_unspecified(),
        IpAddr::V6(v) => v.is_loopback() || v.is_unspecified() || v.is_unicast_link_local(),
    }
}

/// Percent-encode raw bytes for a query string (RFC 3986 unreserved characters pass through).
pub fn percent_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HttpUrl {
    pub(crate) tls: bool,
    pub(crate) host: String,
    pub(crate) port: u16,
    /// Path plus any query, always starting with `/`.
    pub(crate) target: String,
}

pub(crate) fn parse_http_url(url: &str) -> Result<HttpUrl, TrackerError> {
    let bad = || TrackerError::BadUrl(shown(url, 80));
    let (tls, rest) = if let Some(r) = url.get(..7).filter(|p| p.eq_ignore_ascii_case("http://")).map(|_| &url[7..]) {
        (false, r)
    } else if let Some(r) = url.get(..8).filter(|p| p.eq_ignore_ascii_case("https://")).map(|_| &url[8..]) {
        (true, r)
    } else {
        return Err(bad());
    };
    let default_port = if tls { 443 } else { 80 };
    let (authority, target) = match rest.find(['/', '?']) {
        Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_string()),
        Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
        None => (rest, "/".to_string()),
    };
    if authority.contains('@')
        || authority.is_empty()
        || authority.bytes().any(|b| b <= b' ' || b == 0x7f)
        || target.bytes().any(|b| b <= b' ' || b == 0x7f)
    {
        return Err(bad());
    }
    let (host, port) = if let Some(r) = authority.strip_prefix('[') {
        let (h, after) = r.split_once(']').ok_or_else(bad)?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| bad())?,
            None if after.is_empty() => default_port,
            None => return Err(bad()),
        };
        (h.to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h.to_string(), p.parse().map_err(|_| bad())?)
    } else {
        (authority.to_string(), default_port)
    };
    if host.is_empty() || port == 0 {
        return Err(bad());
    }
    Ok(HttpUrl { tls, host, port, target })
}

fn build_query(p: &AnnounceParams) -> String {
    let mut q = format!(
        "info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact=1&numwant={}&key={:08x}",
        percent_encode(&p.info_hash),
        percent_encode(&p.peer_id),
        p.port,
        p.uploaded,
        p.downloaded,
        p.left,
        p.num_want,
        p.key
    );
    if let Some(e) = p.event.http() {
        q.push_str("&event=");
        q.push_str(e);
    }
    q
}

struct HttpReply {
    status: u16,
    location: Option<String>,
    body: Vec<u8>,
}

fn parse_http_reply(raw: &[u8]) -> Result<HttpReply, TrackerError> {
    let split =
        raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or(TrackerError::Protocol("truncated http headers"))?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| TrackerError::Protocol("non-text http headers"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split_whitespace();
    if !parts.next().is_some_and(|v| v.starts_with("HTTP/1.")) {
        return Err(TrackerError::Protocol("not an http reply"));
    }
    let status: u16 = parts.next().and_then(|s| s.parse().ok()).ok_or(TrackerError::Protocol("bad http status"))?;
    let (mut chunked, mut length, mut location) = (false, None, None);
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        match k.as_str() {
            "transfer-encoding" if v.to_ascii_lowercase().contains("chunked") => chunked = true,
            "content-length" => length = v.parse::<usize>().ok(),
            "location" => location = Some(v.to_string()),
            _ => {}
        }
    }
    let rest = &raw[split + 4..];
    let body = if chunked {
        dechunk(rest)?
    } else if let Some(n) = length {
        rest[..n.min(rest.len())].to_vec()
    } else {
        rest.to_vec()
    };
    Ok(HttpReply { status, location, body })
}

fn dechunk(mut b: &[u8]) -> Result<Vec<u8>, TrackerError> {
    let bad = TrackerError::Protocol("bad chunked encoding");
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").ok_or(TrackerError::Protocol("bad chunked encoding"))?;
        let size_str = std::str::from_utf8(&b[..eol]).map_err(|_| TrackerError::Protocol("bad chunked encoding"))?;
        let size = usize::from_str_radix(size_str.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| TrackerError::Protocol("bad chunked encoding"))?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if b.len() < size || out.len() + size > MAX_RESPONSE {
            return Err(bad);
        }
        out.extend_from_slice(&b[..size]);
        b = b.get(size + 2..).ok_or(TrackerError::Protocol("bad chunked encoding"))?;
    }
}

/// Send one request and read the whole reply (the request asks the server to close afterwards).
async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, req: &str) -> Result<Vec<u8>, TrackerError> {
    s.write_all(req.as_bytes()).await?;
    s.flush().await?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = match s.read(&mut chunk).await {
            Ok(n) => n,
            // Many TLS servers just drop the connection after the reply instead of closing cleanly;
            // what we have is judged by the HTTP parser below, so a cut-off reply still fails there.
            Err(e)
                if !raw.is_empty()
                    && matches!(
                        e.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                    ) =>
            {
                break
            }
            Err(e) => return Err(e.into()),
        };
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.len() > MAX_RESPONSE {
            return Err(TrackerError::Protocol("reply too large"));
        }
    }
    Ok(raw)
}

#[cfg(feature = "https")]
pub(crate) async fn tls_connect(
    host: &str,
    tcp: TcpStream,
    cfg: &TlsConfig,
) -> Result<tokio_native_tls::TlsStream<TcpStream>, TrackerError> {
    let tls = |e: &dyn fmt::Display| TrackerError::Tls(e.to_string());
    let mut b = native_tls::TlsConnector::builder();
    for cert in &cfg.extra_roots {
        let c = if cert.windows(10).any(|w| w == b"-----BEGIN") {
            native_tls::Certificate::from_pem(cert)
        } else {
            native_tls::Certificate::from_der(cert)
        };
        b.add_root_certificate(c.map_err(|e| TrackerError::Tls(format!("unusable root certificate: {e}")))?);
    }
    b.min_protocol_version(Some(native_tls::Protocol::Tlsv12));
    let connector = b.build().map_err(|e| tls(&e))?;
    tokio_native_tls::TlsConnector::from(connector).connect(host, tcp).await.map_err(|e| tls(&e))
}

async fn http_announce(url: &str, p: &AnnounceParams, tls_cfg: &TlsConfig) -> Result<AnnounceResponse, TrackerError> {
    let mut url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let u = parse_http_url(&url)?;
        let sep = if u.target.contains('?') { '&' } else { '?' };
        let host_header = if u.host.contains(':') { format!("[{}]", u.host) } else { u.host.clone() };
        let req = format!(
            "GET {}{}{} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: {}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
            u.target,
            sep,
            build_query(p),
            host_header,
            u.port,
            USER_AGENT
        );
        // resolved once, so the address that was checked is the one connected to
        // through a proxy the name is the proxy's to resolve
        let addrs: Vec<SocketAddr> = match &tls_cfg.proxy {
            Some(_) => Vec::new(),
            None => tokio::net::lookup_host((u.host.as_str(), u.port)).await?.collect(),
        };
        let path = u.target.split('?').next().unwrap_or("");
        let local = addrs.iter().any(|a| is_local_service(a.ip()))
            || tls_cfg.proxy.is_some() && crate::proxy::names_local(&u.host);
        if local && !path.ends_with("/announce") {
            return Err(TrackerError::Unsupported("a local tracker whose path does not end in /announce".into()));
        }
        let mut tcp = match &tls_cfg.proxy {
            Some(p) => p.connect(&u.host, u.port).await?,
            None => TcpStream::connect(&addrs[..]).await?,
        };
        let raw = if u.tls {
            #[cfg(feature = "https")]
            {
                let mut s = tls_connect(&u.host, tcp, tls_cfg).await?;
                exchange(&mut s, &req).await?
            }
            #[cfg(not(feature = "https"))]
            {
                let _ = (&tls_cfg, &mut tcp);
                return Err(TrackerError::Unsupported("https".into()));
            }
        } else {
            exchange(&mut tcp, &req).await?
        };
        let r = parse_http_reply(&raw)?;
        match r.status {
            200 => return parse_http_body(&r.body),
            301 | 302 | 303 | 307 | 308 => {
                let loc = r.location.ok_or(TrackerError::Protocol("redirect without location"))?;
                let lower = loc.get(..8).map(str::to_ascii_lowercase).unwrap_or_default();
                url = if lower.starts_with("https://") {
                    loc
                } else if lower.starts_with("http://") {
                    if u.tls {
                        // never let a redirect move an announce from an encrypted channel to a plain one
                        return Err(TrackerError::Tls("refusing a redirect from https to http".into()));
                    }
                    loc
                } else if loc.starts_with('/') {
                    format!(
                        "{}://{}:{}{}",
                        if u.tls { "https" } else { "http" },
                        if u.host.contains(':') { format!("[{}]", u.host) } else { u.host },
                        u.port,
                        loc
                    )
                } else {
                    return Err(TrackerError::Unsupported("redirect target".into()));
                };
            }
            _ => {
                // some trackers explain themselves in a bencoded body even on errors
                return match parse_http_body(&r.body) {
                    Err(e @ TrackerError::Failure(_)) => Err(e),
                    _ => Err(TrackerError::Failure(format!("http status {}", r.status))),
                };
            }
        }
    }
    Err(TrackerError::Protocol("too many redirects"))
}

// ------------------------------------------------------------------ UDP (BEP 15)

const UDP_PROTOCOL_ID: u64 = 0x0000_0417_2710_1980;

fn parse_udp_url(url: &str) -> Result<(String, u16), TrackerError> {
    let bad = || TrackerError::BadUrl(shown(url, 80));
    let rest = url.strip_prefix("udp://").or_else(|| url.strip_prefix("UDP://")).ok_or_else(bad)?;
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    let (host, port) = if let Some(r) = authority.strip_prefix('[') {
        let (h, after) = r.split_once(']').ok_or_else(bad)?;
        (h, after.strip_prefix(':').ok_or_else(bad)?)
    } else {
        authority.rsplit_once(':').ok_or_else(bad)?
    };
    let port: u16 = port.parse().map_err(|_| bad())?;
    if host.is_empty() || port == 0 {
        return Err(bad());
    }
    Ok((host.to_string(), port))
}

/// One request/response exchange with retransmission. `accept` returns `Some` for a valid reply.
async fn udp_exchange<T>(
    sock: &UdpSocket,
    req: &[u8],
    per_try: Duration,
    tries: u32,
    mut accept: impl FnMut(&[u8]) -> Option<Result<T, TrackerError>>,
) -> Result<T, TrackerError> {
    let mut buf = vec![0u8; 8192];
    for attempt in 0..tries {
        sock.send(req).await?;
        let wait = per_try * 2u32.pow(attempt.min(4));
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match tokio::time::timeout_at(deadline, sock.recv(&mut buf)).await {
                Err(_) => break, // retransmit
                Ok(Err(e)) => return Err(e.into()),
                Ok(Ok(n)) => {
                    if let Some(r) = accept(&buf[..n]) {
                        return r;
                    }
                    // stray / mismatched datagram: keep waiting out this attempt
                }
            }
        }
    }
    Err(TrackerError::Timeout)
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn txn_id() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0x1234_5678);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(1);
    t ^ N.fetch_add(0x9E37_79B1, Ordering::Relaxed)
}

fn parse_udp_error(b: &[u8], txn: u32) -> Option<TrackerError> {
    (b.len() >= 8 && be32(b, 0) == 3 && be32(b, 4) == txn)
        .then(|| TrackerError::Failure(shown(&String::from_utf8_lossy(&b[8..]), 200)))
}

/// `limit` is the base retransmission wait (BEP 15 suggests 15 s, doubling); we make 3 tries per step.
async fn udp_announce(url: &str, p: &AnnounceParams, limit: Duration) -> Result<AnnounceResponse, TrackerError> {
    let (host, port) = parse_udp_url(url)?;
    let addr = tokio::net::lookup_host((host.as_str(), port))
        .await?
        .next()
        .ok_or_else(|| TrackerError::BadUrl(host.clone()))?;
    let sock = UdpSocket::bind(if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }).await?;
    sock.connect(addr).await?;
    let per_try = limit / 4; // 3 tries with doubling: 1x + 2x + 4x = 7x of per_try ~ 1.75 x limit worst case
    let tries = 3;

    // step 1: connect
    let txn = txn_id();
    let mut req = Vec::with_capacity(16);
    req.extend_from_slice(&UDP_PROTOCOL_ID.to_be_bytes());
    req.extend_from_slice(&0u32.to_be_bytes());
    req.extend_from_slice(&txn.to_be_bytes());
    let conn_id = udp_exchange(&sock, &req, per_try, tries, |b| {
        if let Some(e) = parse_udp_error(b, txn) {
            return Some(Err(e));
        }
        (b.len() >= 16 && be32(b, 0) == 0 && be32(b, 4) == txn)
            .then(|| Ok(u64::from_be_bytes(b[8..16].try_into().unwrap())))
    })
    .await?;

    // step 2: announce
    let txn = txn_id();
    let mut req = Vec::with_capacity(98);
    req.extend_from_slice(&conn_id.to_be_bytes());
    req.extend_from_slice(&1u32.to_be_bytes());
    req.extend_from_slice(&txn.to_be_bytes());
    req.extend_from_slice(&p.info_hash);
    req.extend_from_slice(&p.peer_id);
    req.extend_from_slice(&p.downloaded.to_be_bytes());
    req.extend_from_slice(&p.left.to_be_bytes());
    req.extend_from_slice(&p.uploaded.to_be_bytes());
    req.extend_from_slice(&p.event.udp().to_be_bytes());
    req.extend_from_slice(&0u32.to_be_bytes()); // ip: let the tracker use the source address
    req.extend_from_slice(&p.key.to_be_bytes());
    req.extend_from_slice(&(p.num_want as i32).to_be_bytes());
    req.extend_from_slice(&p.port.to_be_bytes());
    let v6 = addr.is_ipv6();
    udp_exchange(&sock, &req, per_try, tries, |b| {
        if let Some(e) = parse_udp_error(b, txn) {
            return Some(Err(e));
        }
        if b.len() < 20 || be32(b, 0) != 1 || be32(b, 4) != txn {
            return None;
        }
        let mut peers = Vec::new();
        if v6 {
            push_compact_v6(&mut peers, &b[20..]);
        } else {
            push_compact_v4(&mut peers, &b[20..]);
        }
        Some(Ok(AnnounceResponse {
            interval: be32(b, 8),
            min_interval: None,
            leechers: Some(be32(b, 12)),
            seeders: Some(be32(b, 16)),
            peers,
            warning: None,
        }))
    })
    .await
}

// ------------------------------------------------------------------ tiers (BEP 12)

/// The tracker list of one torrent, organised in tiers.
#[derive(Debug, Clone, Default)]
pub struct TrackerList {
    tiers: Vec<Vec<String>>,
}

impl TrackerList {
    /// Build from `announce` + `announce-list`. When an announce-list exists it wins (BEP 12).
    /// Each tier is shuffled once, using `seed` for the order.
    pub fn new(announce: Option<&str>, announce_list: &[Vec<String>], mut seed: u64) -> Self {
        let mut tiers: Vec<Vec<String>> = announce_list
            .iter()
            .map(|t| t.iter().filter(|u| !u.is_empty()).cloned().collect::<Vec<_>>())
            .filter(|t| !t.is_empty())
            .collect();
        if tiers.is_empty() {
            if let Some(a) = announce.filter(|a| !a.is_empty()) {
                tiers.push(vec![a.to_string()]);
            }
        }
        seed |= 1;
        for t in &mut tiers {
            for i in (1..t.len()).rev() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                t.swap(i, (seed % (i as u64 + 1)) as usize);
            }
        }
        TrackerList { tiers }
    }
    pub fn is_empty(&self) -> bool {
        self.tiers.is_empty()
    }
    /// One list per tier, so that each can be announced to on its own. Tiers past `max` stay together in the
    /// last list.
    pub fn split(mut self, max: usize) -> Vec<TrackerList> {
        let rest = self.tiers.split_off(self.tiers.len().min(max.max(1) - 1));
        let mut lists: Vec<TrackerList> = self.tiers.into_iter().map(|t| TrackerList { tiers: vec![t] }).collect();
        if !rest.is_empty() {
            lists.push(TrackerList { tiers: rest });
        }
        lists
    }
    pub fn tiers(&self) -> &[Vec<String>] {
        &self.tiers
    }

    /// Try trackers tier by tier, in order; the first to answer wins and is moved to the front
    /// of its tier. Returns the answering URL and its reply, or the last error seen.
    pub async fn announce(
        &mut self,
        p: &AnnounceParams,
        limit: Duration,
    ) -> Result<(String, AnnounceResponse), TrackerError> {
        self.announce_with(p, limit, &TlsConfig::default()).await
    }

    /// [`TrackerList::announce`] with extra trust settings for HTTPS trackers.
    pub async fn announce_with(
        &mut self,
        p: &AnnounceParams,
        limit: Duration,
        tls: &TlsConfig,
    ) -> Result<(String, AnnounceResponse), TrackerError> {
        let mut last = TrackerError::Protocol("no trackers");
        for t in 0..self.tiers.len() {
            for i in 0..self.tiers[t].len() {
                let url = self.tiers[t][i].clone();
                match announce_with(&url, p, limit, tls).await {
                    Ok(r) => {
                        let u = self.tiers[t].remove(i);
                        self.tiers[t].insert(0, u);
                        return Ok((url, r));
                    }
                    Err(e) => last = e,
                }
            }
        }
        Err(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encoding() {
        assert_eq!(percent_encode(b"aZ09-._~"), "aZ09-._~");
        assert_eq!(percent_encode(&[0, 0xff, b' ', b'%', b'&']), "%00%FF%20%25%26");
    }

    #[test]
    fn http_url_parsing() {
        let u = parse_http_url("http://t.example:6969/announce").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.target.as_str()), ("t.example", 6969, "/announce"));
        assert_eq!(parse_http_url("http://t.example").unwrap().target, "/");
        assert_eq!(parse_http_url("http://t.example?x=1").unwrap().target, "/?x=1");
        let v6 = parse_http_url("http://[::1]:80/a?k=v").unwrap();
        assert_eq!((v6.host.as_str(), v6.port, v6.target.as_str()), ("::1", 80, "/a?k=v"));
        // https: scheme is case-insensitive and the default port is 443
        let h = parse_http_url("HTTPS://t.example/announce").unwrap();
        assert_eq!((h.tls, h.host.as_str(), h.port, h.target.as_str()), (true, "t.example", 443, "/announce"));
        assert!(!parse_http_url("http://t.example/a").unwrap().tls);
        assert_eq!(parse_http_url("https://[::1]/a").unwrap().port, 443);
        assert_eq!(parse_http_url("https://t.example:8443").unwrap().port, 8443);
        for bad in [
            "https://",
            "https://u@h/",
            "https://h:0/",
            "httpss://x/",
            "http:/x",
            "https:",
            "http://",
            "http://u@h/",
            "http://h:0/",
            "http://h:99999/",
            "http://h/a b",
            "ftp://h/",
        ] {
            assert!(parse_http_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn udp_url_parsing() {
        assert_eq!(parse_udp_url("udp://t.example:1337/announce").unwrap(), ("t.example".into(), 1337));
        assert_eq!(parse_udp_url("udp://[::1]:80").unwrap(), ("::1".into(), 80));
        for bad in ["udp://t.example/announce", "udp://:80", "udp://h:0", "http://h:80"] {
            assert!(parse_udp_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn compact_and_dict_peers() {
        let mut body = b"d8:completei5e10:incompletei2e8:intervali900e12:min intervali60e5:peers12:".to_vec();
        body.extend_from_slice(&[1, 2, 3, 4, 0x1a, 0xe1, 0, 0, 0, 0, 0, 80]); // second has unspecified ip
        body.extend_from_slice(b"6:peers618:");
        body.extend_from_slice(&[0; 15]);
        body.extend_from_slice(&[1, 0x1a, 0xe1]);
        body.push(b'e');
        let r = parse_http_body(&body).unwrap();
        assert_eq!((r.interval, r.min_interval, r.seeders, r.leechers), (900, Some(60), Some(5), Some(2)));
        assert_eq!(r.peers, vec!["1.2.3.4:6881".parse().unwrap(), "[::1]:6881".parse().unwrap()]);

        let dict = b"d8:intervali60e5:peersld2:ip7:5.6.7.84:porti51413eed2:ip3:bad4:porti1eed2:ip7:9.9.9.94:porti0eeee";
        let r = parse_http_body(dict).unwrap();
        assert_eq!(r.peers, vec!["5.6.7.8:51413".parse::<SocketAddr>().unwrap()]);
    }

    #[test]
    fn compact_ignores_trailing_partial_entry() {
        let mut out = Vec::new();
        push_compact_v4(&mut out, &[1, 2, 3, 4, 0, 80, 9, 9]);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn failure_and_garbage_replies() {
        match parse_http_body(b"d14:failure reason9:not found e") {
            Err(TrackerError::Protocol(_)) => {} // malformed on purpose (stray space)
            other => panic!("{other:?}"),
        }
        match parse_http_body(b"d14:failure reason9:not foundee") {
            Err(TrackerError::Protocol(_)) => {}
            other => panic!("{other:?}"),
        }
        match parse_http_body(b"d14:failure reason9:not founde") {
            Err(TrackerError::Failure(m)) => assert_eq!(m, "not found"),
            other => panic!("{other:?}"),
        }
        assert!(parse_http_body(b"<html>").is_err());
        assert!(parse_http_body(b"i5e").is_err());
        // missing interval gets a sane default, absurd numbers are dropped, not wrapped
        let r = parse_http_body(b"d8:completei-1e10:incompletei99999999999ee").unwrap();
        assert_eq!((r.interval, r.seeders, r.leechers), (1800, None, None));
    }

    #[test]
    fn http_reply_framing() {
        let r = parse_http_reply(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabcEXTRA").unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, &b"abc"[..]));
        let r = parse_http_reply(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;ext=1\r\nde\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!(r.body, b"abcde");
        let r = parse_http_reply(b"HTTP/1.0 302 Found\r\nLocation: http://x/y\r\n\r\n").unwrap();
        assert_eq!((r.status, r.location.as_deref()), (302, Some("http://x/y")));
        for bad in
            [&b"garbage"[..], b"HTTP/1.1 200 OK\r\nContent-Length: 3", b"SMTP 200 OK\r\n\r\n", b"HTTP/1.1 abc\r\n\r\n"]
        {
            assert!(parse_http_reply(bad).is_err());
        }
        assert!(parse_http_reply(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffff\r\nabc").is_err());
        assert!(parse_http_reply(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nab").is_err());
    }

    #[test]
    fn tiers_prefer_announce_list_and_shuffle_within_tier() {
        let l = TrackerList::new(Some("http://only/a"), &[], 1);
        assert_eq!(l.tiers(), &[vec!["http://only/a".to_string()]]);
        let list = vec![
            vec!["http://a/".to_string(), "http://b/".into(), "http://c/".into(), "http://d/".into()],
            vec![],
            vec!["udp://z:1".into()],
        ];
        let l = TrackerList::new(Some("http://ignored/"), &list, 7);
        assert_eq!(l.tiers().len(), 2); // empty tier dropped, announce ignored
        let mut t0 = l.tiers()[0].clone();
        t0.sort();
        assert_eq!(t0, list[0]);
        assert_eq!(l.tiers()[1], vec!["udp://z:1".to_string()]);
        assert!(TrackerList::new(None, &[], 1).is_empty());
    }

    #[tokio::test]
    async fn unsupported_and_bad_schemes() {
        let p = AnnounceParams {
            info_hash: [1; 20],
            peer_id: [2; 20],
            port: 1,
            uploaded: 0,
            downloaded: 0,
            left: 0,
            event: Event::None,
            num_want: 50,
            key: 0,
        };
        let d = Duration::from_millis(200);
        #[cfg(not(feature = "https"))]
        assert!(matches!(announce("https://t/a", &p, d).await, Err(TrackerError::Unsupported(_))));
        assert!(matches!(announce("x:y", &p, d).await, Err(TrackerError::BadUrl(_))));
        assert!(matches!(announce("wss://t/a", &p, d).await, Err(TrackerError::Unsupported(_))));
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
            let _ = (parse_http_reply(&v), parse_udp_error(&v, 7));
        }
    }
}
