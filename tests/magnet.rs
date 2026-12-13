use sha1::{Digest, Sha1};
#[path = "common/fake_dht.rs"]
mod fake_dht;
use rustorrent::bencode::{self, Value};
use rustorrent::dht::DhtConfig;
use rustorrent::engine::{Engine, EngineConfig, EngineError, State, TorrentHandle};
use rustorrent::ext::{self, MetadataError};
use rustorrent::metainfo::Metainfo;
use rustorrent::wire::{Handshake, Message};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}
fn make_torrent(content: &[u8], announce: Option<&str>, private: bool) -> Vec<u8> {
    let plen = 32 * 1024;
    let mut pieces = Vec::new();
    for c in content.chunks(plen) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    let mut t = b"d".to_vec();
    if let Some(a) = announce {
        t.extend(b"8:announce");
        t.extend(bstr(a.as_bytes()));
    }
    t.extend(b"4:infod6:lengthi");
    t.extend(content.len().to_string().bytes());
    t.extend(b"e4:name4:blob12:piece lengthi32768e6:pieces");
    t.extend(bstr(&pieces));
    if private {
        t.extend(b"7:privatei1e");
    }
    t.extend(b"ee");
    t
}
fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * 29) ^ (i >> 6)) as u8).collect()
}
fn hex(h: &[u8; 20]) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}
struct Tmp(std::path::PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-mag-{tag}-{}", std::process::id()));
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
        tracker_min_interval: Duration::from_millis(100),
        tracker_retry: Duration::from_millis(100),
        tracker_timeout: Duration::from_secs(2),
        dht_retry: Duration::from_millis(200),
        dht_interval: Duration::from_millis(500),
        metadata_timeout: Duration::from_secs(15),
        connect_timeout: Duration::from_secs(2),
        ..Default::default()
    }
}
fn dht_cfg(bootstrap: Vec<String>) -> Option<DhtConfig> {
    Some(DhtConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        bootstrap,
        query_timeout: Duration::from_millis(400),
        ..Default::default()
    })
}
async fn done(h: &TorrentHandle) {
    tokio::time::timeout(Duration::from_secs(20), h.wait_complete()).await.expect("download timed out");
}
async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..800 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for: {what}");
}
async fn seeded(engine: &Engine, torrent: &[u8], data: &[u8], tag: &str) -> (TorrentHandle, Tmp) {
    let d = Tmp::new(tag);
    std::fs::write(d.0.join("blob"), data).unwrap();
    let h = engine.add_torrent(torrent, &d.0).await.unwrap();
    done(&h).await;
    (h, d)
}

#[tokio::test]
async fn magnet_with_explicit_peer_downloads_everything() {
    let data = content(600_000);
    let torrent = make_torrent(&data, None, false);
    let hash = Metainfo::parse(&torrent).unwrap().info_hash;
    let seeder = Engine::start(cfg()).await.unwrap();
    let (_s, _sd) = seeded(&seeder, &torrent, &data, "xs").await;
    let leecher = Engine::start(cfg()).await.unwrap();
    let ld = Tmp::new("xl");
    let uri = format!("magnet:?xt=urn:btih:{}&dn=ignored&x.pe={}", hex(&hash), seeder.listen_addr().unwrap());
    let l = leecher.add_magnet(&uri, &ld.0).await.unwrap();
    assert_eq!(l.name(), "blob", "the name comes from the verified metadata, not from dn");
    done(&l).await;
    assert_eq!(std::fs::read(ld.0.join("blob")).unwrap(), data);
    assert_eq!(l.info_hash(), hash);
    // adding the same magnet again is a duplicate
    assert!(matches!(leecher.add_magnet(&uri, &ld.0).await, Err(EngineError::Duplicate)));
}

#[tokio::test]
async fn magnet_found_through_the_dht_alone() {
    let data = content(400_000);
    let torrent = make_torrent(&data, None, false);
    let hash = Metainfo::parse(&torrent).unwrap().info_hash;
    let seeder = Engine::start(EngineConfig { dht: dht_cfg(vec![]), ..cfg() }).await.unwrap();
    // a few bystander DHT nodes make it a real (small) network
    let hub = seeder.dht().unwrap().local_addr().to_string();
    let mut extra = Vec::new();
    for _ in 0..4 {
        let e = Engine::start(EngineConfig { dht: dht_cfg(vec![hub.clone()]), ..cfg() }).await.unwrap();
        extra.push(e);
    }
    let (_s, _sd) = seeded(&seeder, &torrent, &data, "ds").await;
    let leecher = Engine::start(EngineConfig { dht: dht_cfg(vec![hub.clone()]), ..cfg() }).await.unwrap();
    let ld = Tmp::new("dl");
    let l = leecher.add_magnet(&format!("magnet:?xt=urn:btih:{}", hex(&hash)), &ld.0).await.expect("metadata via DHT");
    done(&l).await;
    assert_eq!(std::fs::read(ld.0.join("blob")).unwrap(), data);
    assert!(l.stats().dht_peers > 0 || l.stats().peers > 0);
}

/// Tiny tracker that remembers announced peers and returns them to the next asker.
async fn tracker() -> (SocketAddr, Arc<Mutex<Vec<SocketAddr>>>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let peers: Arc<Mutex<Vec<SocketAddr>>> = Arc::default();
    let p2 = peers.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            let peers = p2.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut got = 0;
                while !buf[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = s.read(&mut buf[got..]).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    got += n;
                }
                let head = String::from_utf8_lossy(&buf[..got]).to_string();
                let port: u16 = head.split("port=").nth(1).unwrap().split(['&', ' ']).next().unwrap().parse().unwrap();
                let me = SocketAddr::new("127.0.0.1".parse().unwrap(), port);
                let body = {
                    let mut g = peers.lock().unwrap();
                    let mut b = b"d8:intervali1e5:peers".to_vec();
                    let others: Vec<u8> = g
                        .iter()
                        .filter(|a| **a != me && a.port() != 0)
                        .flat_map(|a| [127, 0, 0, 1, (a.port() >> 8) as u8, a.port() as u8])
                        .collect();
                    b.extend(bstr(&others));
                    b.push(b'e');
                    if port != 0 && !g.contains(&me) {
                        g.push(me);
                    }
                    b
                };
                let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
                r.extend(body);
                let _ = s.write_all(&r).await;
            });
        }
    });
    (addr, peers)
}

#[tokio::test]
async fn magnet_found_through_a_tracker_alone() {
    let data = content(300_000);
    let (taddr, _) = tracker().await;
    let url = format!("http://{taddr}/announce");
    let torrent = make_torrent(&data, Some(&url), false);
    let hash = Metainfo::parse(&torrent).unwrap().info_hash;
    let seeder = Engine::start(cfg()).await.unwrap();
    let (_s, _sd) = seeded(&seeder, &torrent, &data, "ts").await;
    tokio::time::sleep(Duration::from_millis(400)).await; // let the seeder announce
    let leecher = Engine::start(cfg()).await.unwrap();
    let ld = Tmp::new("tl");
    let uri = format!("magnet:?xt=urn:btih:{}&tr={}", hex(&hash), url.replace(':', "%3A").replace('/', "%2F"));
    let l = leecher.add_magnet(&uri, &ld.0).await.expect("metadata via tracker");
    done(&l).await;
    assert_eq!(std::fs::read(ld.0.join("blob")).unwrap(), data);
    // the magnet's tracker carried over into the new torrent
    until("leecher announces too", || l.stats().tracker.is_some_and(|t| t.url.is_some())).await;
}

#[tokio::test]
async fn bad_magnets_and_dead_swarms_fail_cleanly() {
    let e = Engine::start(EngineConfig { metadata_timeout: Duration::from_millis(800), ..cfg() }).await.unwrap();
    let d = Tmp::new("bad");
    assert!(matches!(e.add_magnet("http://example.com/x.torrent", &d.0).await, Err(EngineError::Magnet(_))));
    assert!(matches!(e.add_magnet("magnet:?dn=nohash", &d.0).await, Err(EngineError::Magnet(_))));
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };
    let t = std::time::Instant::now();
    let r = e.add_magnet(&format!("magnet:?xt=urn:btih:{}&x.pe={dead}", "ab".repeat(20)), &d.0).await;
    assert!(matches!(r, Err(EngineError::Metadata(_))), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(e.torrents().is_empty(), "a failed magnet leaves nothing behind");
}

// ---------------------------------------------------------------- hostile metadata peers

#[derive(Clone, Copy)]
enum Evil {
    /// Correct size, wrong bytes.
    Garbage,
    /// Claims an enormous metadata size.
    HugeSize,
    /// No extension bit in the handshake.
    NoExtensions,
    /// Replies with a reject to every request.
    Rejects,
    /// Sends a data piece of the wrong length.
    ShortPiece,
}
async fn evil_peer(io: tokio::io::DuplexStream, hash: [u8; 20], how: Evil) {
    let (mut rd, mut wr) = tokio::io::split(io);
    let mut hs = [0u8; 68];
    rd.read_exact(&mut hs).await.unwrap();
    let mut mine = Handshake::new(hash, [0xEE; 20]);
    if matches!(how, Evil::NoExtensions) {
        mine.reserved = [0; 8];
    }
    wr.write_all(&mine.encode()).await.unwrap();
    if matches!(how, Evil::NoExtensions) {
        return;
    }
    let size: usize = if matches!(how, Evil::HugeSize) { 1 << 40 } else { 20_000 };
    let h = bencode::encode(&Value::Dict(vec![
        (b"m", Value::Dict(vec![(b"ut_metadata", Value::Int(3))])),
        (b"metadata_size", Value::Int(size as i64)),
    ]));
    let mut out = Vec::new();
    Message::Extended { id: 0, payload: &h }.encode_into(&mut out);
    wr.write_all(&out).await.unwrap();
    let mut buf = Vec::new();
    loop {
        let mut chunk = [0u8; 4096];
        let n = rd.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut pos = 0;
        while let Ok(Some((m, used))) = Message::decode(&buf[pos..]) {
            pos += used;
            if let Message::Extended { id: 3, payload } = m {
                if let Some(ext::MetaMsg::Request(p)) = ext::parse_metadata_msg(payload) {
                    let reply = match how {
                        Evil::Rejects => ext::encode_reject(p),
                        Evil::ShortPiece => {
                            let mut r = ext::encode_data_header(p, size);
                            r.extend_from_slice(&[7u8; 100]);
                            r
                        }
                        _ => {
                            let len = if p == 1 { size - 16384 } else { 16384 };
                            let mut r = ext::encode_data_header(p, size);
                            r.extend(std::iter::repeat_n(0x5Au8, len));
                            r
                        }
                    };
                    let mut o = Vec::new();
                    Message::Extended { id: 1, payload: &reply }.encode_into(&mut o);
                    if wr.write_all(&o).await.is_err() {
                        return;
                    }
                }
            }
        }
        buf.drain(..pos);
    }
}

#[tokio::test]
async fn hostile_metadata_peers_are_rejected() {
    let hash = [0x11u8; 20];
    for (how, check) in [
        (Evil::Garbage, "BadHash"),
        (Evil::HugeSize, "Protocol"),
        (Evil::NoExtensions, "NoExtensions"),
        (Evil::Rejects, "Rejected"),
        (Evil::ShortPiece, "Protocol"),
    ] {
        let (a, b) = tokio::io::duplex(1 << 20);
        tokio::spawn(evil_peer(b, hash, how));
        let r = tokio::time::timeout(Duration::from_secs(5), ext::fetch_metadata_from(a, hash, [1; 20]))
            .await
            .expect("must not hang");
        let name = match &r {
            Err(MetadataError::BadHash) => "BadHash",
            Err(MetadataError::Protocol(_)) => "Protocol",
            Err(MetadataError::NoExtensions) => "NoExtensions",
            Err(MetadataError::Rejected) => "Rejected",
            other => panic!("{check}: unexpected {other:?}"),
        };
        assert_eq!(name, check);
    }
    // a peer for the wrong torrent
    let (a, b) = tokio::io::duplex(1 << 20);
    tokio::spawn(evil_peer(b, [0x22; 20], Evil::Garbage));
    assert!(matches!(ext::fetch_metadata_from(a, hash, [1; 20]).await, Err(MetadataError::InfoHashMismatch)));
}

#[tokio::test]
async fn engine_serves_metadata_correctly_and_refuses_bad_requests() {
    let data = content(100_000);
    let torrent = make_torrent(&data, None, false);
    let meta = Metainfo::parse(&torrent).unwrap();
    let seeder = Engine::start(cfg()).await.unwrap();
    let (_s, _sd) = seeded(&seeder, &torrent, &data, "sv").await;
    let mut c = TcpStream::connect(seeder.listen_addr().unwrap()).await.unwrap();
    c.write_all(&Handshake::new(meta.info_hash, [0xCC; 20]).encode()).await.unwrap();
    let mut buf = Vec::new();
    let mut their_hs = false;
    let mut ext_hs = None;
    let mut replies: Vec<Vec<u8>> = Vec::new();
    let mut sent = false;
    for _ in 0..200 {
        let mut chunk = [0u8; 8192];
        let n =
            tokio::time::timeout(Duration::from_secs(3), c.read(&mut chunk)).await.expect("server stalled").unwrap();
        assert!(n > 0, "server closed the connection");
        buf.extend_from_slice(&chunk[..n]);
        if !their_hs && buf.len() >= 68 {
            their_hs = true;
            buf.drain(..68);
        }
        let mut pos = 0;
        if their_hs {
            while let Ok(Some((m, used))) = Message::decode(&buf[pos..]) {
                pos += used;
                if let Message::Extended { id, payload } = m {
                    if id == 0 {
                        ext_hs = ext::parse_handshake(payload);
                    } else {
                        replies.push(payload.to_vec());
                    }
                }
            }
        }
        buf.drain(..pos);
        if let (Some(e), false) = (ext_hs, sent) {
            sent = true;
            assert_eq!(e.metadata_size, Some(meta.info_bytes.len()));
            let id = e.ut_metadata.unwrap();
            let mut o = Vec::new();
            // first say which id we want replies on; without this the server cannot address us
            let mine = bencode::encode(&Value::Dict(vec![(b"m", Value::Dict(vec![(b"ut_metadata", Value::Int(5))]))]));
            Message::Extended { id: 0, payload: &mine }.encode_into(&mut o);
            for p in [0u32, 9999, u32::MAX] {
                Message::Extended { id, payload: &ext::encode_request(p) }.encode_into(&mut o);
            }
            Message::Extended { id, payload: b"garbage" }.encode_into(&mut o); // ignored, not fatal
            Message::Extended { id: 77, payload: b"d1:ai1ee" }.encode_into(&mut o); // unknown extension: ignored
            c.write_all(&o).await.unwrap();
        }
        if replies.len() == 3 {
            break;
        }
    }
    assert_eq!(replies.len(), 3);
    match ext::parse_metadata_msg(&replies[0]) {
        Some(ext::MetaMsg::Data { piece: 0, total, data }) => {
            assert_eq!(total, meta.info_bytes.len());
            assert_eq!(data, &meta.info_bytes[..data.len()]);
        }
        o => panic!("{o:?}"),
    }
    assert_eq!(ext::parse_metadata_msg(&replies[1]), Some(ext::MetaMsg::Reject(9999)));
    assert_eq!(ext::parse_metadata_msg(&replies[2]), Some(ext::MetaMsg::Reject(u32::MAX)));
}

#[tokio::test]
async fn private_torrents_stay_off_the_dht_but_public_ones_do_not() {
    let (data_a, data_b) = (content(50_000), content(60_000));
    let public = make_torrent(&data_a, None, false);
    let private = make_torrent(&data_b, None, true);
    let (hp, hq) = (Metainfo::parse(&public).unwrap().info_hash, Metainfo::parse(&private).unwrap().info_hash);
    let observer = Engine::start(EngineConfig { dht: dht_cfg(vec![]), ..cfg() }).await.unwrap();
    let hub = observer.dht().unwrap().local_addr().to_string();
    let node = Engine::start(EngineConfig { dht: dht_cfg(vec![hub]), ..cfg() }).await.unwrap();
    let (a, _da) = seeded(&node, &public, &data_a, "pa").await;
    let (b, _db) = seeded(&node, &private, &data_b, "pb").await;
    let port = node.listen_addr().unwrap().port();
    let want: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let obs = observer.dht().unwrap().clone();
    until("public torrent announced", || obs.stored_peers(&hp).contains(&want)).await;
    tokio::time::sleep(Duration::from_millis(600)).await; // plenty of time for a (wrong) private announce
    assert!(obs.stored_peers(&hq).is_empty(), "private torrent leaked to the DHT");
    assert_eq!(b.stats().dht_peers, 0);
    assert_eq!(a.stats().state, State::Seeding);
}

/// A DHT that knows the seeder but also a silent node, so a lookup lasts as long as `query_timeout` (10 s).
async fn slow_dht(seeder: std::net::SocketAddr) -> (fake_dht::FakeNode, Option<DhtConfig>) {
    let router = fake_dht::node(Duration::ZERO, 1, None, Some(seeder)).await;
    let dht = DhtConfig { query_timeout: Duration::from_secs(10), ..dht_cfg(vec![router.addr.to_string()]).unwrap() };
    (router, Some(dht))
}

#[tokio::test]
async fn a_torrent_dials_dht_peers_while_the_lookup_is_still_running() {
    let data = content(300_000);
    let torrent = make_torrent(&data, None, false);
    let seeder = Engine::start(cfg()).await.unwrap();
    let (_s, _sd) = seeded(&seeder, &torrent, &data, "early-s").await;
    let (_router, dht) = slow_dht(seeder.listen_addr().unwrap()).await;
    let leecher = Engine::start(EngineConfig { dht, ..cfg() }).await.unwrap();
    let ld = Tmp::new("early-l");
    let h = leecher.add_torrent(&torrent, &ld.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), h.wait_complete()).await.expect("waited for the lookup to end");
}

#[tokio::test]
async fn a_magnet_link_dials_dht_peers_while_the_lookup_is_still_running() {
    let data = content(300_000);
    let torrent = make_torrent(&data, None, false);
    let hash = Metainfo::parse(&torrent).unwrap().info_hash;
    let seeder = Engine::start(cfg()).await.unwrap();
    let (_s, _sd) = seeded(&seeder, &torrent, &data, "earlym-s").await;
    let (_router, dht) = slow_dht(seeder.listen_addr().unwrap()).await;
    let leecher = Engine::start(EngineConfig { dht, ..cfg() }).await.unwrap();
    let ld = Tmp::new("earlym-l");
    let uri = format!("magnet:?xt=urn:btih:{}", hex(&hash));
    let l = tokio::time::timeout(Duration::from_secs(5), leecher.add_magnet(&uri, &ld.0))
        .await
        .expect("waited for the lookup to end")
        .unwrap();
    done(&l).await;
}
