//! Choosing files and fetching in order, through the public engine API.
use rustorrent::engine::{AddOptions, Engine, EngineConfig, EngineError, State, TorrentHandle};
use rustorrent::picker::{PieceState, Priority};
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
        let p = std::env::temp_dir().join(format!("tc-select-{}-{}", tag, std::process::id()));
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
const PIECE: usize = 16 * 1024;

/// Four files whose edges fall inside pieces: a (pieces 0-6), b (6-12), c (12-25), d (25-31).
fn four() -> (Vec<u8>, Vec<Vec<u8>>) {
    let files = [100_000, 100_000, 222_000, 90_000].iter().zip(1u8..).map(|(&n, s)| data(n, s)).collect::<Vec<_>>();
    let torrent = make_torrent(
        "set",
        &[
            (&["a"], files[0].clone()),
            (&["b"], files[1].clone()),
            (&["c"], files[2].clone()),
            (&["d"], files[3].clone()),
        ],
        PIECE,
    );
    (torrent, files)
}
const NAMES: [&str; 4] = ["a", "b", "c", "d"];

fn write_files(dir: &Path, files: &[Vec<u8>]) {
    std::fs::create_dir_all(dir.join("set")).unwrap();
    for (n, f) in NAMES.iter().zip(files) {
        std::fs::write(dir.join("set").join(n), f).unwrap();
    }
}
fn side_file(dir: &Path) -> Option<PathBuf> {
    let found = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    found.into_iter().find(|p| p.to_string_lossy().ends_with(".parts"))
}
fn read(dir: &Path, name: &str) -> Vec<u8> {
    std::fs::read(dir.join("set").join(name)).unwrap()
}

struct Swarm {
    torrent: Vec<u8>,
    files: Vec<Vec<u8>>,
    seeder: Engine,
    leecher: Engine,
    out: TmpDir,
    _src: TmpDir,
}
impl Swarm {
    async fn new(tag: &str) -> Swarm {
        let (torrent, files) = four();
        let src = TmpDir::new(&format!("{tag}-src"));
        write_files(src.path(), &files);
        let seeder = Engine::start(cfg(true)).await.unwrap();
        let h = seeder.add_torrent(&torrent, src.path()).await.unwrap();
        done(&h).await;
        let leecher = Engine::start(cfg(false)).await.unwrap();
        Swarm { torrent, files, seeder, leecher, out: TmpDir::new(&format!("{tag}-out")), _src: src }
    }
    async fn add(&self, options: AddOptions) -> TorrentHandle {
        let h = self.leecher.add_torrent_with(&self.torrent, self.out.path(), options).await.unwrap();
        h.add_peer(self.seeder.listen_addr().unwrap());
        h
    }
}

#[tokio::test]
async fn only_the_chosen_file_is_fetched_and_the_rest_is_left_alone() {
    let s = Swarm::new("only").await;
    let h = s.add(AddOptions { only_files: vec![0], ..Default::default() }).await;
    done(&h).await;
    assert_eq!(read(s.out.path(), "a"), s.files[0]);
    // c and d share no piece with a, so they are not even created
    assert!(!s.out.path().join("set/c").exists());
    assert!(!s.out.path().join("set/d").exists());
    // b shares a piece with a: that part is kept aside, so b does not appear either
    let shared = 7 * PIECE - 100_000;
    assert!(!s.out.path().join("set/b").exists());
    let side = side_file(s.out.path()).expect("the shared part is kept");
    assert_eq!(std::fs::metadata(side).unwrap().len(), 12 + shared as u64);

    let st = h.stats();
    assert_eq!(st.state, State::Seeding);
    assert_eq!(st.torrent_size, 512_000);
    assert_eq!((st.bytes_done, st.bytes_total), (7 * PIECE as u64, 7 * PIECE as u64));
    assert_eq!(st.pieces_have, 7);
    let files = h.files();
    assert_eq!(files[0].done, 100_000);
    assert_eq!(files[1].done, shared as u64);
    assert_eq!((files[2].done, files[2].priority), (0, Priority::Skip));
    assert_eq!(h.piece_states()[20], PieceState::Skipped);
}

#[tokio::test]
async fn widening_the_selection_resumes_the_download() {
    let s = Swarm::new("widen").await;
    let h = s.add(AddOptions { only_files: vec![3], ..Default::default() }).await;
    done(&h).await;
    assert_eq!(read(s.out.path(), "d"), s.files[3]);
    assert!(!s.out.path().join("set/a").exists());

    assert!(!s.out.path().join("set/c").exists());
    assert!(side_file(s.out.path()).is_some());
    h.set_file_priorities(&[Priority::Normal; 4]).unwrap();
    assert!(side_file(s.out.path()).is_none(), "moved into c, then removed");
    assert_eq!(h.stats().state, State::Downloading);
    done(&h).await;
    for (n, f) in NAMES.iter().zip(&s.files) {
        assert_eq!(&read(s.out.path(), n), f, "{n}");
    }
    let st = h.stats();
    assert_eq!((st.state, st.bytes_done, st.bytes_total), (State::Seeding, 512_000, 512_000));
}

#[tokio::test]
async fn skipping_what_is_left_finishes_the_torrent() {
    let s = Swarm::new("narrow").await;
    s.leecher.set_download_limit(Some(60_000));
    let h = s.add(AddOptions { first_files: vec![0], ..Default::default() }).await;
    let n = Priority::Normal;
    let skip = Priority::Skip;
    for _ in 0..1000 {
        if h.files()[0].done == 100_000 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(h.files()[0].done, 100_000);
    assert_eq!(h.stats().state, State::Downloading);
    h.set_file_priorities(&[n, skip, skip, skip]).unwrap();
    assert_eq!(h.stats().state, State::Seeding);
}

/// Samples the piece map while a rate-limited download runs.
async fn watch(h: &TorrentHandle, mut check: impl FnMut(&[PieceState])) {
    for _ in 0..2000 {
        if h.stats().state == State::Seeding {
            return;
        }
        check(&h.piece_states());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("download timed out");
}

#[tokio::test]
async fn sequential_fetches_from_the_front() {
    let s = Swarm::new("seq").await;
    s.leecher.set_download_limit(Some(150_000));
    let h = s.add(AddOptions { sequential: true, ..Default::default() }).await;
    assert!(h.sequential());
    let mut partial = 0;
    watch(&h, |states| {
        let have = states.iter().filter(|s| **s == PieceState::Have).count();
        let furthest = states.iter().rposition(|s| *s == PieceState::Have).map_or(0, |i| i + 1);
        // only the few pieces in flight can be out of order
        assert!(furthest <= have + 8, "{have} pieces held but the furthest is {furthest}");
        partial += usize::from(have > 4 && have < 28);
    })
    .await;
    assert!(partial > 3, "the download was never observed part way");
}

#[tokio::test]
async fn a_first_file_arrives_before_the_others() {
    let s = Swarm::new("first").await;
    s.leecher.set_download_limit(Some(150_000));
    let h = s.add(AddOptions { first_files: vec![3], ..Default::default() }).await;
    for _ in 0..1000 {
        if h.files()[3].done == 90_000 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(h.files()[3].done, 90_000);
    let rest: u64 = h.files()[..3].iter().map(|f| f.done).sum();
    assert!(rest < 200_000, "the other files should mostly be still to come, have {rest}");
}

#[tokio::test]
async fn a_selection_resumes_from_disk_without_fetching_again() {
    let s = Swarm::new("resume").await;
    let only = AddOptions { only_files: vec![2], ..Default::default() };
    let h = s.add(only.clone()).await;
    done(&h).await;
    let again = Engine::start(cfg(false)).await.unwrap();
    let h = again.add_torrent_with(&s.torrent, s.out.path(), only).await.unwrap();
    done(&h).await;
    assert_eq!(h.stats().downloaded, 0);
}

#[tokio::test]
async fn kept_aside_data_survives_a_restart_and_is_shared() {
    let s = Swarm::new("aside").await;
    let only_a = AddOptions { only_files: vec![0], ..Default::default() };
    let h = s.add(only_a.clone()).await;
    done(&h).await;

    // restarted with the same choice: everything is there, b is still not created, and the
    // piece that straddles a and b can be served to someone else
    let again = Engine::start(cfg(true)).await.unwrap();
    let h = again.add_torrent_with(&s.torrent, s.out.path(), only_a.clone()).await.unwrap();
    done(&h).await;
    assert_eq!(h.stats().downloaded, 0);
    assert!(!s.out.path().join("set/b").exists());

    let other = TmpDir::new("aside-other");
    let third = Engine::start(cfg(false)).await.unwrap();
    let t = third.add_torrent_with(&s.torrent, other.path(), only_a).await.unwrap();
    t.add_peer(again.listen_addr().unwrap());
    done(&t).await;
    assert_eq!(read(other.path(), "a"), s.files[0]);
}

#[tokio::test]
async fn a_restart_with_more_files_uses_what_was_kept_aside() {
    let s = Swarm::new("more").await;
    let h = s.add(AddOptions { only_files: vec![0], ..Default::default() }).await;
    done(&h).await;

    let again = Engine::start(cfg(false)).await.unwrap();
    let h = again.add_torrent(&s.torrent, s.out.path()).await.unwrap();
    h.add_peer(s.seeder.listen_addr().unwrap());
    done(&h).await;
    // the seven pieces already held were not fetched again
    assert_eq!(h.stats().downloaded, 512_000 - 7 * PIECE as u64);
    for (n, f) in NAMES.iter().zip(&s.files) {
        assert_eq!(&read(s.out.path(), n), f, "{n}");
    }
    assert!(side_file(s.out.path()).is_none());
}

#[tokio::test]
async fn deleting_a_torrent_takes_the_side_file_with_it() {
    let s = Swarm::new("delete").await;
    let h = s.add(AddOptions { only_files: vec![0], ..Default::default() }).await;
    done(&h).await;
    s.leecher.remove_torrent(&h.info_hash(), true).await.unwrap();
    assert!(side_file(s.out.path()).is_none());
    assert!(!s.out.path().join("set/a").exists());
}

#[tokio::test]
async fn a_magnet_link_takes_a_selection_too() {
    let s = Swarm::new("magnet").await;
    let meta = rustorrent::metainfo::Metainfo::parse(&s.torrent).unwrap();
    let hex: String = meta.info_hash.iter().map(|b| format!("{b:02x}")).collect();
    let uri = format!("magnet:?xt=urn:btih:{hex}&x.pe={}", s.seeder.listen_addr().unwrap());
    let h = s
        .leecher
        .add_magnet_with(&uri, s.out.path(), AddOptions { skip_files: vec![0, 1, 2], ..Default::default() })
        .await
        .unwrap();
    done(&h).await;
    assert_eq!(read(s.out.path(), "d"), s.files[3]);
    assert!(!s.out.path().join("set/a").exists());
}

#[tokio::test]
async fn impossible_selections_are_refused() {
    let (torrent, _) = four();
    let out = TmpDir::new("refused");
    let engine = Engine::start(cfg(false)).await.unwrap();
    for bad in [
        AddOptions { only_files: vec![4], ..Default::default() },
        AddOptions { first_files: vec![9], ..Default::default() },
        AddOptions { skip_files: vec![0, 1, 2, 3], ..Default::default() },
    ] {
        let r = engine.add_torrent_with(&torrent, out.path(), bad).await;
        assert!(matches!(r, Err(EngineError::Selection(_))), "{:?}", r.map(|_| ()));
    }
    assert!(engine.torrents().is_empty());
    let h = engine.add_torrent(&torrent, out.path()).await.unwrap();
    assert!(matches!(h.set_file_priorities(&[Priority::Normal; 3]), Err(EngineError::Selection(_))));
    assert!(matches!(h.set_file_priorities(&[Priority::Skip; 4]), Err(EngineError::Selection(_))));
}
