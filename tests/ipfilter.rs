//! `EngineConfig::ip_filter` on both sides of a connection.
use rustorrent::engine::{Engine, EngineConfig, UtpMode};
use rustorrent::ipfilter::IpFilter;
use sha1::{Digest, Sha1};
use std::sync::Arc;
use std::time::Duration;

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

/// Does a download from a seeder on this machine finish, with these filters?
async fn downloads(tag: &str, utp: UtpMode, seeder_blocks: &str, leecher_blocks: &str) -> bool {
    let data: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
    let at = |side: &str| std::env::temp_dir().join(format!("tc-ipf-{tag}-{side}-{}", std::process::id()));
    let (from, to) = (at("a"), at("b"));
    let _ = (std::fs::remove_dir_all(&from), std::fs::remove_dir_all(&to));
    std::fs::create_dir_all(&from).unwrap();
    std::fs::write(from.join("blob"), &data).unwrap();
    let cfg = |blocks: &str| EngineConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        utp,
        ip_filter: Some(Arc::new(IpFilter::parse(blocks).unwrap())),
        ..Default::default()
    };
    let seeder = Engine::start(cfg(seeder_blocks)).await.unwrap();
    let s = seeder.add_torrent(&torrent(&data), &from).await.unwrap();
    s.wait_complete().await;
    let leecher = Engine::start(cfg(leecher_blocks)).await.unwrap();
    let h = leecher.add_torrent(&torrent(&data), &to).await.unwrap();
    h.add_peer(seeder.listen_addr().unwrap());
    let done = tokio::time::timeout(Duration::from_secs(3), h.wait_complete()).await.is_ok();
    let _ = (std::fs::remove_dir_all(from), std::fs::remove_dir_all(to));
    done
}

#[tokio::test]
async fn a_filter_that_does_not_match_changes_nothing() {
    assert!(downloads("open", UtpMode::Off, "10.0.0.0/8", "10.0.0.0/8").await);
}

#[tokio::test]
async fn blocked_peers_are_not_dialed() {
    assert!(!downloads("dial", UtpMode::Off, "", "127.0.0.0/8").await);
}

#[tokio::test]
async fn blocked_peers_are_not_accepted_over_tcp_or_utp() {
    assert!(!downloads("tcp", UtpMode::Off, "127.0.0.1", "").await);
    assert!(!downloads("utp", UtpMode::Only, "127.0.0.1", "").await);
}
