//! The per-peer statistics API, on real loopback transfers.
use rustorrent::engine::{client_name, Engine, EngineConfig, TorrentHandle};
use rustorrent::peer::PeerConfig;
use sha1::{Digest, Sha1};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const PLEN: usize = 32 * 1024;
const SIZE: usize = 1_000_000;
const CAP: u64 = 250_000; // bytes/s; SIZE / CAP = 4 s from one peer

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}
fn torrent(content: &[u8]) -> Vec<u8> {
    let mut pieces = Vec::new();
    for c in content.chunks(PLEN) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    let mut t = b"d4:infod6:lengthi".to_vec();
    t.extend(content.len().to_string().bytes());
    t.extend(b"e4:name4:blob12:piece lengthi32768e6:pieces");
    t.extend(bstr(&pieces));
    t.extend(b"ee");
    t
}
fn content() -> Vec<u8> {
    (0..SIZE).map(|i| ((i * 29) ^ (i >> 6)) as u8).collect()
}
struct Tmp(std::path::PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-pstat-{tag}-{}", std::process::id()));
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

struct Rig {
    data: Vec<u8>,
    meta: Vec<u8>,
}
fn rig() -> Rig {
    let data = content();
    Rig { meta: torrent(&data), data }
}
fn cfg(peer: PeerConfig) -> EngineConfig {
    EngineConfig { listen: Some("127.0.0.1:0".parse().unwrap()), peer, ..Default::default() }
}
async fn seeder(r: &Rig, tag: &str, peer: PeerConfig) -> (Engine, TorrentHandle, Tmp, SocketAddr) {
    let d = Tmp::new(tag);
    std::fs::write(d.0.join("blob"), &r.data).unwrap();
    let e = Engine::start(cfg(peer)).await.unwrap();
    let h = e.add_torrent(&r.meta, &d.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.wait_complete()).await.expect("seed check");
    let a = e.listen_addr().unwrap();
    (e, h, d, a)
}
async fn leecher(r: &Rig, tag: &str, peer: PeerConfig) -> (Engine, TorrentHandle, Tmp) {
    let d = Tmp::new(tag);
    let e = Engine::start(cfg(peer)).await.unwrap();
    let h = e.add_torrent(&r.meta, &d.0).await.unwrap();
    (e, h, d)
}
async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for: {what}");
}
#[test]
fn clients_are_named_from_the_peer_id() {
    let id = |s: &str| {
        let mut b = [b'x'; 20];
        b[..s.len()].copy_from_slice(s.as_bytes());
        b
    };
    assert_eq!(client_name(&id("-qB4620-")).as_deref(), Some("qBittorrent 4.6.2"));
    assert_eq!(client_name(&id("-TR2940-")).as_deref(), Some("Transmission 2.9.4"));
    assert_eq!(client_name(&id("-lt0D80-")).as_deref(), Some("libtorrent 0.13.8"), "a letter stands for 10 and up");
    assert_eq!(client_name(&id("-UT3550-")).as_deref(), Some("uTorrent 3.5.5"));
    assert_eq!(client_name(&id("-RO0001-")).as_deref(), Some("rustorrent 0.0.0.1"), "a non-zero fourth digit stays");
    for unknown in ["-ZZ1234-", "M4-20-0--", "-qB46-0-x", "qB4620---", "-q 4620-", "-qB4#20-", "", "-qB4620x"] {
        assert_eq!(client_name(&id(unknown)), None, "{unknown:?}");
    }
}

#[tokio::test]
async fn a_peer_in_mid_transfer_shows_the_right_state_counters_and_rate() {
    let r = rig();
    let (_s, sh, _sd, a) = seeder(&r, "mid-s", PeerConfig { pex: false, ..PeerConfig::default() }).await;
    let (_e, h, d) =
        leecher(&r, "mid-l", PeerConfig { pex: false, peer_download_limit: Some(CAP), ..PeerConfig::default() }).await;
    assert!(h.peers().is_empty() && sh.peers().is_empty());
    let t0 = Instant::now();
    h.add_peer(a);
    until("some data arrived", 8, || h.peers().first().is_some_and(|p| p.downloaded > 100_000)).await;
    let p = h.peers().remove(0);
    assert_eq!(p.addr, Some(a));
    assert!(!p.incoming, "we dialed the seeder");
    assert_eq!(p.client.as_deref(), Some("rustorrent 0.0.0.1"));
    assert!(!p.they_choke && p.we_interested, "{p:?}");
    assert!(p.we_choke && !p.they_interested, "a seeder wants nothing from us: {p:?}");
    assert!(!p.snubbed);
    assert_eq!(p.pieces, h.stats().pieces_total, "it has everything");
    assert!((p.progress - 1.0).abs() < 1e-9);
    assert!(p.requests_in_flight > 0 && p.requests_in_flight <= 512, "{p:?}");
    assert_eq!(p.download_limit, Some(CAP));
    assert!(p.connected_for <= t0.elapsed() + Duration::from_millis(50));

    // the rate: a second look, a little over a second later, covers just that second
    let first = h.peers().remove(0).downloaded;
    tokio::time::sleep(Duration::from_millis(1150)).await;
    let q = h.peers().remove(0);
    let rate = q.download_rate;
    assert!((120_000..=330_000).contains(&rate), "{rate} B/s measured against a {CAP} B/s cap");
    assert!(q.downloaded > first, "the byte counter moves");
    assert_eq!(q.upload_rate, 0);
    // calls less than a second apart repeat the figure instead of measuring noise
    assert_eq!(h.peers()[0].download_rate, rate);

    // the other side: the seeder sees an incoming, interested peer it serves, with matching byte counts
    let sp = sh.peers().remove(0);
    assert!(sp.incoming && sp.they_interested && !sp.we_choke && sp.they_choke, "{sp:?}");
    assert!(sp.addr.is_some());
    let leecher_view = h.peers()[0].downloaded;
    // what the seeder has sent runs ahead of what the throttled leecher has read: the rest sits in socket buffers
    assert!(
        sp.uploaded >= leecher_view && sp.uploaded <= SIZE as u64,
        "seeder sent {} but leecher received {leecher_view}",
        sp.uploaded
    );
    assert_eq!(sp.downloaded, 0);
    let have = h.stats().pieces_have;
    assert!(
        sp.pieces <= have + 1 && sp.pieces + 3 >= have,
        "the seeder sees {} pieces at the leecher, which has {have}",
        sp.pieces
    );
    let _ = d;
}

#[tokio::test]
async fn once_the_transfer_stops_the_rate_falls_to_zero() {
    let r = rig();
    let (_s, _sh, _sd, a) = seeder(&r, "idle-s", PeerConfig { pex: false, ..PeerConfig::default() }).await;
    let (_e, h, d) =
        leecher(&r, "idle-l", PeerConfig { pex: false, peer_download_limit: Some(4 * CAP), ..PeerConfig::default() })
            .await;
    h.add_peer(a);
    until("moving", 8, || h.peers().first().is_some_and(|p| p.downloaded > 50_000)).await;
    tokio::time::timeout(Duration::from_secs(20), h.wait_complete()).await.expect("download");
    assert_eq!(std::fs::read(d.0.join("blob")).unwrap(), r.data);
    // a window with nothing in it
    let _ = h.peers();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    for p in h.peers() {
        assert_eq!(p.download_rate, 0, "{p:?}");
        assert_eq!(p.downloaded, SIZE as u64, "payload bytes received equal the content size exactly");
    }
}

#[tokio::test]
async fn a_peer_that_keeps_us_choked_shows_as_choked_and_idle() {
    let r = rig();
    let (_s, sh, _sd, a) = seeder(
        &r,
        "choke-s",
        PeerConfig { pex: false, unchoke_slots: 0, optimistic_rounds: 0, ..PeerConfig::default() },
    )
    .await;
    let (_e, h, _d) = leecher(&r, "choke-l", PeerConfig { pex: false, ..PeerConfig::default() }).await;
    h.add_peer(a);
    until("interest exchanged", 8, || {
        h.peers().first().is_some_and(|p| p.we_interested) && sh.peers().first().is_some_and(|p| p.they_interested)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let p = h.peers().remove(0);
    assert!(p.they_choke && p.we_interested, "{p:?}");
    assert_eq!((p.downloaded, p.requests_in_flight, p.download_rate), (0, 0, 0), "{p:?}");
    let sp = sh.peers().remove(0);
    assert!(sp.we_choke && sp.they_interested, "{sp:?}");
    assert_eq!(sp.uploaded, 0);
}

#[tokio::test]
async fn pieces_counts_follow_what_a_partial_peer_has() {
    let r = rig();
    let (_s, _sh, _sd, a) = seeder(&r, "part-s", PeerConfig { pex: false, ..PeerConfig::default() }).await;
    // A downloads slowly from the seeder; B only talks to A
    let (_ea, ha, _da) =
        leecher(&r, "part-a", PeerConfig { pex: false, peer_download_limit: Some(CAP), ..PeerConfig::default() }).await;
    let a_addr = _ea.listen_addr().unwrap();
    ha.add_peer(a);
    let (_eb, hb, _db) = leecher(&r, "part-b", PeerConfig { pex: false, ..PeerConfig::default() }).await;
    hb.add_peer(a_addr);
    until("A has about a third", 10, || ha.stats().pieces_have >= ha.stats().pieces_total / 3).await;
    until("B knows A", 5, || hb.peers().first().is_some_and(|p| p.pieces > 0)).await;
    let before = ha.stats().pieces_have;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let seen = hb.peers()[0].pieces;
    let after = ha.stats().pieces_have;
    let total = ha.stats().pieces_total;
    assert!(seen + 2 >= before && seen <= after + 1, "B sees {seen} pieces at A, A had {before}..{after}");
    assert!(seen < total, "A is only partway");
    let p = &hb.peers()[0];
    assert!((p.progress - seen as f64 / total as f64).abs() < 0.05, "{p:?}");
}

#[tokio::test]
async fn peer_ids_are_unique_ordered_and_never_reused() {
    let r = rig();
    let (_e, h, _d) = leecher(&r, "ids-l", PeerConfig { pex: false, ..PeerConfig::default() }).await;
    // the seeders' upload cap keeps this from finishing. A download limit of our own as well would stop us reading
    // while it is in debt, and so noticing that a seeder has gone.
    let mut seen = Vec::new();
    for round in 0..3 {
        let (s, sh, _sd, a) = seeder(
            &r,
            &format!("ids-s{round}"),
            PeerConfig { pex: false, peer_upload_limit: Some(1024), ..PeerConfig::default() },
        )
        .await;
        h.add_peer(a);
        until("connected", 5, || h.peers().len() == 1).await;
        seen.push(h.peers()[0].id);
        drop(sh);
        s.shutdown();
        until("gone", 10, || h.peers().is_empty()).await;
    }
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
}
