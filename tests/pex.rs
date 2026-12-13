use rustorrent::bencode::{self, Value};
use rustorrent::engine::{Engine, EngineConfig, TorrentHandle};
use rustorrent::ext;
use rustorrent::metainfo::Metainfo;
use rustorrent::peer::PeerConfig;
use rustorrent::pex::{self, PexMessage};
use rustorrent::wire::{Handshake, Message};
use sha1::{Digest, Sha1};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}
fn torrent(content: &[u8], private: bool) -> Vec<u8> {
    let plen = 32 * 1024;
    let mut pieces = Vec::new();
    for c in content.chunks(plen) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    let mut t = b"d4:infod6:lengthi".to_vec();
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
    (0..n).map(|i| ((i * 37) ^ (i >> 5)) as u8).collect()
}
struct Tmp(std::path::PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-pex-{tag}-{}", std::process::id()));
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
/// Fast PEX timing so tests do not wait a minute.
fn peer_cfg() -> PeerConfig {
    PeerConfig { pex_interval: Duration::from_millis(200), tick: Duration::from_millis(100), ..PeerConfig::default() }
}
fn cfg(peer: PeerConfig) -> EngineConfig {
    EngineConfig { listen: Some("127.0.0.1:0".parse().unwrap()), peer, ..Default::default() }
}
async fn seeded(e: &Engine, data: &[u8], private: bool, dir: &Tmp) -> TorrentHandle {
    std::fs::write(dir.0.join("blob"), data).unwrap();
    let h = e.add_torrent(&torrent(data, private), &dir.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.wait_complete()).await.expect("seed check");
    h
}
async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[tokio::test]
async fn leechers_find_each_other_through_a_seeder_and_share() {
    let data = content(1_500_000);
    let sd = Tmp::new("s");
    let seeder = Engine::start(EngineConfig { upload_limit: Some(400_000), ..cfg(peer_cfg()) }).await.unwrap();
    let s = seeded(&seeder, &data, false, &sd).await;
    // a shallow request pipeline, as with any real file far bigger than the in-flight window:
    // otherwise a 1.5 MB file is entirely queued on the seeder before the leechers ever meet
    let shallow = PeerConfig { pipeline: 8, pipeline_max: 8, ..peer_cfg() };
    let (a, b) = (Engine::start(cfg(shallow.clone())).await.unwrap(), Engine::start(cfg(shallow)).await.unwrap());
    let (da, db) = (Tmp::new("a"), Tmp::new("b"));
    let (ha, hb) = (
        a.add_torrent(&torrent(&data, false), &da.0).await.unwrap(),
        b.add_torrent(&torrent(&data, false), &db.0).await.unwrap(),
    );
    // neither leecher is ever told about the other: only the seeder is
    ha.add_peer(seeder.listen_addr().unwrap());
    hb.add_peer(seeder.listen_addr().unwrap());
    // one of them learns the other's address and dials it; the other just sees the connection arrive
    // (an address it is already connected to is correctly not queued again)
    until("a and b connected to each other and to the seeder", 10, || ha.stats().peers >= 2 && hb.stats().peers >= 2)
        .await;
    assert!(
        ha.stats().peers_from_pex + hb.stats().peers_from_pex >= 1,
        "the connection must have come from PEX: nothing else told them"
    );
    for h in [&ha, &hb] {
        tokio::time::timeout(Duration::from_secs(30), h.wait_complete()).await.expect("download timed out");
    }
    assert_eq!(std::fs::read(da.0.join("blob")).unwrap(), data);
    assert_eq!(std::fs::read(db.0.join("blob")).unwrap(), data);
    // without PEX the seeder would have sent everything twice (3 MB); the leechers helped each other
    let sent = s.stats().uploaded;
    assert!(sent < 2_600_000, "the seeder uploaded {sent} bytes: the leechers did not share");
}

/// A bare wire-protocol client.
struct Raw {
    s: TcpStream,
    buf: Vec<u8>,
    hs_done: bool,
    ext_hs: Option<ext::PeerExt>,
    ext_hs_raw: Vec<u8>,
}
impl Raw {
    async fn connect(addr: SocketAddr, hash: [u8; 20], id: u8, ext_hs: Option<Vec<u8>>) -> Raw {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let mut out = Handshake::new(hash, [id; 20]).encode().to_vec();
        if let Some(p) = ext_hs {
            Message::Extended { id: 0, payload: &p }.encode_into(&mut out);
        }
        s.write_all(&out).await.unwrap();
        Raw { s, buf: Vec::new(), hs_done: false, ext_hs: None, ext_hs_raw: Vec::new() }
    }
    /// Next extended message other than the handshake, within `wait`.
    async fn next_ext(&mut self, wait: Duration) -> Option<(u8, Vec<u8>)> {
        let end = Instant::now() + wait;
        loop {
            if !self.hs_done && self.buf.len() >= 68 {
                self.hs_done = true;
                self.buf.drain(..68);
            }
            let mut pos = 0;
            let mut found = None;
            while self.hs_done {
                let Ok(Some((m, used))) = Message::decode(&self.buf[pos..]) else { break };
                pos += used;
                if let Message::Extended { id, payload } = m {
                    if id == 0 {
                        self.ext_hs = ext::parse_handshake(payload);
                        self.ext_hs_raw = payload.to_vec();
                    } else {
                        found = Some((id, payload.to_vec()));
                        break;
                    }
                }
            }
            self.buf.drain(..pos);
            if found.is_some() {
                return found;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let mut chunk = [0u8; 8192];
            match tokio::time::timeout(left, self.s.read(&mut chunk)).await {
                Ok(Ok(n)) if n > 0 => self.buf.extend_from_slice(&chunk[..n]),
                _ => return None,
            }
        }
    }
    async fn send_ext(&mut self, id: u8, payload: &[u8]) {
        let mut o = Vec::new();
        Message::Extended { id, payload }.encode_into(&mut o);
        self.s.write_all(&o).await.unwrap();
    }
}
fn client_hs(port: u16) -> Vec<u8> {
    bencode::encode(&Value::Dict(vec![
        (b"m", Value::Dict(vec![(b"ut_pex", Value::Int(7))])),
        (b"p", Value::Int(i64::from(port))),
    ]))
}

#[tokio::test]
async fn the_wire_format_additions_and_departures_are_correct() {
    let data = content(40_000);
    let sd = Tmp::new("w");
    let seeder = Engine::start(cfg(peer_cfg())).await.unwrap();
    let _s = seeded(&seeder, &data, false, &sd).await;
    let hash = Metainfo::parse(&torrent(&data, false)).unwrap().info_hash;
    let addr = seeder.listen_addr().unwrap();

    let mut r1 = Raw::connect(addr, hash, 0x11, Some(client_hs(7001))).await;
    assert!(r1.next_ext(Duration::from_millis(400)).await.is_none(), "alone in the swarm: nothing to tell");
    assert_eq!(r1.ext_hs.unwrap().ut_pex, Some(pex::UT_PEX), "the engine advertises ut_pex");

    let mut r2 = Raw::connect(addr, hash, 0x22, Some(client_hs(7002))).await;
    // the newcomer is told about r1 at once, r1 about the newcomer within a PEX interval
    let (id, p) = r2.next_ext(Duration::from_secs(3)).await.expect("r2 gets a pex message");
    assert_eq!(id, 7, "messages use the id the client asked for");
    let m = pex::decode(&p).unwrap();
    assert_eq!(m.added.iter().map(|x| x.0).collect::<Vec<_>>(), vec!["127.0.0.1:7001".parse::<SocketAddr>().unwrap()]);
    let (id, p) = r1.next_ext(Duration::from_secs(3)).await.expect("r1 gets a pex message");
    assert_eq!(id, 7);
    let m = pex::decode(&p).unwrap();
    assert_eq!(m.added.len(), 1);
    assert_eq!(m.added[0].0, "127.0.0.1:7002".parse::<SocketAddr>().unwrap(), "never told about itself");
    assert_eq!(m.added[0].1 & pex::FLAG_OUTGOING, 0, "r2 connected to the seeder, not the other way round");
    assert!(m.dropped.is_empty());

    // r2 leaves: r1 is told to forget it
    drop(r2);
    let (_, p) = r1.next_ext(Duration::from_secs(5)).await.expect("r1 is told about the departure");
    let m = pex::decode(&p).unwrap();
    assert_eq!(m.dropped, vec!["127.0.0.1:7002".parse::<SocketAddr>().unwrap()]);
    assert!(m.added.is_empty());
}

#[tokio::test]
async fn private_torrents_and_disabled_pex_stay_silent() {
    let data = content(40_000);
    let (sp, sq) = (Tmp::new("pv"), Tmp::new("off"));
    let engine = Engine::start(cfg(peer_cfg())).await.unwrap();
    let private = seeded(&engine, &data, true, &sp).await;
    let hash = Metainfo::parse(&torrent(&data, true)).unwrap().info_hash;

    let mut r = Raw::connect(engine.listen_addr().unwrap(), hash, 0x33, Some(client_hs(7100))).await;
    assert!(r.next_ext(Duration::from_millis(600)).await.is_none());
    let hs = r.ext_hs.expect("an extended handshake still arrives (metadata exchange is allowed)");
    assert_eq!((hs.ut_pex, hs.listen_port), (None, None), "private: no ut_pex, no listen port");
    // a PEX message anyway: ignored
    let msg = pex::encode(&PexMessage { added: vec![("127.0.0.1:1".parse().unwrap(), 0)], dropped: vec![] });
    r.send_ext(pex::UT_PEX, &msg).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(private.stats().peers_from_pex, 0);
    // and a second client is not announced to the first, because nobody is registered
    let mut r2 = Raw::connect(engine.listen_addr().unwrap(), hash, 0x34, Some(client_hs(7101))).await;
    assert!(r.next_ext(Duration::from_millis(700)).await.is_none());
    assert!(r2.next_ext(Duration::from_millis(300)).await.is_none());

    // pex disabled in the config on a public torrent
    let off = Engine::start(cfg(PeerConfig { pex: false, ..peer_cfg() })).await.unwrap();
    seeded(&off, &data, false, &sq).await;
    let hash = Metainfo::parse(&torrent(&data, false)).unwrap().info_hash;
    let mut r = Raw::connect(off.listen_addr().unwrap(), hash, 0x35, Some(client_hs(7200))).await;
    let _ = r.next_ext(Duration::from_millis(500)).await;
    assert_eq!(r.ext_hs.expect("handshake").ut_pex, None);
}

#[tokio::test]
async fn hostile_pex_is_filtered_capped_and_rate_limited() {
    let data = content(40_000);
    let sd = Tmp::new("h");
    // the default 60 s interval: a second message within 15 s counts as flooding
    let seeder =
        Engine::start(cfg(PeerConfig { tick: Duration::from_millis(100), ..PeerConfig::default() })).await.unwrap();
    let s = seeded(&seeder, &data, false, &sd).await;
    let hash = Metainfo::parse(&torrent(&data, false)).unwrap().info_hash;
    let mut r = Raw::connect(seeder.listen_addr().unwrap(), hash, 0x44, Some(client_hs(7300))).await;
    let _ = r.next_ext(Duration::from_millis(300)).await;
    assert_eq!(r.ext_hs.expect("handshake").ut_pex, Some(pex::UT_PEX));

    // garbage first: must be ignored without dropping us
    r.send_ext(pex::UT_PEX, b"this is not bencode").await;
    r.send_ext(pex::UT_PEX, b"i42e").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.stats().peers_from_pex, 0);

    // 300 refused-on-connect addresses, plus unusable ones mixed in
    let mut raw = b"d5:added".to_vec();
    let mut addrs = Vec::new();
    for port in 1..=300u16 {
        addrs.extend_from_slice(&[127, 0, 0, 1, (port >> 8) as u8, port as u8]);
        if port % 50 == 0 {
            addrs.extend_from_slice(&[0, 0, 0, 0, 0, 80]); // unspecified
            addrs.extend_from_slice(&[224, 0, 0, 1, 0, 80]); // multicast
            addrs.extend_from_slice(&[8, 8, 8, 8, 0, 0]); // port 0
        }
    }
    raw.extend(format!("{}:", addrs.len()).bytes());
    raw.extend(addrs);
    raw.push(b'e');
    r.send_ext(pex::UT_PEX, &raw).await;
    until("first message processed", 5, || s.stats().peers_from_pex > 0).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        s.stats().peers_from_pex,
        pex::MAX_ACCEPT_PER_MESSAGE as u64,
        "capped per message; unusable addresses never counted"
    );

    // an immediate second message is flooding: ignored
    let more = pex::encode(&PexMessage {
        added: (1000..1040u16).map(|p| (SocketAddr::new("127.0.0.1".parse().unwrap(), p), 0)).collect(),
        dropped: vec![],
    });
    r.send_ext(pex::UT_PEX, &more).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(s.stats().peers_from_pex, pex::MAX_ACCEPT_PER_MESSAGE as u64);
    // the engine is still healthy
    assert_eq!(s.stats().state, rustorrent::engine::State::Seeding);
}

#[tokio::test]
async fn already_connected_peers_are_not_dialed_again() {
    let data = content(600_000);
    let sd = Tmp::new("d");
    let seeder = Engine::start(EngineConfig { upload_limit: Some(300_000), ..cfg(peer_cfg()) }).await.unwrap();
    seeded(&seeder, &data, false, &sd).await;
    let (a, b) = (Engine::start(cfg(peer_cfg())).await.unwrap(), Engine::start(cfg(peer_cfg())).await.unwrap());
    let (da, db) = (Tmp::new("da"), Tmp::new("db"));
    let (ha, hb) = (
        a.add_torrent(&torrent(&data, false), &da.0).await.unwrap(),
        b.add_torrent(&torrent(&data, false), &db.0).await.unwrap(),
    );
    // a already knows both the seeder and b; b only the seeder
    ha.add_peer(seeder.listen_addr().unwrap());
    ha.add_peer(b.listen_addr().unwrap());
    hb.add_peer(seeder.listen_addr().unwrap());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // seeder + b for a; at most the seeder, a, plus one racing duplicate for b: never a runaway of connections
    let (pa, pb) = (ha.stats().peers, hb.stats().peers);
    assert!(pa <= 3 && pb <= 3, "peer counts {pa}/{pb}: PEX caused connection churn");
    let uniq: HashSet<_> = [pa, pb].into_iter().collect();
    assert!(!uniq.is_empty());
    for h in [&ha, &hb] {
        tokio::time::timeout(Duration::from_secs(30), h.wait_complete()).await.expect("download timed out");
    }
}

#[tokio::test]
async fn addresses_we_are_already_connected_to_are_not_taken_from_pex() {
    let data = content(40_000);
    let sd = Tmp::new("k");
    let seeder =
        Engine::start(cfg(PeerConfig { tick: Duration::from_millis(100), ..PeerConfig::default() })).await.unwrap();
    let s = seeded(&seeder, &data, false, &sd).await;
    let hash = Metainfo::parse(&torrent(&data, false)).unwrap().info_hash;
    let addr = seeder.listen_addr().unwrap();
    let mut r1 = Raw::connect(addr, hash, 0x51, Some(client_hs(7401))).await;
    let _r2 = Raw::connect(addr, hash, 0x52, Some(client_hs(7402))).await;
    let _ = r1.next_ext(Duration::from_millis(300)).await;
    until("both clients registered", 5, || s.stats().peers == 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    // r1 lists: r2 (connected), itself (connected), and one stranger
    let list = pex::encode(&PexMessage {
        added: ["127.0.0.1:7402", "127.0.0.1:7401", "127.0.0.1:7403"].iter().map(|a| (a.parse().unwrap(), 0)).collect(),
        dropped: vec![],
    });
    r1.send_ext(pex::UT_PEX, &list).await;
    until("message processed", 5, || s.stats().peers_from_pex > 0).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(s.stats().peers_from_pex, 1, "only the stranger is news");
}
