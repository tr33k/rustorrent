//! IPv6 (BEP 7 peers, BEP 32 DHT), over `::1`. A machine without IPv6 loopback skips these.
use rustorrent::dht::{Dht, DhtConfig};
use rustorrent::engine::UtpMode;
use rustorrent::engine::{Engine, EngineConfig};
use sha1::{Digest, Sha1};
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

fn have_v6() -> bool {
    std::net::UdpSocket::bind("[::1]:0").is_ok()
}

fn dht_cfg(bind: &str, bootstrap: Vec<String>) -> DhtConfig {
    DhtConfig { bind: bind.parse().unwrap(), bootstrap, query_timeout: Duration::from_secs(1), ..Default::default() }
}

#[tokio::test]
async fn two_nodes_find_each_other_and_a_peer_over_ipv6() {
    if !have_v6() {
        return;
    }
    let router = Dht::start(dht_cfg("[::1]:0", vec![])).await.unwrap();
    let boot = vec![router.local_addr().to_string()];
    let a = Dht::start(dht_cfg("[::1]:0", boot.clone())).await.unwrap();
    let b = Dht::start(dht_cfg("[::1]:0", boot)).await.unwrap();
    a.bootstrap().await;
    b.bootstrap().await;
    let hash = [7; 20];
    assert!(a.announce(hash, 4321).await.announced_to > 0, "nobody took the announce");
    let want: SocketAddr = "[::1]:4321".parse().unwrap();
    assert_eq!(b.get_peers(hash).await, [want]);
}

#[tokio::test]
async fn a_node_ignores_the_other_family() {
    if !have_v6() {
        return;
    }
    let v4 = Dht::start(dht_cfg("127.0.0.1:0", vec![])).await.unwrap();
    let v6 = Dht::start(dht_cfg("[::1]:0", vec![])).await.unwrap();
    assert!(!v4.add_node(v6.local_addr()).await);
    assert!(!v6.add_node(v4.local_addr()).await);
    assert_eq!((v4.node_count(), v6.node_count()), (0, 0));
}

const PLEN: usize = 32 * 1024;

fn torrent(data: &[u8]) -> Vec<u8> {
    let mut pieces = Vec::new();
    for c in data.chunks(PLEN) {
        pieces.extend_from_slice(&Sha1::digest(c));
    }
    let mut t = format!("d4:infod6:lengthi{}e4:name4:blob12:piece lengthi{PLEN}e6:pieces{}:", data.len(), pieces.len())
        .into_bytes();
    t.extend(pieces);
    t.extend_from_slice(b"ee");
    t
}

fn dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("tc-v6-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Seed on one engine, fetch on another that is only ever told the seeder's IPv6 address.
async fn over_ipv6(tag: &str, utp: UtpMode) {
    if !have_v6() {
        return;
    }
    let data: Vec<u8> = (0..400_000).map(|i| ((i * 13) ^ (i >> 9)) as u8).collect();
    let (from, to): (std::path::PathBuf, std::path::PathBuf) = (dir(&format!("{tag}-a")), dir(&format!("{tag}-b")));
    std::fs::write(from.join("blob"), &data).unwrap();
    let cfg = || EngineConfig { listen: Some("127.0.0.1:0".parse().unwrap()), utp, ..Default::default() };
    let seeder = Engine::start(cfg()).await.unwrap();
    let at = seeder.listen_addr6().expect("an IPv6 listener beside the IPv4 one");
    assert!(at.is_ipv6(), "{at}");
    let s = seeder.add_torrent(&torrent(&data), &from).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), s.wait_complete()).await.unwrap();
    let leecher = Engine::start(cfg()).await.unwrap();
    let h = leecher.add_torrent(&torrent(&data), Path::new(&to)).await.unwrap();
    h.add_peer(at);
    tokio::time::timeout(Duration::from_secs(30), h.wait_complete()).await.expect("download");
    assert!(std::fs::read(to.join("blob")).unwrap() == data);
    let _ = (std::fs::remove_dir_all(from), std::fs::remove_dir_all(to));
}

#[tokio::test]
async fn downloads_over_ipv6_tcp() {
    over_ipv6("tcp", UtpMode::Off).await;
}

#[tokio::test]
async fn downloads_over_ipv6_utp() {
    over_ipv6("utp", UtpMode::Only).await;
}

#[tokio::test]
async fn ipv6_can_be_turned_off() {
    let listen = Some("127.0.0.1:0".parse().unwrap());
    let e = Engine::start(EngineConfig { listen, ipv6: false, ..Default::default() }).await.unwrap();
    assert!(e.listen_addr6().is_none() && e.dht6().is_none());
}
