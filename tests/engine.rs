use rustorrent::engine::{Engine, EngineConfig, EngineError, State};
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
        let p = std::env::temp_dir().join(format!("tc-engine-{}-{}", tag, std::process::id()));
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
async fn settled(h: &rustorrent::engine::TorrentHandle) {
    for _ in 0..400 {
        if h.stats().state != State::Checking {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("still checking");
}
fn fixture() -> (Vec<u8>, Vec<(Vec<String>, Vec<u8>)>) {
    let files: Vec<(Vec<&str>, Vec<u8>)> = vec![
        (vec!["a.bin"], data(300_000, 1)),
        (vec!["sub", "b.bin"], data(70_000, 2)),
        (vec!["sub", "deep", "c.bin"], data(5, 3)),
    ];
    let refs: Vec<(&[&str], Vec<u8>)> = files.iter().map(|(p, c)| (p.as_slice(), c.clone())).collect();
    let t = make_torrent("pack", &refs, 32 * 1024);
    (t, files.into_iter().map(|(p, c)| (p.into_iter().map(String::from).collect(), c)).collect())
}
fn seed_files(dir: &Path, files: &[(Vec<String>, Vec<u8>)]) {
    for (p, c) in files {
        let mut path = dir.join("pack");
        for comp in p {
            path.push(comp);
        }
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, c).unwrap();
    }
}
fn assert_files(dir: &Path, files: &[(Vec<String>, Vec<u8>)]) {
    for (p, c) in files {
        let mut path = dir.join("pack");
        for comp in p {
            path.push(comp);
        }
        assert_eq!(&std::fs::read(&path).unwrap(), c, "{path:?}");
    }
}

#[tokio::test]
async fn seed_from_existing_files_then_leech_by_dialing() {
    let (torrent, files) = fixture();
    let (sd, ld) = (TmpDir::new("s1"), TmpDir::new("l1"));
    seed_files(sd.path(), &files);
    let seeder = Engine::start(cfg(true)).await.unwrap();
    let leecher = Engine::start(cfg(false)).await.unwrap();

    let s = seeder.add_torrent(&torrent, sd.path()).await.unwrap();
    done(&s).await; // recheck found everything
    assert_eq!(s.stats().state, State::Seeding);

    let l = leecher.add_torrent(&torrent, ld.path()).await.unwrap();
    l.add_peer(seeder.listen_addr().unwrap());
    done(&l).await;
    let st = l.stats();
    assert_eq!(st.state, State::Seeding);
    assert_eq!(st.bytes_done, st.bytes_total);
    assert!(st.downloaded >= st.bytes_total);
    assert_files(ld.path(), &files);
    assert!(s.stats().uploaded >= st.bytes_total);
}

#[tokio::test]
async fn leecher_can_accept_inbound_connection_from_seeder() {
    let (torrent, files) = fixture();
    let (sd, ld) = (TmpDir::new("s2"), TmpDir::new("l2"));
    seed_files(sd.path(), &files);
    let seeder = Engine::start(cfg(false)).await.unwrap();
    let leecher = Engine::start(cfg(true)).await.unwrap();
    let s = seeder.add_torrent(&torrent, sd.path()).await.unwrap();
    let l = leecher.add_torrent(&torrent, ld.path()).await.unwrap();
    settled(&l).await;
    s.add_peer(leecher.listen_addr().unwrap()); // seeder dials the leecher
    done(&l).await;
    assert_files(ld.path(), &files);
}

#[tokio::test]
async fn resumes_partial_download() {
    let (torrent, files) = fixture();
    let (sd, ld) = (TmpDir::new("s3"), TmpDir::new("l3"));
    seed_files(sd.path(), &files);
    // leecher already has the first file only (plus nothing else)
    seed_files(ld.path(), &files[..1]);
    let seeder = Engine::start(cfg(true)).await.unwrap();
    let leecher = Engine::start(cfg(false)).await.unwrap();
    let s = seeder.add_torrent(&torrent, sd.path()).await.unwrap();
    let l = leecher.add_torrent(&torrent, ld.path()).await.unwrap();
    settled(&l).await;
    let before = l.stats();
    assert!(before.pieces_have > 0 && before.pieces_have < before.pieces_total, "{before:?}");
    assert_eq!(before.state, State::Downloading);
    l.add_peer(seeder.listen_addr().unwrap());
    done(&l).await;
    // it only fetched what was missing
    assert!(l.stats().downloaded < l.stats().bytes_total);
    assert_files(ld.path(), &files);
    let _ = s;
}

#[tokio::test]
async fn pause_stops_traffic_and_resume_finishes() {
    let (torrent, files) = fixture();
    let (sd, ld) = (TmpDir::new("s4"), TmpDir::new("l4"));
    seed_files(sd.path(), &files);
    let seeder = Engine::start(cfg(true)).await.unwrap();
    let leecher = Engine::start(cfg(false)).await.unwrap();
    let _s = seeder.add_torrent(&torrent, sd.path()).await.unwrap();
    let l = leecher.add_torrent(&torrent, ld.path()).await.unwrap();
    l.pause();
    l.add_peer(seeder.listen_addr().unwrap()); // ignored while paused, but remembered
    tokio::time::sleep(Duration::from_millis(300)).await;
    // a slow machine may still be checking the files, which is reported ahead of the pause
    while l.stats().state == State::Checking {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(l.stats().peers, 0);
    assert_eq!(l.stats().downloaded, 0);
    assert_eq!(l.stats().state, State::Paused);
    l.resume();
    done(&l).await;
    assert_files(ld.path(), &files);
}

#[tokio::test]
async fn pausing_mid_transfer_drops_peers() {
    let big = vec![(&["big.bin"][..], data(40_000_000, 9))];
    let torrent = make_torrent("big", &big, 256 * 1024);
    let (sd, ld) = (TmpDir::new("s5"), TmpDir::new("l5"));
    std::fs::create_dir_all(sd.path()).unwrap();
    std::fs::write(sd.path().join("big"), &big[0].1).unwrap();
    let seeder = Engine::start(cfg(true)).await.unwrap();
    let leecher = Engine::start(cfg(false)).await.unwrap();
    let _s = seeder.add_torrent(&torrent, sd.path()).await.unwrap();
    let l = leecher.add_torrent(&torrent, ld.path()).await.unwrap();
    l.add_peer(seeder.listen_addr().unwrap());
    for _ in 0..200 {
        if l.stats().peers > 0 && l.stats().downloaded > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    l.pause();
    for _ in 0..200 {
        if l.stats().peers == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(l.stats().peers, 0);
    let d1 = l.stats().downloaded;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(l.stats().downloaded, d1, "no traffic while paused");
    l.resume();
    done(&l).await;
    assert_eq!(std::fs::read(ld.path().join("big")).unwrap(), big[0].1);
}

#[tokio::test]
async fn remove_deletes_only_its_own_files() {
    let (torrent, files) = fixture();
    let d = TmpDir::new("rm");
    seed_files(d.path(), &files);
    std::fs::write(d.path().join("keep.txt"), b"mine").unwrap();
    std::fs::write(d.path().join("pack").join("sub").join("extra.txt"), b"mine too").unwrap();
    let e = Engine::start(cfg(false)).await.unwrap();
    let h = e.add_torrent(&torrent, d.path()).await.unwrap();
    done(&h).await;
    e.remove_torrent(&h.info_hash(), true).await.unwrap();
    assert!(!d.path().join("pack").join("a.bin").exists());
    assert!(!d.path().join("pack").join("sub").join("b.bin").exists());
    assert!(!d.path().join("pack").join("sub").join("deep").exists(), "emptied directory removed");
    assert!(d.path().join("keep.txt").exists());
    assert!(d.path().join("pack").join("sub").join("extra.txt").exists(), "unrelated file kept");
    assert!(e.get(&h.info_hash()).is_none());
    assert!(matches!(e.remove_torrent(&h.info_hash(), false).await, Err(EngineError::NotFound)));
}

#[tokio::test]
async fn remove_without_delete_keeps_files() {
    let (torrent, files) = fixture();
    let d = TmpDir::new("rm2");
    seed_files(d.path(), &files);
    let e = Engine::start(cfg(false)).await.unwrap();
    let h = e.add_torrent(&torrent, d.path()).await.unwrap();
    done(&h).await;
    e.remove_torrent(&h.info_hash(), false).await.unwrap();
    assert_files(d.path(), &files);
}

#[tokio::test]
async fn duplicates_and_garbage_are_rejected() {
    let (torrent, _) = fixture();
    let d = TmpDir::new("dup");
    let e = Engine::start(cfg(false)).await.unwrap();
    let _h = e.add_torrent(&torrent, d.path()).await.unwrap();
    assert!(matches!(e.add_torrent(&torrent, d.path()).await, Err(EngineError::Duplicate)));
    assert!(matches!(e.add_torrent(b"not a torrent", d.path()).await, Err(EngineError::Metainfo(_))));
    assert_eq!(e.torrents().len(), 1);
}

#[tokio::test]
async fn unknown_infohash_and_junk_inbound_are_dropped() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (torrent, files) = fixture();
    let d = TmpDir::new("junk");
    seed_files(d.path(), &files);
    // junk could be the start of an encrypted handshake, so only the time limit ends it
    let mut c = cfg(true);
    c.peer.handshake_timeout = Duration::from_secs(1);
    let e = Engine::start(c).await.unwrap();
    let h = e.add_torrent(&torrent, d.path()).await.unwrap();
    done(&h).await;
    // junk
    let mut c = tokio::net::TcpStream::connect(e.listen_addr().unwrap()).await.unwrap();
    c.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    let mut buf = Vec::new();
    let r = tokio::time::timeout(Duration::from_secs(3), c.read_to_end(&mut buf)).await.expect("closed promptly");
    let _ = r;
    assert!(buf.is_empty());
    // well-formed handshake for a torrent we do not have
    let mut c = tokio::net::TcpStream::connect(e.listen_addr().unwrap()).await.unwrap();
    c.write_all(&rustorrent::wire::Handshake::new([7; 20], [9; 20]).encode()).await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), c.read_to_end(&mut buf)).await.expect("closed promptly");
    assert!(buf.is_empty());
    assert_eq!(h.stats().peers, 0);
}

#[tokio::test]
async fn shutdown_closes_connections() {
    let big = vec![(&["big.bin"][..], data(20_000_000, 4))];
    let torrent = make_torrent("big", &big, 256 * 1024);
    let (sd, ld) = (TmpDir::new("s6"), TmpDir::new("l6"));
    std::fs::write(sd.path().join("big"), &big[0].1).unwrap();
    let seeder = Engine::start(cfg(true)).await.unwrap();
    let leecher = Engine::start(cfg(false)).await.unwrap();
    let s = seeder.add_torrent(&torrent, sd.path()).await.unwrap();
    let l = leecher.add_torrent(&torrent, ld.path()).await.unwrap();
    l.add_peer(seeder.listen_addr().unwrap());
    for _ in 0..200 {
        if s.stats().peers > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    seeder.shutdown();
    for _ in 0..200 {
        if s.stats().peers == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(s.stats().peers, 0);
    // the listener is gone: new connections are refused (poll, as the close is asynchronous)
    let addr = seeder.listen_addr().unwrap();
    let mut refused = false;
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(addr).await.is_err() {
            refused = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(refused, "listener still accepting after shutdown");
}
