//! Attacks found by review, each kept as a test.
use rustorrent::engine::{Engine, EngineConfig, TorrentHandle};
use rustorrent::metainfo::Metainfo;
use rustorrent::peer::PeerConfig;
use rustorrent::tracker;
use sha1::{Digest, Sha1};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};

const PLEN: usize = 256 * 1024;

fn torrent(name: &str, content: &[u8]) -> Vec<u8> {
    let mut pieces = Vec::new();
    for c in content.chunks(PLEN) {
        pieces.extend_from_slice(&Sha1::digest(c));
    }
    let mut t = format!(
        "d4:infod6:lengthi{}e4:name{}:{name}12:piece lengthi{PLEN}e6:pieces{}:",
        content.len(),
        name.len(),
        pieces.len()
    )
    .into_bytes();
    t.extend(pieces);
    t.extend(b"ee");
    t
}

async fn seeder(tag: &str, cfg: EngineConfig) -> (Engine, TorrentHandle, [u8; 20], std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("tc-sec-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let data = vec![7u8; 4 * PLEN];
    std::fs::write(dir.join("blob"), &data).unwrap();
    let meta = torrent("blob", &data);
    let engine = Engine::start(cfg).await.unwrap();
    let h = engine.add_torrent(&meta, &dir).await.unwrap();
    h.wait_complete().await;
    let hash = h.info_hash();
    (engine, h, hash, dir)
}

fn local(peer: PeerConfig) -> EngineConfig {
    EngineConfig { listen: Some("127.0.0.1:0".parse().unwrap()), peer, ..Default::default() }
}

fn hello(hash: [u8; 20]) -> Vec<u8> {
    let mut m = b"\x13BitTorrent protocol\0\0\0\0\0\0\0\0".to_vec();
    m.extend(hash);
    m.extend([b'z'; 20]);
    m
}

/// Handshake, say we are interested, and wait to be unchoked.
async fn unchoked(engine: &Engine, hash: [u8; 20]) -> TcpStream {
    let sock = TcpSocket::new_v4().unwrap();
    sock.set_recv_buffer_size(16 * 1024).unwrap();
    let mut s = sock.connect(engine.listen_addr().unwrap()).await.unwrap();
    s.write_all(&hello(hash)).await.unwrap();
    s.write_all(&[0, 0, 0, 1, 2]).await.unwrap();
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !got.windows(5).any(|w| w == [0, 0, 0, 1, 1]) {
            assert!(s.read_buf(&mut got).await.unwrap() > 0);
        }
    })
    .await
    .expect("never unchoked");
    s
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_requests_and_never_reads_costs_little_and_is_dropped() {
    let peer = PeerConfig { idle_timeout: Duration::from_secs(2), ..Default::default() };
    let (engine, h, hash, dir) = seeder("flood", local(peer)).await;
    let mut s = unchoked(&engine, hash).await;
    let mut flood = Vec::new();
    for i in 0..3000u32 {
        flood.extend([0, 0, 0, 13, 6]);
        flood.extend((i % 4).to_be_bytes());
        flood.extend(0u32.to_be_bytes());
        flood.extend((128 * 1024u32).to_be_bytes());
    }
    s.write_all(&flood).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let buffered = h.stats().uploaded;
    assert!(buffered < 32 << 20, "read {} MiB for a peer that takes nothing", buffered >> 20);
    let end = Instant::now() + Duration::from_secs(10);
    while !h.peers().is_empty() {
        assert!(Instant::now() < end, "a peer that stopped reading still holds its slot");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(s);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn names_from_a_torrent_cannot_drive_the_terminal() {
    let t = torrent("a\u{1b}[2Jb\u{202e}gpj.exe", &[1; 10]);
    let m = Metainfo::parse(&t).unwrap();
    let shown = format!("{}{:?}", m.name, m.files[0].path);
    assert!(!m.name.chars().any(|c| c.is_control() || c == '\u{202e}'), "{shown:?}");
}

#[test]
fn a_tracker_cannot_drive_the_terminal() {
    let e = tracker::parse_http_body(b"d14:failure reason8:no\x1b[2Jpee").unwrap_err();
    assert!(!e.to_string().chars().any(char::is_control), "{:?}", e.to_string());
}

#[test]
fn a_torrent_cannot_name_a_side_file() {
    let t = torrent(&format!(".{}.parts", "0123456789abcdef".repeat(3).split_at(40).0), &[1; 10]);
    assert!(Metainfo::parse(&t).is_err());
}

/// A torrent must not be able to make us send requests of its choosing to services on this machine.
#[tokio::test]
async fn a_local_address_is_only_asked_to_announce() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let asked = tokio::spawn(async move { server.accept().await.map(|_| ()) });
    let p = tracker::AnnounceParams {
        info_hash: [1; 20],
        peer_id: [2; 20],
        port: 1,
        uploaded: 0,
        downloaded: 0,
        left: 0,
        event: tracker::Event::Started,
        num_want: 1,
        key: 1,
    };
    let r = tracker::announce(&format!("http://{addr}/admin/delete?all=1"), &p, Duration::from_secs(2)).await;
    assert!(r.is_err());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!asked.is_finished(), "a request reached the local service");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_address_cannot_take_every_slot() {
    let cfg = EngineConfig { max_inbound_per_ip: 2, ..local(PeerConfig::default()) };
    let (engine, h, hash, dir) = seeder("perip", cfg).await;
    let mut held = vec![unchoked(&engine, hash).await, unchoked(&engine, hash).await];
    let mut third = TcpStream::connect(engine.listen_addr().unwrap()).await.unwrap();
    let _ = third.write_all(&hello(hash)).await;
    let mut got = [0u8; 68];
    let refused = tokio::time::timeout(Duration::from_secs(5), third.read_exact(&mut got)).await;
    assert!(matches!(refused, Ok(Err(_))), "{refused:?}");
    held.pop();
    let end = Instant::now() + Duration::from_secs(10);
    while h.peers().len() > 1 {
        assert!(Instant::now() < end);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    held.push(unchoked(&engine, hash).await); // the freed share can be used again
    let _ = std::fs::remove_dir_all(dir);
}
