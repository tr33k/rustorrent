//! Local peer discovery between two engines, over loopback: nothing is sent to a real network.
use rustorrent::engine::{Engine, EngineConfig};
use rustorrent::lsd::LsdConfig;
use sha1::{Digest, Sha1};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::UdpSocket;

const PLEN: usize = 32 * 1024;

fn torrent(data: &[u8], private: bool) -> Vec<u8> {
    let mut pieces = Vec::new();
    for c in data.chunks(PLEN) {
        pieces.extend_from_slice(&Sha1::digest(c));
    }
    let mut t = format!("d4:infod6:lengthi{}e4:name4:blob12:piece lengthi{PLEN}e6:pieces{}:", data.len(), pieces.len())
        .into_bytes();
    t.extend(pieces);
    t.extend_from_slice(if private { b"7:privatei1eee" } else { b"ee" });
    t
}

/// Stands in for the multicast group: what one engine sends here is passed on to the others. Each engine takes
/// whatever port is free, so no port is picked first and bound later, when something else may hold it.
async fn group() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut members, mut buf) = (HashSet::new(), [0u8; 1500]);
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf).await else { continue };
            members.insert(from);
            for &to in members.iter().filter(|&&to| to != from) {
                let _ = socket.send_to(&buf[..n], to).await;
            }
        }
    });
    addr
}

/// Two engines told of each other only through discovery. Does the download finish?
async fn found(tag: &str, private: bool) -> bool {
    let data: Vec<u8> = (0..200_000).map(|i| (i % 241) as u8).collect();
    let at = |side: &str| std::env::temp_dir().join(format!("tc-lsd-{tag}-{side}-{}", std::process::id()));
    let (from, to) = (at("a"), at("b"));
    let _ = (std::fs::remove_dir_all(&from), std::fs::remove_dir_all(&to));
    std::fs::create_dir_all(&from).unwrap();
    std::fs::write(from.join("blob"), &data).unwrap();
    let group = group().await;
    let cfg = || EngineConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        lsd: Some(LsdConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            send_to: group,
            interval: Duration::from_secs(1),
        }),
        ..Default::default()
    };
    let seeder = Engine::start(cfg()).await.unwrap();
    let s = seeder.add_torrent(&torrent(&data, private), &from).await.unwrap();
    s.wait_complete().await;
    let leecher = Engine::start(cfg()).await.unwrap();
    let h = leecher.add_torrent(&torrent(&data, private), &to).await.unwrap();
    let done = tokio::time::timeout(Duration::from_secs(5), h.wait_complete()).await.is_ok();
    let _ = (std::fs::remove_dir_all(from), std::fs::remove_dir_all(to));
    done
}

#[tokio::test]
async fn peers_find_each_other() {
    assert!(found("open", false).await);
}

#[tokio::test]
async fn private_torrents_are_never_announced() {
    assert!(!found("private", true).await);
}
