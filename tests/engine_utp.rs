//! The engine over uTP: which transport carries a download, the fallback between them, and the shared UDP port.

use rustorrent::dht::DhtConfig;
use rustorrent::engine::{Engine, EngineConfig, TorrentHandle, UtpMode};
use rustorrent::metainfo::Metainfo;
use rustorrent::mse::Encryption;
use rustorrent::utp::UtpConfig;
use sha1::{Digest, Sha1};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}
fn make_torrent(name: &str, content: &[u8]) -> Vec<u8> {
    let plen = 32 * 1024;
    let mut pieces = Vec::new();
    for c in content.chunks(plen) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    let mut info = format!("d6:lengthi{}e4:name", content.len()).into_bytes();
    info.extend(bstr(name.as_bytes()));
    info.extend(format!("12:piece lengthi{plen}e6:pieces").bytes());
    info.extend(bstr(&pieces));
    info.push(b'e');
    let mut t = b"d4:info".to_vec();
    t.extend(info);
    t.push(b'e');
    t
}
fn content(n: usize, seed: u32) -> Vec<u8> {
    (0..n).map(|i| (i as u32).wrapping_mul(2654435761).wrapping_add(seed) as u8 ^ (i >> 9) as u8).collect()
}
struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-utp-{tag}-{}", std::process::id()));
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
fn cfg(mode: UtpMode) -> EngineConfig {
    EngineConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        utp: mode,
        utp_config: UtpConfig {
            min_rto: Duration::from_millis(100),
            linger: Duration::from_millis(200),
            ..Default::default()
        },
        ..Default::default()
    }
}
async fn done(h: &TorrentHandle) {
    tokio::time::timeout(Duration::from_secs(30), h.wait_complete()).await.expect("download timed out");
}
async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for: {what}");
}

struct Pair {
    seeder: Engine,
    leecher: Engine,
    handle: TorrentHandle,
    data: Vec<u8>,
    _dirs: (Tmp, Tmp),
    out: PathBuf,
    /// From telling the leecher where the seeder is until the download finished.
    took: Duration,
}

/// Seed `size` bytes from an engine in `seed` mode and download them with one in `leech` mode.
async fn transfer(tag: &str, seed: UtpMode, leech: UtpMode, size: usize) -> Pair {
    let data = content(size, 7);
    let torrent = make_torrent("blob", &data);
    let (sd, ld) = (Tmp::new(&format!("{tag}s")), Tmp::new(&format!("{tag}l")));
    std::fs::write(sd.0.join("blob"), &data).unwrap();
    let seeder = Engine::start(cfg(seed)).await.unwrap();
    let s = seeder.add_torrent(&torrent, &sd.0).await.unwrap();
    done(&s).await;
    let leecher = Engine::start(cfg(leech)).await.unwrap();
    let handle = leecher.add_torrent(&torrent, &ld.0).await.unwrap();
    let t0 = Instant::now();
    handle.add_peer(seeder.listen_addr().expect("the seeder listens somewhere"));
    done(&handle).await;
    let took = t0.elapsed();
    let out = ld.0.join("blob");
    Pair { seeder, leecher, handle, data, _dirs: (sd, ld), out, took }
}

#[tokio::test]
async fn a_download_runs_over_utp_alone() {
    let p = transfer("only", UtpMode::Only, UtpMode::Only, 1_500_000).await;
    assert_eq!(std::fs::read(&p.out).unwrap(), p.data);
    let peers = p.handle.peers();
    assert_eq!(peers.len(), 1);
    assert!(peers[0].utp, "the leecher's only connection must be uTP");
    assert!(p.seeder.utp_connections() >= 1 && p.leecher.utp_connections() >= 1);
}

#[tokio::test]
async fn with_utp_off_nothing_listens_on_udp_and_peers_are_tcp() {
    let p = transfer("off", UtpMode::Off, UtpMode::Off, 400_000).await;
    assert_eq!(std::fs::read(&p.out).unwrap(), p.data);
    assert!(p.seeder.utp_addr().is_none() && p.leecher.utp_addr().is_none());
    assert!(p.handle.peers().iter().all(|x| !x.utp));
    assert_eq!(p.leecher.utp_connections(), 0);
}

#[tokio::test]
async fn auto_prefers_tcp_when_tcp_connects() {
    let p = transfer("auto", UtpMode::Auto, UtpMode::Auto, 800_000).await;
    assert_eq!(std::fs::read(&p.out).unwrap(), p.data);
    assert!(p.handle.peers().iter().all(|x| !x.utp), "TCP connects at once on loopback and gets the head start");
    assert_eq!(p.leecher.utp_connections(), 0, "the uTP attempt must not even have started");
}

#[tokio::test]
async fn auto_falls_back_to_utp_when_tcp_is_refused() {
    // the seeder has no TCP socket: connecting to its port is refused, so the uTP attempt starts at once
    let p = transfer("fallback", UtpMode::Only, UtpMode::Auto, 800_000).await;
    assert_eq!(std::fs::read(&p.out).unwrap(), p.data);
    assert!(p.handle.peers().iter().all(|x| x.utp));
    // uTP starts when TCP's 0.75 s head start is over (Windows reports a refused connection slowly, so it cannot
    // start sooner); what matters is that the engine does not wait out TCP's whole connect timeout
    assert!(p.took < Duration::from_secs(4), "waited for TCP instead of falling back: {:?}", p.took);
}

#[tokio::test]
async fn a_utp_only_engine_has_its_udp_port_as_its_listen_address() {
    let e = Engine::start(cfg(UtpMode::Only)).await.unwrap();
    let (l, u) = (e.listen_addr().unwrap(), e.utp_addr().unwrap());
    assert_eq!(l, u);
    assert_ne!(u.port(), 0);
}

#[tokio::test]
async fn a_magnet_link_fetches_its_metadata_over_utp() {
    let data = content(500_000, 9);
    let torrent = make_torrent("blob", &data);
    let hash = Metainfo::parse(&torrent).unwrap().info_hash;
    let sd = Tmp::new("magS");
    std::fs::write(sd.0.join("blob"), &data).unwrap();
    let seeder = Engine::start(cfg(UtpMode::Only)).await.unwrap();
    let s = seeder.add_torrent(&torrent, &sd.0).await.unwrap();
    done(&s).await;
    let leecher = Engine::start(cfg(UtpMode::Auto)).await.unwrap();
    let ld = Tmp::new("magL");
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let uri = format!("magnet:?xt=urn:btih:{hex}&x.pe={}", seeder.listen_addr().unwrap());
    let l = leecher.add_magnet(&uri, &ld.0).await.expect("metadata over uTP");
    done(&l).await;
    assert_eq!(std::fs::read(ld.0.join("blob")).unwrap(), data);
    assert!(l.peers().iter().all(|x| x.utp));
}

#[tokio::test]
async fn a_magnet_link_tries_its_only_peer_again() {
    let data = content(100_000, 4);
    let torrent = make_torrent("blob", &data);
    let hash = Metainfo::parse(&torrent).unwrap().info_hash;
    let sd = Tmp::new("againS");
    std::fs::write(sd.0.join("blob"), &data).unwrap();
    let seeder = Engine::start(cfg(UtpMode::Off)).await.unwrap();
    let s = seeder.add_torrent(&torrent, &sd.0).await.unwrap();
    done(&s).await;
    // in front of the seeder, a door that is slammed on the first caller
    let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (at, behind) = (door.local_addr().unwrap(), seeder.listen_addr().unwrap());
    tokio::spawn(async move {
        drop(door.accept().await);
        while let Ok((mut from, _)) = door.accept().await {
            tokio::spawn(async move {
                if let Ok(mut to) = tokio::net::TcpStream::connect(behind).await {
                    let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
                }
            });
        }
    });
    // without encryption there is one attempt per try, so only a second try can succeed
    let leecher = Engine::start(EngineConfig {
        encryption: Encryption::Off,
        metadata_timeout: Duration::from_secs(20),
        ..cfg(UtpMode::Off)
    })
    .await
    .unwrap();
    let ld = Tmp::new("againL");
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let uri = format!("magnet:?xt=urn:btih:{hex}&x.pe={at}");
    let l = leecher.add_magnet(&uri, &ld.0).await.expect("metadata on the second try");
    done(&l).await;
    assert_eq!(std::fs::read(ld.0.join("blob")).unwrap(), data);
}

#[tokio::test]
async fn one_seeder_serves_tcp_and_utp_peers_at_the_same_time() {
    let data = content(1_000_000, 3);
    let torrent = make_torrent("blob", &data);
    let sd = Tmp::new("mixS");
    std::fs::write(sd.0.join("blob"), &data).unwrap();
    let seeder = Engine::start(cfg(UtpMode::Auto)).await.unwrap();
    let s = seeder.add_torrent(&torrent, &sd.0).await.unwrap();
    done(&s).await;
    let addr = seeder.listen_addr().unwrap();
    let (tcp_dir, utp_dir) = (Tmp::new("mixT"), Tmp::new("mixU"));
    let tcp_leech = Engine::start(cfg(UtpMode::Off)).await.unwrap();
    let utp_leech = Engine::start(cfg(UtpMode::Only)).await.unwrap();
    let a = tcp_leech.add_torrent(&torrent, &tcp_dir.0).await.unwrap();
    let b = utp_leech.add_torrent(&torrent, &utp_dir.0).await.unwrap();
    a.add_peer(addr);
    b.add_peer(addr);
    tokio::join!(done(&a), done(&b));
    assert_eq!(std::fs::read(tcp_dir.0.join("blob")).unwrap(), data);
    assert_eq!(std::fs::read(utp_dir.0.join("blob")).unwrap(), data);
    until("both leechers visible to the seeder", || s.peers().len() == 2).await;
    let kinds: Vec<bool> = s.peers().iter().map(|p| p.utp).collect();
    assert!(kinds.contains(&true) && kinds.contains(&false), "one peer per transport: {kinds:?}");
}

#[tokio::test]
async fn the_dht_and_utp_share_one_udp_port() {
    // pick a port that is free for both TCP and UDP
    let port = loop {
        let t = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p = t.local_addr().unwrap().port();
        if std::net::UdpSocket::bind(("127.0.0.1", p)).is_ok() {
            break p;
        }
    };
    let bind: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let dht = |bootstrap: Vec<String>, bind| {
        Some(DhtConfig { bind, bootstrap, query_timeout: Duration::from_millis(400), ..Default::default() })
    };
    let hub =
        Engine::start(EngineConfig { listen: Some(bind), dht: dht(vec![], bind), ..cfg(UtpMode::Auto) }).await.unwrap();
    assert_eq!(hub.dht().unwrap().local_addr(), bind, "the DHT node is on the shared port");
    assert_eq!(hub.utp_addr(), Some(bind), "and so is uTP");

    // the DHT works on it: another node bootstraps through the hub
    let other = Engine::start(EngineConfig {
        dht: dht(vec![bind.to_string()], "127.0.0.1:0".parse().unwrap()),
        ..cfg(UtpMode::Off)
    })
    .await
    .unwrap();
    let n = tokio::time::timeout(Duration::from_secs(10), other.dht().unwrap().bootstrap()).await.unwrap();
    assert!(n >= 1, "the hub must have answered the DHT query that arrived on the shared socket");
    until("hub learned the other node", || hub.dht().unwrap().node_count() >= 1).await;

    // and uTP works on it at the same time
    let data = content(600_000, 5);
    let torrent = make_torrent("blob", &data);
    let (sd, ld) = (Tmp::new("shS"), Tmp::new("shL"));
    std::fs::write(sd.0.join("blob"), &data).unwrap();
    let s = hub.add_torrent(&torrent, &sd.0).await.unwrap();
    done(&s).await;
    let leech = Engine::start(cfg(UtpMode::Only)).await.unwrap();
    let h = leech.add_torrent(&torrent, &ld.0).await.unwrap();
    h.add_peer(bind);
    done(&h).await;
    assert_eq!(std::fs::read(ld.0.join("blob")).unwrap(), data);
    assert!(h.peers().iter().all(|p| p.utp));
}

#[tokio::test]
async fn a_busy_udp_port_costs_only_utp() {
    // TCP on that port number must be free and UDP taken. A free UDP port does not promise the first: Windows
    // reserves TCP and UDP ports separately, so ask.
    let (squatter, port) = loop {
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = udp.local_addr().unwrap().port();
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            break (udp, port);
        }
    };
    let e = Engine::start(EngineConfig {
        listen: Some(format!("127.0.0.1:{port}").parse().unwrap()),
        ..cfg(UtpMode::Auto)
    })
    .await
    .expect("must still start");
    assert!(e.listen_addr().is_some());
    assert!(e.utp_addr().is_none(), "no uTP, since its port is taken");
    drop(squatter);
}

#[tokio::test]
async fn a_peer_stops_being_utp_when_its_connection_ends() {
    let p = transfer("gone", UtpMode::Only, UtpMode::Only, 300_000).await;
    assert!(p.handle.peers().iter().all(|x| x.utp));
    p.seeder.shutdown(); // the seeder drops its connections: the leecher's one ends
    until("the peer to be gone", || p.handle.peers().is_empty()).await;
    assert_eq!(p.handle.peers().len(), 0);
}

#[tokio::test]
async fn a_utp_only_engine_does_not_dial_tcp() {
    // a plain TCP listener that would take the connection if the engine tried it
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let (d, data) = (Tmp::new("notcp"), content(100_000, 1));
    let torrent = make_torrent("blob", &data);
    let e = Engine::start(cfg(UtpMode::Only)).await.unwrap();
    let h = e.add_torrent(&torrent, &d.0).await.unwrap();
    h.add_peer(addr);
    let accepted = tokio::time::timeout(Duration::from_millis(2500), tcp.accept()).await;
    assert!(accepted.is_err(), "--utp-only must never open a TCP connection");
}

#[tokio::test]
async fn a_utp_only_engine_whose_udp_port_is_busy_still_never_falls_back_to_tcp() {
    let squatter = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let busy = squatter.local_addr().unwrap();
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (d, data) = (Tmp::new("busyonly"), content(100_000, 2));
    let torrent = make_torrent("blob", &data);
    let e = Engine::start(EngineConfig { listen: Some(busy), ..cfg(UtpMode::Only) }).await.unwrap();
    assert!(e.utp_addr().is_none());
    let h = e.add_torrent(&torrent, &d.0).await.unwrap();
    h.add_peer(tcp.local_addr().unwrap());
    assert!(tokio::time::timeout(Duration::from_millis(2500), tcp.accept()).await.is_err());
}
