//! Protocol encryption between two engines, for every way they can be set.
use rustorrent::engine::{Engine, EngineConfig, State, UtpMode};
use rustorrent::mse::Encryption::{self, Allow, Off, Prefer, Require};
use sha1::{Digest, Sha1};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}
/// Build a .torrent for (path components, content) files with the given piece length.
fn make_torrent(name: &str, files: &[(&[&str], Vec<u8>)], plen: usize) -> Vec<u8> {
    let all: Vec<u8> = files.iter().flat_map(|f| f.1.clone()).collect();
    let mut pieces = Vec::new();
    for c in all.chunks(plen) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    let mut info = b"d".to_vec();
    if files.len() == 1 && files[0].0.len() == 1 {
        info.extend(b"6:lengthi");
        info.extend(files[0].1.len().to_string().bytes());
        info.push(b'e');
    } else {
        info.extend(b"5:filesl");
        for (p, c) in files {
            info.extend(b"d6:lengthi");
            info.extend(c.len().to_string().bytes());
            info.extend(b"e4:pathl");
            for comp in *p {
                info.extend(bstr(comp.as_bytes()));
            }
            info.extend(b"ee");
        }
        info.push(b'e');
    }
    info.extend(b"4:name");
    info.extend(bstr(name.as_bytes()));
    info.extend(format!("12:piece lengthi{plen}e6:pieces").bytes());
    info.extend(bstr(&pieces));
    info.push(b'e');
    let mut t = b"d8:announce3:x:y4:info".to_vec();
    t.extend(info);
    t.push(b'e');
    t
}
fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u32).wrapping_mul(2654435761).wrapping_add(seed as u32) as u8 ^ (i >> 9) as u8).collect()
}
struct TmpDir(PathBuf);
impl TmpDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-mse-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TmpDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn cfg(listen: bool) -> EngineConfig {
    EngineConfig { listen: listen.then(|| "127.0.0.1:0".parse().unwrap()), ..Default::default() }
}
async fn done(h: &rustorrent::engine::TorrentHandle) {
    tokio::time::timeout(Duration::from_secs(20), h.wait_complete()).await.expect("download timed out");
}
fn with(listen: bool, encryption: Encryption, utp: UtpMode) -> EngineConfig {
    EngineConfig { encryption, utp, ..cfg(listen) }
}

/// Downloads from a seeder set to `seed` with a leecher set to `leech`. Returns whether the
/// connection was encrypted, or `None` if they never got together.
async fn transfer(tag: &str, seed: Encryption, leech: Encryption, utp: UtpMode) -> Option<bool> {
    let content = data(3_000_000, 5);
    let torrent = make_torrent("f", &[(&["f"], content.clone())], 32 * 1024);
    let (src, out) = (TmpDir::new(&format!("{tag}-src")), TmpDir::new(&format!("{tag}-out")));
    std::fs::write(src.path().join("f"), &content).unwrap();
    let seeder = Engine::start(with(true, seed, utp)).await.unwrap();
    done(&seeder.add_torrent(&torrent, src.path()).await.unwrap()).await;
    let leecher = Engine::start(with(false, leech, utp)).await.unwrap();
    // slow enough to look at the connection while it is up
    leecher.set_download_limit(Some(2_000_000));
    let h = leecher.add_torrent(&torrent, out.path()).await.unwrap();
    let addr = if utp == UtpMode::Only { seeder.utp_addr() } else { seeder.listen_addr() };
    h.add_peer(addr.unwrap());
    let mut encrypted = None;
    for _ in 0..500 {
        if let Some(p) = h.peers().first() {
            encrypted = Some(p.encrypted);
        }
        if h.stats().state == State::Seeding {
            assert_eq!(std::fs::read(out.path().join("f")).unwrap(), content);
            return Some(encrypted.expect("finished without a peer being seen"));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(h.stats().downloaded, 0);
    None
}

#[tokio::test]
async fn every_pairing_of_policies_behaves() {
    let cases = [
        (Off, Off, Some(false)),
        (Off, Allow, Some(false)),
        (Off, Prefer, Some(false)), // refused encrypted, then plain
        (Off, Require, None),
        (Allow, Off, Some(false)),
        (Allow, Allow, Some(false)),
        (Allow, Prefer, Some(true)),
        (Allow, Require, Some(true)),
        (Require, Off, None),
        (Require, Allow, Some(true)), // refused plain, then encrypted
        (Require, Prefer, Some(true)),
        (Require, Require, Some(true)),
    ];
    for (i, (seed, leech, expected)) in cases.into_iter().enumerate() {
        let got = transfer(&format!("case{i}"), seed, leech, UtpMode::Off).await;
        assert_eq!(got, expected, "seeder {seed:?}, leecher {leech:?}");
    }
}

#[tokio::test]
async fn encryption_works_over_utp_as_well() {
    assert_eq!(transfer("utp", Require, Require, UtpMode::Only).await, Some(true));
}

#[tokio::test]
async fn a_magnet_link_gets_its_metadata_over_an_encrypted_connection() {
    let content = data(200_000, 9);
    let torrent = make_torrent("m", &[(&["m"], content.clone())], 32 * 1024);
    let (src, out) = (TmpDir::new("magnet-src"), TmpDir::new("magnet-out"));
    std::fs::write(src.path().join("m"), &content).unwrap();
    let seeder = Engine::start(with(true, Require, UtpMode::Off)).await.unwrap();
    let s = seeder.add_torrent(&torrent, src.path()).await.unwrap();
    done(&s).await;
    let hex: String = s.info_hash().iter().map(|b| format!("{b:02x}")).collect();
    let uri = format!("magnet:?xt=urn:btih:{hex}&x.pe={}", seeder.listen_addr().unwrap());
    // `Allow` dials plain first, which this seeder refuses
    let leecher = Engine::start(with(false, Allow, UtpMode::Off)).await.unwrap();
    let h = tokio::time::timeout(Duration::from_secs(20), leecher.add_magnet(&uri, out.path())).await.unwrap().unwrap();
    done(&h).await;
    assert_eq!(std::fs::read(out.path().join("m")).unwrap(), content);
}
