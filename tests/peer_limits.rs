//! Speed limits for each single peer, on real loopback transfers.
use rustorrent::engine::{Engine, EngineConfig, TorrentHandle};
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
        let p = std::env::temp_dir().join(format!("tc-plim-{tag}-{}", std::process::id()));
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
async fn time_to_finish(h: &TorrentHandle, d: &Tmp, r: &Rig, from: Instant) -> Duration {
    tokio::time::timeout(Duration::from_secs(40), h.wait_complete()).await.expect("download timed out");
    let took = from.elapsed();
    assert_eq!(std::fs::read(d.0.join("blob")).unwrap(), r.data, "corrupt download");
    took
}
fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

#[tokio::test]
async fn a_download_cap_applies_to_each_peer_so_two_peers_are_twice_as_fast_as_one() {
    let r = rig();
    let one = {
        let (_s, _h, _sd, a) = seeder(&r, "dl1-s", PeerConfig::default()).await;
        let (_e, h, d) =
            leecher(&r, "dl1-l", PeerConfig { peer_download_limit: Some(CAP), ..PeerConfig::default() }).await;
        let t0 = Instant::now();
        h.add_peer(a);
        time_to_finish(&h, &d, &r, t0).await
    };
    let two = {
        let (_s1, _h1, _sd1, a1) = seeder(&r, "dl2-s1", PeerConfig::default()).await;
        let (_s2, _h2, _sd2, a2) = seeder(&r, "dl2-s2", PeerConfig::default()).await;
        let (_e, h, d) =
            leecher(&r, "dl2-l", PeerConfig { peer_download_limit: Some(CAP), ..PeerConfig::default() }).await;
        let t0 = Instant::now();
        h.add_peer(a1);
        h.add_peer(a2);
        time_to_finish(&h, &d, &r, t0).await
    };
    // 1 MB at 250 kB/s is 4 s from one peer: the cap really holds...
    assert!(secs(one) > 3.0, "one capped peer took only {one:?}: the cap is not enforced");
    // ...and two peers each get their own allowance, so it is about twice as fast, not the same.
    assert!(
        secs(two) < secs(one) * 0.7,
        "two peers took {two:?} against {one:?} for one: the cap is shared instead of per peer"
    );
    assert!(secs(two) > 1.5, "two capped peers took only {two:?}");
}

#[tokio::test]
async fn an_upload_cap_applies_to_each_peer_so_two_leechers_do_not_share_it() {
    let r = rig();
    // no peer exchange: otherwise the two leechers would learn of each other and trade pieces
    let (_s, _sh, _sd, a) =
        seeder(&r, "up-s", PeerConfig { peer_upload_limit: Some(CAP), pex: false, ..PeerConfig::default() }).await;
    let (_e1, h1, d1) = leecher(&r, "up-l1", PeerConfig { pex: false, ..PeerConfig::default() }).await;
    let (_e2, h2, d2) = leecher(&r, "up-l2", PeerConfig { pex: false, ..PeerConfig::default() }).await;
    let t0 = Instant::now();
    h1.add_peer(a);
    h2.add_peer(a);
    let (t1, t2) = tokio::join!(time_to_finish(&h1, &d1, &r, t0), time_to_finish(&h2, &d2, &r, t0));
    let slowest = secs(t1.max(t2));
    // each leecher is its own peer to the seeder: both take about 4 s together. One shared 250 kB/s
    // would need 8 s for the pair.
    assert!(slowest > 3.0, "finished in {slowest:.1}s: the upload cap is not enforced");
    assert!(slowest < 6.5, "finished in {slowest:.1}s: the two leechers shared one cap");
}

#[tokio::test]
async fn the_tightest_of_peer_torrent_and_engine_limits_wins() {
    let r = rig();
    let (_s1, _h1, _sd1, a1) = seeder(&r, "min-s1", PeerConfig::default()).await;
    let (_s2, _h2, _sd2, a2) = seeder(&r, "min-s2", PeerConfig::default()).await;
    // two peers at 500 kB/s each would take 1 s; the torrent's 250 kB/s total makes it 4 s
    let (_e, h, d) =
        leecher(&r, "min-l", PeerConfig { peer_download_limit: Some(2 * CAP), ..PeerConfig::default() }).await;
    h.set_download_limit(Some(CAP));
    let t0 = Instant::now();
    h.add_peer(a1);
    h.add_peer(a2);
    let took = time_to_finish(&h, &d, &r, t0).await;
    assert!(secs(took) > 3.0, "took {took:?}: the torrent limit was ignored when per-peer limits are set");
    assert!(secs(took) < 6.5, "took {took:?}");
}

#[tokio::test]
async fn limiting_one_connected_peer_leaves_the_others_alone() {
    let r = rig();
    let (_s1, _h1, _sd1, a1) = seeder(&r, "one-s1", PeerConfig::default()).await;
    let (_s2, _h2, _sd2, a2) = seeder(&r, "one-s2", PeerConfig::default()).await;
    let (_e, h, d) = leecher(&r, "one-l", PeerConfig::default()).await;
    // pause the transfer with a tiny torrent-wide cap while the peers are set up
    h.set_download_limit(Some(1024));
    h.add_peer(a1);
    h.add_peer(a2);
    until("two peers connected", 5, || h.peer_limits().len() == 2).await;
    let list = h.peer_limits();
    assert!(list.iter().all(|p| p.download_limit.is_none() && p.upload_limit.is_none() && p.addr.is_some()));
    let slow = list[0].id;
    assert!(h.set_peer_limits(slow, Some(20_000), Some(5_000)));
    let after = h.peer_limits();
    let (a, b) = (after.iter().find(|p| p.id == slow).unwrap(), after.iter().find(|p| p.id != slow).unwrap());
    assert_eq!((a.download_limit, a.upload_limit), (Some(20_000), Some(5_000)));
    assert_eq!((b.download_limit, b.upload_limit), (None, None), "the other peer picked up the limit");
    assert!(!h.set_peer_limits(u64::MAX, None, None), "an unknown peer id must be refused");
    // lift the torrent-wide cap: the unlimited peer finishes the job although the other crawls at 20 kB/s
    h.set_download_limit(None);
    let t0 = Instant::now();
    let took = time_to_finish(&h, &d, &r, t0).await;
    assert!(secs(took) < 5.0, "took {took:?}: one slow peer held everything back (20 kB/s would need 50 s)");
}

#[tokio::test]
async fn the_per_torrent_default_reaches_connected_peers_and_later_ones_and_beats_the_config() {
    let r = rig();
    let (_s1, _h1, _sd1, a1) = seeder(&r, "def-s1", PeerConfig::default()).await;
    let (_s2, _h2, _sd2, a2) = seeder(&r, "def-s2", PeerConfig::default()).await;
    let (_e, h, _d) = leecher(
        &r,
        "def-l",
        PeerConfig { peer_download_limit: Some(10_000), peer_upload_limit: Some(10_000), ..PeerConfig::default() },
    )
    .await;
    h.set_download_limit(Some(1024)); // keep the transfer from finishing meanwhile
    h.add_peer(a1);
    until("first peer", 5, || h.peer_limits().len() == 1).await;
    let p = &h.peer_limits()[0];
    assert_eq!((p.download_limit, p.upload_limit), (Some(10_000), Some(10_000)), "the config default");
    h.set_peer_download_limit(Some(77_000));
    assert_eq!(h.peer_limits()[0].download_limit, Some(77_000), "connected peers follow at once");
    assert_eq!(h.peer_limits()[0].upload_limit, Some(10_000), "the other direction is untouched");
    h.add_peer(a2);
    until("second peer", 5, || h.peer_limits().len() == 2).await;
    assert!(
        h.peer_limits().iter().all(|p| p.download_limit == Some(77_000) && p.upload_limit == Some(10_000)),
        "{:?}",
        h.peer_limits()
    );
    // an explicit "no cap" overrides the configured one, for both
    h.set_peer_download_limit(None);
    h.set_peer_upload_limit(None);
    assert!(h.peer_limits().iter().all(|p| p.download_limit.is_none() && p.upload_limit.is_none()));
}

#[tokio::test]
async fn a_peer_that_disconnects_leaves_the_list() {
    let r = rig();
    // the seeder hardly sends anything, so the leecher stays connected without finishing
    let (s, sh, _sd, a) =
        seeder(&r, "gone-s", PeerConfig { peer_upload_limit: Some(1024), ..PeerConfig::default() }).await;
    let (_e, h, _d) = leecher(&r, "gone-l", PeerConfig::default()).await;
    h.add_peer(a);
    until("connected", 5, || h.peer_limits().len() == 1).await;
    let id = h.peer_limits()[0].id;
    drop(sh);
    s.shutdown();
    until("gone from the list", 10, || h.peer_limits().is_empty()).await;
    assert!(!h.set_peer_limits(id, None, None));
}
