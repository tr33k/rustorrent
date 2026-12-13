use rustorrent::engine::{Engine, EngineConfig, State, TorrentHandle};
use sha1::{Digest, Sha1};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}
fn torrent_with_trackers(content: &[u8], announce_list: &[&[&str]]) -> Vec<u8> {
    let plen = 32 * 1024;
    let mut pieces = Vec::new();
    for c in content.chunks(plen) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    let mut t = b"d8:announce".to_vec();
    t.extend(bstr(announce_list[0][0].as_bytes()));
    t.extend(b"13:announce-listl");
    for tier in announce_list {
        t.push(b'l');
        for u in *tier {
            t.extend(bstr(u.as_bytes()));
        }
        t.push(b'e');
    }
    t.extend(b"e4:infod6:lengthi");
    t.extend(content.len().to_string().bytes());
    t.extend(b"e4:name4:blob12:piece lengthi32768e6:pieces");
    t.extend(bstr(&pieces));
    t.extend(b"ee");
    t
}
fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * 31) ^ (i >> 7)) as u8).collect()
}

#[derive(Default)]
struct Log {
    /// (announced port, event, left)
    announces: Vec<(u16, String, u64)>,
    swarm: BTreeSet<u16>,
    fail_next: usize,
}
async fn swarm_tracker(log: Arc<Mutex<Log>>) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            let log = log.clone();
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
                let query =
                    head.lines().next().unwrap().split('?').nth(1).unwrap().split(' ').next().unwrap().to_string();
                let get = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(&format!("{k}="))).map(String::from);
                let port: u16 = get("port").unwrap().parse().unwrap();
                let event = get("event").unwrap_or_default();
                let left: u64 = get("left").unwrap().parse().unwrap();
                let body = {
                    let mut g = log.lock().unwrap();
                    g.announces.push((port, event.clone(), left));
                    if g.fail_next > 0 {
                        g.fail_next -= 1;
                        b"d14:failure reason4:busye".to_vec()
                    } else {
                        if event == "stopped" {
                            g.swarm.remove(&port);
                        } else {
                            g.swarm.insert(port);
                        }
                        let mut b = b"d8:intervali1e5:peers".to_vec();
                        let others: Vec<u8> = g
                            .swarm
                            .iter()
                            .filter(|p| **p != port)
                            .flat_map(|p| [127, 0, 0, 1, (*p >> 8) as u8, *p as u8])
                            .collect();
                        b.extend(bstr(&others));
                        b.push(b'e');
                        b
                    }
                };
                let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
                r.extend(body);
                let _ = s.write_all(&r).await;
            });
        }
    });
    addr
}
fn cfg() -> EngineConfig {
    EngineConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        tracker_min_interval: Duration::from_millis(100),
        tracker_retry: Duration::from_millis(100),
        tracker_max_retry: Duration::from_millis(400),
        tracker_timeout: Duration::from_secs(2),
        ..Default::default()
    }
}
struct Tmp(std::path::PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-trk-{tag}-{}", std::process::id()));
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
async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..600 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for: {what}");
}
fn events(log: &Arc<Mutex<Log>>, port: u16) -> Vec<String> {
    log.lock().unwrap().announces.iter().filter(|a| a.0 == port).map(|a| a.1.clone()).collect()
}
async fn complete(h: &TorrentHandle) {
    tokio::time::timeout(Duration::from_secs(20), h.wait_complete()).await.expect("download timed out");
}

#[tokio::test]
async fn peers_find_each_other_through_the_tracker() {
    let data = content(700_000);
    let log = Arc::new(Mutex::new(Log::default()));
    let tracker = swarm_tracker(log.clone()).await;
    // first tier is dead and unusable on purpose: the client must fall through to the live one
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };
    let (d, https, live) =
        (format!("http://{dead}/announce"), "https://nope.example/a".to_string(), format!("http://{tracker}/announce"));
    let tiers: [&[&str]; 2] = [&[d.as_str(), https.as_str()], &[live.as_str()]];
    let torrent = torrent_with_trackers(&data, &tiers);
    let (sd, ld) = (Tmp::new("s"), Tmp::new("l"));
    std::fs::write(sd.0.join("blob"), &data).unwrap();

    let seeder = Engine::start(cfg()).await.unwrap();
    let leecher = Engine::start(cfg()).await.unwrap();
    let (sp, lp) = (seeder.listen_addr().unwrap().port(), leecher.listen_addr().unwrap().port());
    let s = seeder.add_torrent(&torrent, &sd.0).await.unwrap();
    until("seeder announce", || events(&log, sp).first().is_some_and(|e| e == "started")).await;
    assert_eq!(log.lock().unwrap().announces[0].2, 0, "seeder reports nothing left");

    let l = leecher.add_torrent(&torrent, &ld.0).await.unwrap(); // note: no add_peer anywhere
    complete(&l).await;
    assert_eq!(std::fs::read(ld.0.join("blob")).unwrap(), data);
    let st = l.stats().tracker.expect("tracker status");
    assert!(st.error.is_none() && st.url.as_deref() == Some(live.as_str()), "{st:?}");
    assert!(s.stats().uploaded >= data.len() as u64);

    // leecher announced started with everything left, later `completed` with nothing left
    until("completed announce", || events(&log, lp).iter().any(|e| e == "completed")).await;
    {
        let g = log.lock().unwrap();
        let mine: Vec<_> = g.announces.iter().filter(|a| a.0 == lp).collect();
        assert_eq!(mine[0].1, "started");
        assert_eq!(mine[0].2, data.len() as u64);
        assert_eq!(mine.iter().filter(|a| a.1 == "completed").count(), 1);
        assert_eq!(mine.iter().find(|a| a.1 == "completed").unwrap().2, 0);
    }

    // regular re-announces keep happening (interval is 1s but floored at 100 ms here)
    let n = events(&log, sp).len();
    until("re-announce", || events(&log, sp).len() > n).await;
}

#[tokio::test]
async fn pause_resume_and_remove_tell_the_tracker() {
    let data = content(100_000);
    let log = Arc::new(Mutex::new(Log::default()));
    let tracker = swarm_tracker(log.clone()).await;
    let url = format!("http://{tracker}/announce");
    let torrent = torrent_with_trackers(&data, &[&[url.as_str()]]);
    let d = Tmp::new("p");
    std::fs::write(d.0.join("blob"), &data).unwrap();
    let e = Engine::start(cfg()).await.unwrap();
    let port = e.listen_addr().unwrap().port();
    let h = e.add_torrent(&torrent, &d.0).await.unwrap();
    until("started", || events(&log, port).iter().any(|x| x == "started")).await;

    h.pause();
    until("stopped on pause", || events(&log, port).iter().any(|x| x == "stopped")).await;
    assert!(!log.lock().unwrap().swarm.contains(&port));
    let n = events(&log, port).len();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(events(&log, port).len(), n, "silent while paused");

    h.resume();
    until("started again", || events(&log, port).iter().filter(|x| *x == "started").count() == 2).await;

    e.remove_torrent(&h.info_hash(), false).await.unwrap();
    until("stopped on remove", || events(&log, port).iter().filter(|x| *x == "stopped").count() == 2).await;
    let n = events(&log, port).len();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(events(&log, port).len(), n, "silent after removal");
}

#[tokio::test]
async fn tracker_errors_are_reported_and_retried() {
    let data = content(50_000);
    let log = Arc::new(Mutex::new(Log { fail_next: 3, ..Default::default() }));
    let tracker = swarm_tracker(log.clone()).await;
    let url = format!("http://{tracker}/announce");
    let torrent = torrent_with_trackers(&data, &[&[url.as_str()]]);
    let d = Tmp::new("r");
    let e = Engine::start(cfg()).await.unwrap();
    let h = e.add_torrent(&torrent, &d.0).await.unwrap();
    until("failure shown", || {
        h.stats().tracker.is_some_and(|t| t.error.as_deref().is_some_and(|m| m.contains("busy")))
    })
    .await;
    assert_eq!(h.stats().state, State::Downloading, "a broken tracker must not break the torrent");
    until("recovered", || h.stats().tracker.is_some_and(|t| t.error.is_none() && t.url.is_some())).await;
    // the failed `started` was retried as `started`, not downgraded to a plain announce
    let port = e.listen_addr().unwrap().port();
    assert!(events(&log, port).iter().all(|x| x == "started" || x.is_empty()), "{:?}", events(&log, port));
    assert!(events(&log, port).len() >= 4);
}

#[tokio::test]
async fn torrents_without_usable_trackers_just_work() {
    let data = content(10_000);
    let torrent = torrent_with_trackers(&data, &[&["udp://127.0.0.1:1"], &["https://x.example/a"]]);
    let d = Tmp::new("n");
    let e = Engine::start(cfg()).await.unwrap();
    let h = e.add_torrent(&torrent, &d.0).await.unwrap();
    until("error shown", || h.stats().tracker.is_some_and(|t| t.error.is_some())).await;
    assert_eq!(h.stats().state, State::Downloading);
}

#[tokio::test]
async fn a_seeding_policy_stop_is_announced_to_the_tracker_like_a_pause() {
    use rustorrent::seeding::SeedPolicy;
    let data = content(100_000);
    let log = Arc::new(Mutex::new(Log::default()));
    let tracker = swarm_tracker(log.clone()).await;
    let url = format!("http://{tracker}/announce");
    let torrent = torrent_with_trackers(&data, &[&[url.as_str()]]);
    let d = Tmp::new("policy");
    std::fs::write(d.0.join("blob"), &data).unwrap();
    let e = Engine::start(EngineConfig {
        seed_policy: SeedPolicy { time: Some(Duration::from_millis(600)), ..SeedPolicy::NONE },
        seed_check_interval: Duration::from_millis(50),
        ..cfg()
    })
    .await
    .unwrap();
    let port = e.listen_addr().unwrap().port();
    let h = e.add_torrent(&torrent, &d.0).await.unwrap();
    until("started", || events(&log, port).iter().any(|x| x == "started")).await;
    assert!(!events(&log, port).iter().any(|x| x == "stopped"), "not before the time is up");
    until("stopped by the policy", || events(&log, port).iter().any(|x| x == "stopped")).await;
    assert_eq!(h.stats().state, rustorrent::engine::State::Finished);
    assert!(!log.lock().unwrap().swarm.contains(&port), "a finished torrent must leave the tracker's swarm");
    let n = events(&log, port).len();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(events(&log, port).len(), n, "silent once finished");
}

#[tokio::test]
async fn graceful_shutdown_tells_every_tracker_before_it_returns() {
    let log = Arc::new(Mutex::new(Log::default()));
    let tracker = swarm_tracker(log.clone()).await;
    let url = format!("http://{tracker}/announce");
    let d = Tmp::new("grace1");
    let e = Engine::start(cfg()).await.unwrap();
    let port = e.listen_addr().unwrap().port();
    // two torrents with different content (so different hashes), both seeded from disk
    let (a, b) = (content(60_000), content(70_001));
    std::fs::write(d.0.join("blob"), &a).unwrap();
    let ha = e.add_torrent(&torrent_with_trackers(&a, &[&[url.as_str()]]), &d.0).await.unwrap();
    let dir2 = Tmp::new("grace2");
    std::fs::write(dir2.0.join("blob"), &b).unwrap();
    let hb = e.add_torrent(&torrent_with_trackers(&b, &[&[url.as_str()]]), &dir2.0).await.unwrap();
    let _keep = (ha, hb);
    until("both started", || events(&log, port).iter().filter(|x| *x == "started").count() == 2).await;
    assert!(!events(&log, port).iter().any(|x| x == "stopped"));
    let t0 = std::time::Instant::now();
    assert!(e.shutdown_graceful(Duration::from_secs(5)).await, "every announce should finish in time");
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    // no waiting here: by the time it returned, both farewells had been received
    assert_eq!(events(&log, port).iter().filter(|x| *x == "stopped").count(), 2, "{:?}", events(&log, port));
    assert!(log.lock().unwrap().swarm.is_empty(), "the tracker must have forgotten us");
}

#[tokio::test]
async fn a_tracker_that_goes_silent_cannot_hold_shutdown_longer_than_the_grace() {
    // answers the first announce, then accepts connections and never replies
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c2 = count.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            let mut buf = vec![0u8; 4096];
            let _ = s.read(&mut buf).await;
            if c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                let body = b"d8:intervali60e5:peers0:e";
                let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
                r.extend_from_slice(body);
                let _ = s.write_all(&r).await;
            } else {
                held.push(s); // keep the socket open and say nothing
            }
        }
    });
    let data = content(50_000);
    let d = Tmp::new("grace3");
    std::fs::write(d.0.join("blob"), &data).unwrap();
    let url = format!("http://{addr}/announce");
    let e = Engine::start(cfg()).await.unwrap();
    let _h = e.add_torrent(&torrent_with_trackers(&data, &[&[url.as_str()]]), &d.0).await.unwrap();
    until("first announce answered", || count.load(std::sync::atomic::Ordering::SeqCst) >= 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t0 = std::time::Instant::now();
    let finished = e.shutdown_graceful(Duration::from_millis(600)).await;
    let took = t0.elapsed();
    assert!(!finished, "the silent tracker never answered, so not every farewell completed");
    assert!(
        took >= Duration::from_millis(500) && took < Duration::from_millis(1500),
        "waited {took:?} for a 600 ms grace"
    );
    assert!(count.load(std::sync::atomic::Ordering::SeqCst) >= 2, "the farewell was at least attempted");
}

#[tokio::test]
async fn graceful_shutdown_is_instant_with_no_torrents_and_with_an_unreachable_tracker() {
    let e = Engine::start(cfg()).await.unwrap();
    let t0 = std::time::Instant::now();
    assert!(e.shutdown_graceful(Duration::from_secs(5)).await);
    assert!(t0.elapsed() < Duration::from_millis(200));
    let d = Tmp::new("grace4");
    let data = content(40_000);
    std::fs::write(d.0.join("blob"), &data).unwrap();
    let e = Engine::start(cfg()).await.unwrap();
    let _h = e.add_torrent(&torrent_with_trackers(&data, &[&["http://127.0.0.1:1/announce"]]), &d.0).await.unwrap(); // refuses connections
    let t0 = std::time::Instant::now();
    assert!(e.shutdown_graceful(Duration::from_secs(5)).await);
    assert!(t0.elapsed() < Duration::from_millis(500), "{:?}", t0.elapsed());
}
