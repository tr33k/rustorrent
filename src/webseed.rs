//! Web seeds (BEP 19): a torrent's `url-list` names ordinary web servers that hold its files. Pieces are fetched
//! from them with range requests and checked against the piece hashes like any other.
use crate::disk::{BlockOutcome, Buffered, BLOCK};
use crate::picker::Bitfield;
use crate::storage::Storage;
use crate::torrent::{Limits, Torrent};
use crate::tracker::{is_local_service, parse_http_url, percent_encode, HttpUrl, TlsConfig};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEADERS: usize = 16 * 1024;
const MAX_REDIRECTS: usize = 3;
/// A server is dropped after this many failures in a row, or this many pieces that do not match their hash.
const MAX_FAILURES: u32 = 5;
const MAX_BAD_PIECES: u32 = 2;

/// What [`fetch`] needs besides the torrent.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The `url-list` entry.
    pub url: String,
    /// The torrent has a `files` list: the URL is then a directory holding the torrent's folder.
    pub multi_file: bool,
    /// Allow servers on this machine or its link. Off by default: the URL comes from the torrent.
    pub allow_local: bool,
    pub tls: TlsConfig,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Every wanted piece is here.
    Complete,
    /// The server is of no use; the text says why.
    GaveUp(String),
}

enum Fail {
    Retry(String),
    Never(String),
}
impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Fail::Retry(e.to_string())
    }
}

/// The URL of one of the torrent's files, `path` being its place in the download folder.
fn file_url(base: &str, multi_file: bool, path: &Path) -> String {
    if !multi_file && !base.ends_with('/') {
        return base.to_string();
    }
    let parts: Vec<String> =
        path.components().map(|c| percent_encode(c.as_os_str().to_string_lossy().as_bytes())).collect();
    format!("{}{}{}", base, if base.ends_with('/') { "" } else { "/" }, parts.join("/"))
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// One kept-alive connection to the server.
struct Conn {
    at: (bool, String, u16),
    io: Box<dyn Stream>,
}

async fn connect(u: &HttpUrl, cfg: &Settings) -> Result<Conn, Fail> {
    let proxy = cfg.tls.proxy.as_ref();
    let addrs: Vec<SocketAddr> = match proxy {
        Some(_) => Vec::new(),
        None => tokio::net::lookup_host((u.host.as_str(), u.port)).await?.collect(),
    };
    let local = addrs.iter().any(|a| is_local_service(a.ip())) || proxy.is_some() && crate::proxy::names_local(&u.host);
    if !cfg.allow_local && local {
        return Err(Fail::Never("the web seed is on this machine or its link".into()));
    }
    let reach = async {
        match proxy {
            Some(p) => p.connect(&u.host, u.port).await,
            None => TcpStream::connect(&addrs[..]).await,
        }
    };
    let tcp = timeout(IO_TIMEOUT, reach).await.map_err(|_| Fail::Retry("connect timed out".into()))??;
    let io: Box<dyn Stream> = if u.tls {
        #[cfg(feature = "https")]
        {
            let s = timeout(IO_TIMEOUT, crate::tracker::tls_connect(&u.host, tcp, &cfg.tls))
                .await
                .map_err(|_| Fail::Retry("TLS handshake timed out".into()))?;
            Box::new(s.map_err(|e| Fail::Retry(e.to_string()))?)
        }
        #[cfg(not(feature = "https"))]
        {
            let _ = tcp;
            return Err(Fail::Never("built without https".into()));
        }
    } else {
        Box::new(tcp)
    };
    Ok(Conn { at: (u.tls, u.host.clone(), u.port), io })
}

struct Seed<S: Storage + 'static> {
    t: Arc<Torrent<S>>,
    cfg: Settings,
    limits: Limits,
    conn: Option<Conn>,
}

impl<S: Storage + 'static> Seed<S> {
    /// Append bytes `from..from + len` of the file at `url` to `out`.
    async fn range(&mut self, url: String, from: u64, len: usize, out: &mut Vec<u8>) -> Result<(), Fail> {
        let mut url = url;
        for _ in 0..=MAX_REDIRECTS {
            let u = parse_http_url(&url).map_err(|e| Fail::Never(e.to_string()))?;
            let mut conn = match self.conn.take() {
                Some(c) if c.at == (u.tls, u.host.clone(), u.port) => c,
                _ => connect(&u, &self.cfg).await?,
            };
            let host = if u.host.contains(':') { format!("[{}]", u.host) } else { u.host.clone() };
            let request = format!(
                "GET {} HTTP/1.1\r\nHost: {host}:{}\r\nUser-Agent: rustorrent\r\nRange: bytes={from}-{}\r\n\r\n",
                u.target,
                u.port,
                from + len as u64 - 1
            );
            let io = &mut conn.io;
            let slow = || Fail::Retry("the web seed went quiet".into());
            timeout(IO_TIMEOUT, async {
                io.write_all(request.as_bytes()).await?;
                io.flush().await
            })
            .await
            .map_err(|_| slow())??;

            let mut raw = Vec::new();
            let end = loop {
                if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at;
                }
                if raw.len() > MAX_HEADERS {
                    return Err(Fail::Retry("oversized reply headers".into()));
                }
                raw.reserve(4096);
                if timeout(IO_TIMEOUT, io.read_buf(&mut raw)).await.map_err(|_| slow())?? == 0 {
                    return Err(Fail::Retry("connection closed".into()));
                }
            };
            let head = String::from_utf8_lossy(&raw[..end]).into_owned();
            let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
            let header = |name: &str| {
                head.lines().skip(1).find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string())
                })
            };
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let to = header("location").ok_or_else(|| Fail::Retry("redirect without a location".into()))?;
                url = if to.starts_with('/') {
                    format!("{}://{host}:{}{to}", if u.tls { "https" } else { "http" }, u.port)
                } else if u.tls && !to.to_ascii_lowercase().starts_with("https://") {
                    return Err(Fail::Never("redirect from https to something else".into()));
                } else {
                    to
                };
                continue;
            }
            let length: Option<usize> = header("content-length").and_then(|v| v.parse().ok());
            let whole = status == 200 && from == 0 && length == Some(len);
            if status != 206 && !whole {
                // 4xx will not get better by asking again
                let why = format!("http status {status} to a range request");
                return Err(if (400..500).contains(&status) { Fail::Never(why) } else { Fail::Retry(why) });
            }
            if length != Some(len) {
                return Err(Fail::Retry("the reply is not the range asked for".into()));
            }
            let start = out.len();
            let early = &raw[end + 4..];
            if early.len() > len {
                return Err(Fail::Retry("more data than asked for".into()));
            }
            out.extend_from_slice(early);
            let mut chunk = vec![0u8; 64 * 1024];
            let mut pause = self.t.download_pause(&self.limits, early.len() as u64);
            while out.len() - start < len {
                tokio::time::sleep(pause).await;
                let want = chunk.len().min(len - (out.len() - start));
                let n = timeout(IO_TIMEOUT, io.read(&mut chunk[..want])).await.map_err(|_| slow())??;
                if n == 0 {
                    return Err(Fail::Retry("connection closed".into()));
                }
                out.extend_from_slice(&chunk[..n]);
                pause = self.t.download_pause(&self.limits, n as u64);
            }
            if !header("connection").is_some_and(|v| v.eq_ignore_ascii_case("close")) {
                self.conn = Some(conn);
            }
            return Ok(());
        }
        Err(Fail::Retry("too many redirects".into()))
    }

    /// One whole piece, from as many files as it spans.
    async fn piece(&mut self, index: usize) -> Result<Vec<u8>, Fail> {
        let layout = self.t.disk.layout();
        let start = layout.piece_offset(index);
        let end = start + layout.piece_len(index);
        let parts: Vec<(Option<String>, u64, usize)> = layout
            .files
            .iter()
            .filter(|f| f.offset < end && f.offset + f.length > start && f.length > 0)
            .map(|f| {
                let from = start.saturating_sub(f.offset);
                let len = (end.min(f.offset + f.length) - (f.offset + from)) as usize;
                ((!f.pad).then(|| file_url(&self.cfg.url, self.cfg.multi_file, &f.path)), from, len)
            })
            .collect();
        let mut data = Vec::with_capacity((end - start) as usize);
        for (url, from, len) in parts {
            match url {
                Some(url) => self.range(url, from, len, &mut data).await?,
                None => data.resize(data.len() + len, 0), // padding is zeros
            }
        }
        Ok(data)
    }
}

/// A piece we took from the picker, given back unless it was finished.
struct Claim<'a, S: Storage + 'static> {
    t: &'a Torrent<S>,
    index: usize,
    done: bool,
}
impl<S: Storage + 'static> Drop for Claim<'_, S> {
    fn drop(&mut self) {
        if !self.done {
            if self.t.picker.lock().unwrap().release(self.index) {
                self.t.disk.discard(self.index as u32);
            }
            self.t.notify_work();
        }
    }
}

/// Hash and write a fetched piece. `false` if it did not match.
async fn store<S: Storage + 'static>(t: &Arc<Torrent<S>>, index: usize, data: Vec<u8>) -> Result<bool, Fail> {
    let t = t.clone();
    tokio::task::spawn_blocking(move || {
        for (i, block) in data.chunks(BLOCK as usize).enumerate() {
            if t.picker.lock().unwrap().have().get(index) {
                return Ok(true); // a peer got there first
            }
            t.downloaded.fetch_add(block.len() as u64, Ordering::Relaxed);
            match t.disk.buffer_block(index as u32, i as u32 * BLOCK, block) {
                Ok(Buffered::Complete(piece)) => {
                    return match t.disk.finish_piece(piece) {
                        Ok(BlockOutcome::PieceVerified) => {
                            t.piece_done(index);
                            Ok(true)
                        }
                        Ok(_) => Ok(false),
                        Err(e) => Err(Fail::Never(e.to_string())),
                    };
                }
                Ok(Buffered::Duplicate) => {
                    t.wasted.fetch_add(block.len() as u64, Ordering::Relaxed);
                }
                Ok(Buffered::Pending) => {}
                Err(e) => return Err(Fail::Never(e.to_string())),
            }
        }
        Ok(true)
    })
    .await
    .map_err(|_| Fail::Never("disk task failed".into()))?
}

/// Fetch pieces from one web seed until nothing wanted is left or the server proves useless. Cancel by dropping.
pub async fn fetch<S: Storage + 'static>(t: Arc<Torrent<S>>, cfg: Settings) -> Outcome {
    let everything = Bitfield::full(t.disk.num_pieces());
    let mut work = t.subscribe_work();
    let mut seed = Seed { t: t.clone(), cfg, limits: Limits::new(None, None), conn: None };
    let (mut failures, mut bad) = (0, 0);
    loop {
        if t.is_complete() {
            return Outcome::Complete;
        }
        let picked = t.picker.lock().unwrap().pick(&everything);
        let Some(index) = picked else {
            // peers hold what is left: look again if one gives a piece back
            let _ = timeout(Duration::from_secs(1), work.changed()).await;
            continue;
        };
        let mut claim = Claim { t: &t, index, done: false };
        let result = match seed.piece(index).await {
            Ok(data) => store(&t, index, data).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(true) => {
                claim.done = true;
                failures = 0;
            }
            Ok(false) => {
                bad += 1;
                if bad >= MAX_BAD_PIECES {
                    return Outcome::GaveUp("it serves data that does not match the torrent".into());
                }
            }
            Err(Fail::Never(why)) => return Outcome::GaveUp(why),
            Err(Fail::Retry(why)) => {
                failures += 1;
                seed.conn = None;
                if failures >= MAX_FAILURES {
                    return Outcome::GaveUp(why);
                }
                drop(claim);
                tokio::time::sleep(Duration::from_millis(250 << failures)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_follow_bep_19() {
        let p = Path::new("dir").join("a b.txt");
        assert_eq!(file_url("http://h/x.iso", false, Path::new("x.iso")), "http://h/x.iso");
        assert_eq!(file_url("http://h/pub/", false, Path::new("x y.iso")), "http://h/pub/x%20y.iso");
        assert_eq!(file_url("http://h/pub", true, &p), "http://h/pub/dir/a%20b.txt");
        assert_eq!(file_url("http://h/pub/", true, &p), "http://h/pub/dir/a%20b.txt");
    }
}
