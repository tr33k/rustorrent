//! Stop-seeding policies on real engines over loopback.
use rustorrent::engine::{Engine, EngineConfig, State, TorrentHandle};
use rustorrent::peer::PeerConfig;
use rustorrent::seeding::{SeedPolicy, StopReason};
use sha1::{Digest, Sha1};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const PLEN: usize = 32 * 1024;
const SIZE: usize = 500_000;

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
struct Tmp(std::path::PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-seed-{tag}-{}", std::process::id()));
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
    let data: Vec<u8> = (0..SIZE).map(|i| ((i * 37) ^ (i >> 5)) as u8).collect();
    Rig { meta: torrent(&data), data }
}
fn cfg(policy: SeedPolicy, peer: PeerConfig) -> EngineConfig {
    EngineConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        seed_policy: policy,
        seed_check_interval: Duration::from_millis(50),
        peer: PeerConfig { pex: false, ..peer },
        ..Default::default()
    }
}
async fn seeder(r: &Rig, tag: &str, policy: SeedPolicy, peer: PeerConfig) -> (Engine, TorrentHandle, Tmp, SocketAddr) {
    let d = Tmp::new(tag);
    std::fs::write(d.0.join("blob"), &r.data).unwrap();
    let e = Engine::start(cfg(policy, peer)).await.unwrap();
    let h = e.add_torrent(&r.meta, &d.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.wait_complete()).await.expect("seed check");
    let a = e.listen_addr().unwrap();
    (e, h, d, a)
}
async fn leecher(r: &Rig, tag: &str, peer: PeerConfig) -> (Engine, TorrentHandle, Tmp) {
    let d = Tmp::new(tag);
    let e = Engine::start(cfg(SeedPolicy::NONE, peer)).await.unwrap();
    let h = e.add_torrent(&r.meta, &d.0).await.unwrap();
    (e, h, d)
}
async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    panic!("timed out waiting for: {what}");
}
async fn download(h: &TorrentHandle, d: &Tmp, r: &Rig) {
    tokio::time::timeout(Duration::from_secs(30), h.wait_complete()).await.expect("download");
    assert_eq!(std::fs::read(d.0.join("blob")).unwrap(), r.data);
}
fn ratio(r: f64) -> SeedPolicy {
    SeedPolicy { ratio: Some(r), ..SeedPolicy::NONE }
}
fn time(secs: f64) -> SeedPolicy {
    SeedPolicy { time: Some(Duration::from_secs_f64(secs)), ..SeedPolicy::NONE }
}
fn idle(secs: f64) -> SeedPolicy {
    SeedPolicy { idle: Some(Duration::from_secs_f64(secs)), ..SeedPolicy::NONE }
}

#[tokio::test]
async fn a_seeder_stops_when_the_share_ratio_is_reached_and_then_serves_nobody() {
    let r = rig();
    let (_s, sh, _sd, a) = seeder(&r, "ratio-s", ratio(1.5), PeerConfig::default()).await;
    let (_e1, h1, d1) = leecher(&r, "ratio-l1", PeerConfig::default()).await;
    h1.add_peer(a);
    download(&h1, &d1, &r).await;
    // one full copy out: ratio 1.0 is not 1.5
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(sh.stats().state, State::Seeding);
    assert!(sh.stats().share_ratio >= 0.99 && sh.stats().share_ratio < 1.5, "{}", sh.stats().share_ratio);
    assert_eq!(sh.stats().stop_reason, None);

    let (_e2, h2, d2) = leecher(&r, "ratio-l2", PeerConfig::default()).await;
    h2.add_peer(a);
    download(&h2, &d2, &r).await;
    until("the seeder stops", 5, || sh.stats().state == State::Finished).await;
    let st = sh.stats();
    assert_eq!(st.stop_reason, Some(StopReason::Ratio));
    assert!(st.share_ratio >= 1.5, "{st:?}");
    until("its sessions close", 5, || sh.stats().peers == 0).await;

    // a stopped torrent does not serve: a third leecher gets nothing
    let (_e3, h3, _d3) = leecher(&r, "ratio-l3", PeerConfig::default()).await;
    h3.add_peer(a);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(h3.stats().pieces_have, 0);
    assert_eq!(sh.stats().state, State::Finished);
}

#[tokio::test]
async fn a_seeder_stops_after_its_seeding_time_and_not_before() {
    let r = rig();
    let t0 = Instant::now();
    let (_s, sh, _sd, _a) = seeder(&r, "time-s", time(1.5), PeerConfig::default()).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(sh.stats().state, State::Seeding, "stopped after only {:?}", t0.elapsed());
    until("the time is up", 5, || sh.stats().state == State::Finished).await;
    let st = sh.stats();
    assert_eq!(st.stop_reason, Some(StopReason::Time));
    assert!(
        st.seeding_time >= Duration::from_millis(1450) && st.seeding_time < Duration::from_secs(3),
        "{:?}",
        st.seeding_time
    );
}

#[tokio::test]
async fn idle_time_counts_from_the_last_upload_so_an_active_seed_is_left_alone() {
    let r = rig();
    // 500 kB at 125 kB/s keeps the seeder uploading for about 4 s; it gives up after 1.2 s of nothing
    let (_s, sh, _sd, a) =
        seeder(&r, "idle-s", idle(1.2), PeerConfig { peer_upload_limit: Some(125_000), ..PeerConfig::default() }).await;
    let (_e, h, d) = leecher(&r, "idle-l", PeerConfig::default()).await;
    let t0 = Instant::now();
    h.add_peer(a);
    while h.stats().pieces_have < h.stats().pieces_total {
        assert_eq!(sh.stats().state, State::Seeding, "stopped while still uploading, after {:?}", t0.elapsed());
        assert!(t0.elapsed() < Duration::from_secs(30), "stuck");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    download(&h, &d, &r).await;
    let done = Instant::now();
    until("idle for 1.2 s", 6, || sh.stats().state == State::Finished).await;
    assert_eq!(sh.stats().stop_reason, Some(StopReason::Idle));
    assert!(done.elapsed() >= Duration::from_millis(900), "stopped only {:?} after the last upload", done.elapsed());
}

#[tokio::test]
async fn a_torrent_that_is_still_downloading_is_never_stopped() {
    let r = rig();
    let (_s, _sh, _sd, a) = seeder(&r, "dl-s", SeedPolicy::NONE, PeerConfig::default()).await;
    // ratio 0 means "stop the moment you are complete"; it must not fire before that
    let d = Tmp::new("dl-l");
    let e = Engine::start(cfg(ratio(0.0), PeerConfig { peer_download_limit: Some(150_000), ..PeerConfig::default() }))
        .await
        .unwrap();
    let h = e.add_torrent(&r.meta, &d.0).await.unwrap();
    h.add_peer(a);
    let t0 = Instant::now();
    while h.stats().pieces_have < h.stats().pieces_total {
        let s = h.stats().state;
        assert!(
            matches!(s, State::Downloading | State::Checking),
            "{s:?} after {:?} with the download unfinished",
            t0.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    until("stops once complete", 5, || h.stats().state == State::Finished).await;
    assert_eq!(h.stats().stop_reason, Some(StopReason::Ratio));
    assert_eq!(std::fs::read(d.0.join("blob")).unwrap(), r.data);
}

#[tokio::test]
async fn pausing_stops_the_clock() {
    let r = rig();
    let (_s, sh, _sd, _a) = seeder(&r, "pause-s", time(1.5), PeerConfig::default()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    sh.pause();
    tokio::time::sleep(Duration::from_millis(2500)).await; // more than the whole period
    let st = sh.stats();
    assert_eq!(st.state, State::Paused, "a paused torrent is not finished: {st:?}");
    assert!(st.seeding_time < Duration::from_millis(1000), "{:?} counted while paused", st.seeding_time);
    sh.resume();
    until("finishes after the rest of the period", 6, || sh.stats().state == State::Finished).await;
    assert!(sh.stats().seeding_time >= Duration::from_millis(1450));
}

#[tokio::test]
async fn the_policy_can_be_changed_while_seeding_and_per_torrent() {
    let r = rig();
    let (_s, sh, _sd, _a) = seeder(&r, "chg-s", time(1.0), PeerConfig::default()).await;
    assert_eq!(sh.seed_policy(), time(1.0));
    tokio::time::sleep(Duration::from_millis(300)).await;
    sh.set_seed_policy(SeedPolicy::NONE);
    assert!(sh.seed_policy().is_none());
    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert_eq!(sh.stats().state, State::Seeding, "the relaxed policy must hold");
    sh.set_seed_policy(time(0.5)); // already seeded longer than this: stops at the next check
    until("a tightened policy applies at once", 3, || sh.stats().state == State::Finished).await;
    assert_eq!(sh.stats().stop_reason, Some(StopReason::Time));
}

#[tokio::test]
async fn resuming_a_finished_torrent_starts_a_fresh_period() {
    let r = rig();
    let (_s, sh, _sd, _a) = seeder(&r, "resume-s", time(1.0), PeerConfig::default()).await;
    until("first stop", 5, || sh.stats().state == State::Finished).await;
    sh.set_seed_policy(SeedPolicy::NONE);
    sh.resume();
    let st = sh.stats();
    assert_eq!((st.stop_reason, st.seeding_time), (None, Duration::ZERO), "{st:?}");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(sh.stats().state, State::Seeding);
    // and with the policy back, a new full period must pass first
    sh.set_seed_policy(time(1.0));
    sh.resume();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(sh.stats().state, State::Seeding, "the clock restarted at resume");
    until("second stop", 5, || sh.stats().state == State::Finished).await;
}

#[tokio::test]
async fn without_a_policy_a_seeder_seeds_forever() {
    let r = rig();
    let (_s, sh, _sd, _a) = seeder(&r, "none-s", SeedPolicy::NONE, PeerConfig::default()).await;
    tokio::time::sleep(Duration::from_millis(2000)).await;
    let st = sh.stats();
    assert_eq!(st.state, State::Seeding);
    assert!(
        st.seeding_time >= Duration::from_millis(1500),
        "seeding time is reported even with no policy: {:?}",
        st.seeding_time
    );
}
