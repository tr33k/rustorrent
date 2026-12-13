//! Fast resume: a clean stop is remembered, anything else is checked again.
use rustorrent::engine::{Engine, EngineConfig};
use sha1::{Digest, Sha1};
use std::path::Path;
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

fn data() -> Vec<u8> {
    (0..300_000).map(|i| ((i * 7) ^ (i >> 8)) as u8).collect()
}

/// Add the torrent, report how many pieces it starts with, and stop cleanly.
async fn run(dir: &Path, fast_resume: bool) -> usize {
    let e = Engine::start(EngineConfig { fast_resume, ..Default::default() }).await.unwrap();
    let h = e.add_torrent(&torrent(&data()), dir).await.unwrap();
    for _ in 0..500 {
        if h.stats().state != rustorrent::engine::State::Checking {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let have = h.stats().pieces_have;
    e.shutdown_graceful(Duration::from_secs(5)).await;
    have
}

/// Flip a byte, optionally putting the modification time back.
fn damage(file: &Path, keep_time: bool) {
    let when = std::fs::metadata(file).unwrap().modified().unwrap();
    let mut b = std::fs::read(file).unwrap();
    b[5] ^= 1;
    std::fs::write(file, b).unwrap();
    let f = std::fs::File::options().write(true).open(file).unwrap();
    f.set_modified(if keep_time { when } else { when + Duration::from_secs(2) }).unwrap();
}

fn dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("tc-resume-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("blob"), data()).unwrap();
    d
}

fn records(d: &Path) -> usize {
    std::fs::read_dir(d)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "resume"))
        .count()
}

#[tokio::test]
async fn a_clean_stop_is_trusted_until_a_file_changes() {
    let d = dir("trust");
    assert_eq!(run(&d, true).await, 10);
    assert_eq!(records(&d), 1);
    // damage that leaves size and time alone goes unnoticed: proof that nothing was hashed
    damage(&d.join("blob"), true);
    assert_eq!(run(&d, true).await, 10);
    // any visible change means a full check
    damage(&d.join("blob"), false); // puts the byte back, with a new time
    damage(&d.join("blob"), false);
    assert_eq!(run(&d, true).await, 9);
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn the_record_is_used_once() {
    let d = dir("once");
    assert_eq!(run(&d, true).await, 10);
    // a run that does not end cleanly leaves no record: here, one that never writes it
    let e = Engine::start(EngineConfig { fast_resume: true, ..Default::default() }).await.unwrap();
    let h = e.add_torrent(&torrent(&data()), &d).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), h.wait_complete()).await.unwrap();
    assert_eq!(records(&d), 0);
    drop((h, e));
    damage(&d.join("blob"), true);
    assert_eq!(run(&d, true).await, 9, "without a record the files are checked");
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn it_is_off_unless_asked_for() {
    let d = dir("off");
    assert_eq!(run(&d, false).await, 10);
    assert_eq!(records(&d), 0);
    let _ = std::fs::remove_dir_all(d);
}
