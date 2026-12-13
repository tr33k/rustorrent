//! BitTorrent v2 and hybrid torrents (BEP 52). The fixtures come from `tests/data/make_v2.py`, an implementation
//! of the hashing that is independent of the client's.
use rustorrent::engine::{Engine, EngineConfig};
use rustorrent::merkle;
use rustorrent::metainfo::Metainfo;
use std::path::{Path, PathBuf};
use std::time::Duration;

const V2: &[u8] = include_bytes!("data/v2.torrent");
const HYBRID: &[u8] = include_bytes!("data/hybrid.torrent");
const V2_HASH: &str = "b24727fce1d4e090727407932fdcc0d80ed93752179b3210648a6475626537e7";
const HYBRID_V1: &str = "329989808b417077beae18b2b9fa29d3303f6c08";
const HYBRID_V2: &str = "825a05492c423f5df50c799fd7b8034dd207210bcfb4c8f45073da17c72d8553";
const PIECE: u64 = 32768;
const FILES: [(&str, usize); 5] =
    [("a.bin", 200_000), ("b/c.bin", 5), ("d.bin", 32768), ("e.bin", 0), ("f.bin", 40_000)];

fn content(index: usize, len: usize) -> Vec<u8> {
    (0..len).map(|i| (((i * 31) ^ (i >> 8) ^ (index * 101)) & 0xff) as u8).collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tc-v2-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn lay_out(root: &Path) {
    for (i, (path, len)) in FILES.iter().enumerate() {
        let p = root.join("v2").join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content(i, *len)).unwrap();
    }
}

fn check(root: &Path) {
    for (i, (path, len)) in FILES.iter().enumerate() {
        let got = std::fs::read(root.join("v2").join(path)).unwrap();
        assert!(got == content(i, *len), "{path} differs");
    }
    assert!(!root.join("v2/.pad").exists(), "padding must stay off the disk");
}

async fn engine() -> Engine {
    let listen = Some("127.0.0.1:0".parse().unwrap());
    Engine::start(EngineConfig { listen, ..Default::default() }).await.unwrap()
}

#[test]
fn a_v2_torrent_parses_to_the_hashes_the_reference_computed() {
    let m = Metainfo::parse(V2).unwrap();
    assert_eq!(hex(&m.info_hash_v2.unwrap()), V2_HASH);
    assert_eq!(hex(&m.info_hash), V2_HASH[..40], "the wire uses the first 20 bytes");
    assert_eq!(m.total_length, FILES.iter().map(|f| f.1 as u64).sum::<u64>());
    // 200,000 bytes is 7 pieces, then one each, then two: every file starts a new one
    assert_eq!(m.num_pieces(), 7 + 1 + 1 + 2);
    assert!(m.pieces.is_empty() && m.v2.is_some());
    assert!(m.files.iter().filter(|f| f.length > 0).all(|f| f.offset % PIECE == 0));
    assert_eq!(m.piece_len(6), Some(200_000 - 6 * PIECE), "the last piece of a file is short");
    assert_eq!(m.piece_len(7), Some(5));
}

#[test]
fn a_hybrid_torrent_is_read_as_v1_and_remembers_its_v2_hash() {
    let m = Metainfo::parse(HYBRID).unwrap();
    assert_eq!(hex(&m.info_hash), HYBRID_V1);
    assert_eq!(hex(&m.info_hash_v2.unwrap()), HYBRID_V2);
    assert!(m.v2.is_none());
    assert_eq!(m.files.iter().filter(|f| f.pad).count(), 2, "d.bin ends on a boundary by itself");
    assert_eq!(m.files.iter().filter(|f| !f.pad).count(), FILES.len());
}

#[test]
fn a_piece_layer_that_does_not_match_its_root_is_refused() {
    let mut bad = V2.to_vec();
    let at = bad.windows(15).position(|w| w == b"12:piece layers").unwrap();
    let last = bad.len() - 5;
    assert!(last > at + 100);
    bad[last] ^= 1;
    assert!(Metainfo::parse(&bad).is_err());
}

/// Seed `torrent` from disk and fetch it through `add`.
async fn swarm(tag: &str, torrent: &[u8], magnet_hash: Option<&str>) {
    let (from, to) = (dir(&format!("{tag}-a")), dir(&format!("{tag}-b")));
    lay_out(&from);
    let seeder = engine().await;
    let s = seeder.add_torrent(torrent, &from).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), s.wait_complete()).await.expect("the seeder's data must verify");
    let at = seeder.listen_addr().unwrap();
    let leecher = engine().await;
    let h = match magnet_hash {
        None => {
            let h = leecher.add_torrent(torrent, &to).await.unwrap();
            h.add_peer(at);
            h
        }
        Some(hash) => {
            let link = format!("magnet:?xt=urn:btmh:1220{hash}&x.pe={at}");
            tokio::time::timeout(Duration::from_secs(30), leecher.add_magnet(&link, &to)).await.unwrap().unwrap()
        }
    };
    tokio::time::timeout(Duration::from_secs(30), h.wait_complete()).await.expect("download");
    check(&to);
    let _ = (std::fs::remove_dir_all(from), std::fs::remove_dir_all(to));
}

#[tokio::test]
async fn downloads_a_v2_torrent() {
    swarm("file", V2, None).await;
}

#[tokio::test]
async fn downloads_a_v2_magnet_fetching_the_piece_layers_from_the_peer() {
    swarm("magnet", V2, Some(V2_HASH)).await;
}

#[tokio::test]
async fn downloads_a_hybrid_torrent_without_writing_the_padding() {
    swarm("hybrid", HYBRID, None).await;
}

/// A layer longer than one hash request may ask for.
#[tokio::test]
async fn a_long_piece_layer_arrives_in_several_requests() {
    const P: usize = 16384;
    let data = content(9, 700 * P + 100);
    let layer: Vec<[u8; 32]> = data.chunks(P).map(|c| merkle::data_root(c, 1)).collect();
    let root = merkle::root(layer.clone(), layer.len().next_power_of_two(), [0; 32]);
    let mut info = format!("d9:file treed4:blobd0:d6:lengthi{}e11:pieces root32:", data.len()).into_bytes();
    info.extend_from_slice(&root);
    info.extend_from_slice(format!("eee12:meta versioni2e4:name4:blob12:piece lengthi{P}ee").as_bytes());
    let mut torrent = b"d4:info".to_vec();
    torrent.extend_from_slice(&info);
    torrent.extend_from_slice(b"12:piece layersd32:");
    torrent.extend_from_slice(&root);
    torrent.extend_from_slice(format!("{}:", layer.len() * 32).as_bytes());
    torrent.extend_from_slice(&layer.concat());
    torrent.extend_from_slice(b"ee");

    let (from, to) = (dir("long-a"), dir("long-b"));
    std::fs::create_dir_all(&from).unwrap();
    std::fs::write(from.join("blob"), &data).unwrap();
    let seeder = engine().await;
    let s = seeder.add_torrent(&torrent, &from).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), s.wait_complete()).await.expect("the seeder's data must verify");
    let hash = hex(&merkle::data_root(&info, 1));
    let link = format!("magnet:?xt=urn:btmh:1220{hash}&x.pe={}", seeder.listen_addr().unwrap());
    let leecher = engine().await;
    let h = tokio::time::timeout(Duration::from_secs(30), leecher.add_magnet(&link, &to)).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(60), h.wait_complete()).await.expect("download");
    assert!(std::fs::read(to.join("blob")).unwrap() == data);
    let _ = (std::fs::remove_dir_all(from), std::fs::remove_dir_all(to));
}
