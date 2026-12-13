use rustorrent::engine::{Engine, EngineConfig, TorrentHandle};
use rustorrent::metainfo::Metainfo;
use rustorrent::peer::PeerConfig;
use rustorrent::wire::{Handshake, Message};
use sha1::{Digest, Sha1};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MB: u64 = 1_000_000;

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}
fn torrent(name: &str, content: &[u8]) -> Vec<u8> {
    let plen = 32 * 1024;
    let mut pieces = Vec::new();
    for c in content.chunks(plen) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    let mut t = b"d4:infod6:lengthi".to_vec();
    t.extend(content.len().to_string().bytes());
    t.extend(b"e4:name");
    t.extend(bstr(name.as_bytes()));
    t.extend(b"12:piece lengthi32768e6:pieces");
    t.extend(bstr(&pieces));
    t.extend(b"ee");
    t
}
fn content(n: usize, seed: usize) -> Vec<u8> {
    (0..n).map(|i| (((i + seed) * 31) ^ (i >> 7) ^ seed) as u8).collect()
}
struct Tmp(std::path::PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-lim-{tag}-{}", std::process::id()));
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
    EngineConfig { listen: Some("127.0.0.1:0".parse().unwrap()), ..Default::default() }
}
async fn seed(e: &Engine, name: &str, data: &[u8], dir: &Tmp) -> TorrentHandle {
    std::fs::write(dir.0.join(name), data).unwrap();
    let h = e.add_torrent(&torrent(name, data), &dir.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.wait_complete()).await.expect("seed check");
    h
}
async fn finish(h: &TorrentHandle) -> Duration {
    let t = Instant::now();
    tokio::time::timeout(Duration::from_secs(40), h.wait_complete()).await.expect("download timed out");
    t.elapsed()
}
fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

#[tokio::test]
async fn upload_limit_caps_the_seeders_speed() {
    let data = content(3_000_000, 1);
    let sd = Tmp::new("up-s");
    let ld = Tmp::new("up-l");
    let seeder = Engine::start(EngineConfig { upload_limit: Some(MB * 3 / 2), ..cfg() }).await.unwrap();
    seed(&seeder, "f", &data, &sd).await;
    let leecher = Engine::start(cfg()).await.unwrap();
    let l = leecher.add_torrent(&torrent("f", &data), &ld.0).await.unwrap();
    let t = Instant::now();
    l.add_peer(seeder.listen_addr().unwrap());
    let took = secs(finish(&l).await.max(t.elapsed()));
    // 3 MB at 1.5 MB/s = 2 s, less a ~0.15 MB burst
    assert!(took > 1.6, "finished in {took:.2}s: the limit was not enforced");
    assert!(took < 6.0, "finished in {took:.2}s: far slower than the limit allows");
    assert_eq!(std::fs::read(ld.0.join("f")).unwrap(), data);
}

#[tokio::test]
async fn download_limit_caps_the_leechers_speed_and_is_reported() {
    let data = content(3_000_000, 2);
    let (sd, ld) = (Tmp::new("dn-s"), Tmp::new("dn-l"));
    let seeder = Engine::start(cfg()).await.unwrap();
    seed(&seeder, "f", &data, &sd).await;
    let leecher = Engine::start(EngineConfig { download_limit: Some(MB * 3 / 2), ..cfg() }).await.unwrap();
    let l = leecher.add_torrent(&torrent("f", &data), &ld.0).await.unwrap();
    let t = Instant::now();
    l.add_peer(seeder.listen_addr().unwrap());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let mid = l.stats().download_rate as f64;
    assert!(mid > 0.5 * 1.5e6 && mid < 1.7 * 1.5e6, "reported rate {mid} is not near the 1.5 MB/s limit");
    let took = secs(finish(&l).await.max(t.elapsed()));
    assert!(took > 1.6 && took < 6.0, "took {took:.2}s");
    assert_eq!(std::fs::read(ld.0.join("f")).unwrap(), data);
}

#[tokio::test]
async fn a_global_limit_is_shared_by_every_torrent() {
    let (a, b) = (content(2_500_000, 3), content(2_500_000, 4));
    let sd = Tmp::new("g-s");
    let (la, lb) = (Tmp::new("g-la"), Tmp::new("g-lb"));
    let seeder = Engine::start(EngineConfig { upload_limit: Some(2 * MB), ..cfg() }).await.unwrap();
    seed(&seeder, "a", &a, &sd).await;
    seed(&seeder, "b", &b, &sd).await;
    let (e1, e2) = (Engine::start(cfg()).await.unwrap(), Engine::start(cfg()).await.unwrap());
    let h1 = e1.add_torrent(&torrent("a", &a), &la.0).await.unwrap();
    let h2 = e2.add_torrent(&torrent("b", &b), &lb.0).await.unwrap();
    let t = Instant::now();
    h1.add_peer(seeder.listen_addr().unwrap());
    h2.add_peer(seeder.listen_addr().unwrap());
    let (d1, d2) = tokio::join!(finish(&h1), finish(&h2));
    let total = t.elapsed().as_secs_f64().max(secs(d1)).max(secs(d2));
    // 5 MB through a 2 MB/s pipe: 2.5 s, less a small burst. Two unlimited torrents would take well under 1 s.
    assert!(total > 2.0, "both torrents finished in {total:.2}s, so the shared limit was not honoured");
    assert!(total < 9.0, "took {total:.2}s");
    assert_eq!(std::fs::read(la.0.join("a")).unwrap(), a);
    assert_eq!(std::fs::read(lb.0.join("b")).unwrap(), b);
}

#[tokio::test]
async fn a_per_torrent_limit_slows_only_that_torrent() {
    let (a, b) = (content(2_000_000, 5), content(2_000_000, 6));
    let sd = Tmp::new("pt-s");
    let (la, lb) = (Tmp::new("pt-la"), Tmp::new("pt-lb"));
    let seeder = Engine::start(cfg()).await.unwrap();
    let slow = seed(&seeder, "a", &a, &sd).await;
    seed(&seeder, "b", &b, &sd).await;
    slow.set_upload_limit(Some(MB));
    assert_eq!(slow.upload_limit(), Some(MB));
    let (e1, e2) = (Engine::start(cfg()).await.unwrap(), Engine::start(cfg()).await.unwrap());
    let h1 = e1.add_torrent(&torrent("a", &a), &la.0).await.unwrap();
    let h2 = e2.add_torrent(&torrent("b", &b), &lb.0).await.unwrap();
    let t = Instant::now();
    h1.add_peer(seeder.listen_addr().unwrap());
    h2.add_peer(seeder.listen_addr().unwrap());
    let (d1, d2) = tokio::join!(finish(&h1), finish(&h2));
    let (slow_t, fast_t) = (secs(d1).max(t.elapsed().as_secs_f64().min(secs(d1) + 0.5)), secs(d2));
    assert!(slow_t > 1.4, "the limited torrent took only {slow_t:.2}s");
    assert!(
        fast_t < slow_t * 0.7,
        "the unlimited one ({fast_t:.2}s) should clearly beat the limited one ({slow_t:.2}s)"
    );
}

#[tokio::test]
async fn limits_can_be_changed_and_removed_while_running() {
    let data = content(4_000_000, 7);
    let (sd, ld) = (Tmp::new("ch-s"), Tmp::new("ch-l"));
    let seeder = Engine::start(EngineConfig { upload_limit: Some(300_000), ..cfg() }).await.unwrap();
    seed(&seeder, "f", &data, &sd).await;
    let leecher = Engine::start(cfg()).await.unwrap();
    let l = leecher.add_torrent(&torrent("f", &data), &ld.0).await.unwrap();
    let t = Instant::now();
    l.add_peer(seeder.listen_addr().unwrap());
    tokio::time::sleep(Duration::from_millis(700)).await;
    let early = l.stats().downloaded;
    assert!(early < 900_000, "{early} bytes in 0.7 s despite a 300 KB/s limit");
    assert!(early > 50_000, "nothing arrived ({early} bytes)");
    seeder.set_upload_limit(None);
    assert_eq!(seeder.upload_limit(), None);
    finish(&l).await;
    assert!(t.elapsed() < Duration::from_secs(6), "removing the limit did not speed things up: {:?}", t.elapsed());
    assert_eq!(std::fs::read(ld.0.join("f")).unwrap(), data);
}

#[tokio::test]
async fn a_throttled_but_live_peer_is_not_timed_out() {
    let data = content(1_300_000, 8);
    let (sd, ld) = (Tmp::new("to-s"), Tmp::new("to-l"));
    let seeder = Engine::start(cfg()).await.unwrap();
    seed(&seeder, "f", &data, &sd).await;
    // requests stay outstanding far longer than the 1 s request timeout, but data keeps flowing
    let peer = PeerConfig {
        request_timeout: Duration::from_secs(1),
        tick: Duration::from_millis(250),
        ..PeerConfig::default()
    };
    let leecher = Engine::start(EngineConfig { download_limit: Some(400_000), peer, ..cfg() }).await.unwrap();
    let l = leecher.add_torrent(&torrent("f", &data), &ld.0).await.unwrap();
    l.add_peer(seeder.listen_addr().unwrap());
    let took = secs(finish(&l).await);
    assert!(took > 2.0, "took {took:.2}s: the limit did not apply");
    assert_eq!(std::fs::read(ld.0.join("f")).unwrap(), data);
    assert!(
        l.stats().downloaded < data.len() as u64 * 12 / 10,
        "a dropped session would have re-downloaded pieces: {}",
        l.stats().downloaded
    );
}

#[tokio::test]
async fn one_unchoke_slot_still_serves_every_leecher_in_turn() {
    let data = content(2_400_000, 9);
    let sd = Tmp::new("ck-s");
    let peer = PeerConfig {
        unchoke_slots: 1,
        rechoke_interval: Duration::from_millis(200),
        optimistic_rounds: 2,
        tick: Duration::from_millis(200),
        ..PeerConfig::default()
    };
    let seeder = Engine::start(EngineConfig { peer, upload_limit: Some(2 * MB), ..cfg() }).await.unwrap();
    let s = seed(&seeder, "f", &data, &sd).await;
    let mut leechers = Vec::new();
    for i in 0..3 {
        let e = Engine::start(cfg()).await.unwrap();
        let d = Tmp::new(&format!("ck-l{i}"));
        let h = e.add_torrent(&torrent("f", &data), &d.0).await.unwrap();
        h.add_peer(seeder.listen_addr().unwrap());
        leechers.push((e, d, h));
    }
    let (mut max_unchoked, mut max_peers) = (0, 0);
    let t = Instant::now();
    while leechers.iter().any(|(_, _, h)| h.stats().pieces_have < h.stats().pieces_total) {
        let st = s.stats();
        max_unchoked = max_unchoked.max(st.peers_unchoked);
        max_peers = max_peers.max(st.peers);
        assert!(
            t.elapsed() < Duration::from_secs(40),
            "leechers starved: {:?}",
            leechers.iter().map(|x| x.2.stats().pieces_have).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(max_peers, 3, "all three leechers were connected at the same time");
    assert!(max_unchoked >= 1, "someone must have been served");
    assert!(max_unchoked <= 2, "1 regular slot + 1 optimistic, but saw {max_unchoked} unchoked");
    for (_, d, _) in &leechers {
        assert_eq!(std::fs::read(d.0.join("f")).unwrap(), data);
    }
}

#[tokio::test]
async fn a_choked_fast_peer_is_told_no_instead_of_left_waiting() {
    let data = content(200_000, 10);
    let sd = Tmp::new("rj-s");
    // zero slots and no optimistic unchoke: nobody is ever served
    let peer = PeerConfig { unchoke_slots: 0, optimistic_rounds: 0, ..PeerConfig::default() };
    let seeder = Engine::start(EngineConfig { peer, ..cfg() }).await.unwrap();
    seed(&seeder, "f", &data, &sd).await;
    let hash = Metainfo::parse(&torrent("f", &data)).unwrap().info_hash;

    let mut c = TcpStream::connect(seeder.listen_addr().unwrap()).await.unwrap();
    c.write_all(&Handshake::new(hash, [0xAB; 20]).encode()).await.unwrap();
    let mut out = Vec::new();
    Message::Interested.encode_into(&mut out);
    Message::Request { index: 0, begin: 0, length: 16384 }.encode_into(&mut out);
    c.write_all(&out).await.unwrap();

    let (mut buf, mut got_hs, mut rejected, mut unchoked, mut piece) = (Vec::new(), false, false, false, false);
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end && !rejected {
        let mut chunk = [0u8; 4096];
        let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(300), c.read(&mut chunk)).await else { continue };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if !got_hs && buf.len() >= 68 {
            got_hs = true;
            buf.drain(..68);
        }
        let mut pos = 0;
        if got_hs {
            while let Ok(Some((m, used))) = Message::decode(&buf[pos..]) {
                pos += used;
                match m {
                    Message::RejectRequest { index: 0, begin: 0, length: 16384 } => rejected = true,
                    Message::Unchoke => unchoked = true,
                    Message::Piece { .. } => piece = true,
                    _ => {}
                }
            }
        }
        buf.drain(..pos);
    }
    assert!(rejected, "a request to a choked peer must be rejected explicitly");
    assert!(!unchoked && !piece, "a peer with no slot must never be served");
}
