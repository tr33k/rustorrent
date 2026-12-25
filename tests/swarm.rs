//! Finding peers and keeping them: a place that frees up is filled, a dropped peer is dialed again, and every
//! tracker tier is asked.

use rustorrent::engine::{Engine, EngineConfig, TorrentHandle};
use rustorrent::mse::Encryption;
use rustorrent::peer::PeerConfig;
use sha1::{Digest, Sha1};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PLEN: usize = 32 * 1024;

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}
/// A torrent of `content`, each of `trackers` in a tier of its own.
fn torrent(content: &[u8], trackers: &[&str]) -> Vec<u8> {
    build(content, trackers, false)
}
fn build(content: &[u8], trackers: &[&str], private: bool) -> Vec<u8> {
    let mut pieces = Vec::new();
    for c in content.chunks(PLEN) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    let mut t = b"d".to_vec();
    if !trackers.is_empty() {
        t.extend(b"13:announce-listl");
        for url in trackers {
            t.push(b'l');
            t.extend(bstr(url.as_bytes()));
            t.push(b'e');
        }
        t.push(b'e');
    }
    t.extend(format!("4:infod6:lengthi{}e4:name4:blob12:piece lengthi{PLEN}e6:pieces", content.len()).bytes());
    t.extend(bstr(&pieces));
    if private {
        t.extend(b"7:privatei1e");
    }
    t.extend(b"ee");
    t
}
fn content() -> Vec<u8> {
    (0..1_000_000usize).map(|i| ((i * 37) ^ (i >> 5)) as u8).collect()
}
struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-swarm-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn cfg() -> EngineConfig {
    EngineConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        // one attempt a try, so that the counts below mean what they say
        encryption: Encryption::Off,
        peer: PeerConfig { handshake_timeout: Duration::from_millis(500), ..PeerConfig::default() },
        ..Default::default()
    }
}
async fn seeder(data: &[u8], tag: &str) -> (Engine, Tmp, SocketAddr) {
    let d = Tmp::new(tag);
    std::fs::write(d.0.join("blob"), data).unwrap();
    let e = Engine::start(cfg()).await.unwrap();
    let h = e.add_torrent(&torrent(data, &[]), &d.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.wait_complete()).await.expect("seed check");
    let addr = e.listen_addr().unwrap();
    (e, d, addr)
}
/// Takes connections and never says a word.
async fn silent() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = l.accept().await {
            held.push(s);
        }
    });
    addr
}
/// A way to `behind` that hangs up on the first caller once `cut` bytes have come back to it.
async fn door(behind: SocketAddr, cut: usize) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let mut budget = cut;
        while let Ok((from, _)) = l.accept().await {
            let budget = std::mem::replace(&mut budget, usize::MAX);
            tokio::spawn(async move {
                let Ok(to) = TcpStream::connect(behind).await else { return };
                let ((mut cr, mut cw), (mut sr, mut sw)) = (from.into_split(), to.into_split());
                let up = tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut cr, &mut sw).await;
                });
                let (mut buf, mut sent) = (vec![0u8; 8 * 1024], 0);
                while sent < budget {
                    let n = sr.read(&mut buf).await.unwrap_or(0);
                    if n == 0 || cw.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    sent += n;
                }
                up.abort();
            });
        }
    });
    addr
}
/// An HTTP tracker that always answers with `peers` (IPv4). Returns its announce URL and how often it was asked.
async fn tracker(peers: Vec<SocketAddr>) -> (String, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/announce", l.local_addr().unwrap());
    let compact: Vec<u8> = peers
        .iter()
        .flat_map(|p| match p {
            SocketAddr::V4(v) => [v.ip().octets().to_vec(), v.port().to_be_bytes().to_vec()].concat(),
            SocketAddr::V6(_) => Vec::new(),
        })
        .collect();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let mut body = b"d8:intervali600e5:peers".to_vec();
            body.extend(bstr(&compact));
            body.push(b'e');
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    if s.read_buf(&mut head).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
                r.extend(body);
                let _ = s.write_all(&r).await;
            });
        }
    });
    (url, asked)
}
async fn downloads(h: &TorrentHandle, into: &Tmp, data: &[u8], what: &str) {
    tokio::time::timeout(Duration::from_secs(15), h.wait_complete()).await.unwrap_or_else(|_| panic!("{what}"));
    assert_eq!(std::fs::read(into.0.join("blob")).unwrap(), data);
}

#[tokio::test]
async fn a_peer_waiting_for_a_place_is_dialed_when_one_frees_up() {
    let data = content();
    let (_s, _sd, seed) = seeder(&data, "place-s").await;
    let ld = Tmp::new("place-l");
    let e = Engine::start(EngineConfig { max_peers_per_torrent: 2, ..cfg() }).await.unwrap();
    let h = e.add_torrent(&torrent(&data, &[]), &ld.0).await.unwrap();
    // two dead ends take both places; the one that matters is asked for last
    h.add_peer(silent().await);
    h.add_peer(silent().await);
    h.add_peer(seed);
    downloads(&h, &ld, &data, "the third peer was forgotten").await;
    assert!(h.stats().peers <= 2);
}

#[tokio::test]
async fn a_dropped_connection_is_dialed_again() {
    let data = content();
    let (_s, _sd, seed) = seeder(&data, "drop-s").await;
    let ld = Tmp::new("drop-l");
    let e = Engine::start(EngineConfig { peer_retry: Duration::from_millis(100), ..cfg() }).await.unwrap();
    let h = e.add_torrent(&torrent(&data, &[]), &ld.0).await.unwrap();
    h.add_peer(door(seed, 200_000).await);
    downloads(&h, &ld, &data, "nobody was dialed again after the line dropped").await;
}

#[tokio::test]
async fn every_tracker_tier_is_asked_not_only_the_first_that_answers() {
    let data = content();
    let (_s, _sd, seed) = seeder(&data, "tier-s").await;
    // the first tier answers, but knows nobody
    let ((empty, _), (full, _)) = (tracker(Vec::new()).await, tracker(vec![seed]).await);
    let ld = Tmp::new("tier-l");
    let e = Engine::start(cfg()).await.unwrap();
    let h = e.add_torrent(&torrent(&data, &[&empty, &full]), &ld.0).await.unwrap();
    downloads(&h, &ld, &data, "the second tier was never asked").await;
    let status = h.stats().tracker.expect("a status");
    assert_eq!((status.url.as_deref(), status.peers_returned), (Some(full.as_str()), 1), "{status:?}");
}

#[tokio::test]
async fn a_private_torrent_uses_one_tracker_at_a_time() {
    let data = content();
    let ((first, asked_first), (second, asked_second)) = (tracker(Vec::new()).await, tracker(Vec::new()).await);
    let ld = Tmp::new("private");
    let e = Engine::start(cfg()).await.unwrap();
    let _h = e.add_torrent(&build(&data, &[&first, &second], true), &ld.0).await.unwrap();
    for _ in 0..500 {
        if asked_first.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((asked_first.load(Ordering::SeqCst) > 0, asked_second.load(Ordering::SeqCst)), (true, 0));
}
