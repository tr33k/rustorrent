//! Endgame mode, against scripted wire-protocol peers whose behaviour the tests control.
use rustorrent::engine::{Engine, EngineConfig, TorrentHandle};
use rustorrent::metainfo::Metainfo;
use rustorrent::peer::PeerConfig;
use rustorrent::picker::Bitfield;
use rustorrent::wire::{Handshake, Message};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PLEN: usize = 32 * 1024;

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}
fn torrent(content: &[u8]) -> Vec<u8> {
    let mut pieces = Vec::new();
    for c in content.chunks(PLEN) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    let mut t = b"d4:infod6:lengthi".to_vec();
    t.extend(content.len().to_string().bytes());
    t.extend(b"e4:name4:blob12:piece lengthi32768e6:pieces");
    t.extend(bstr(&pieces));
    t.extend(b"ee");
    t
}
fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * 41) ^ (i >> 5)) as u8).collect()
}
struct Tmp(std::path::PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-endgame-{tag}-{}", std::process::id()));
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

/// Controls and observations of one scripted peer.
struct Peer {
    requests: AtomicUsize,
    cancels: AtomicUsize,
    /// requests received and neither cancelled nor answered
    pending: AtomicUsize,
    /// false = take requests, answer none
    serve: AtomicBool,
    /// at most one answer per 20 ms tick
    slow: AtomicBool,
    /// how many more blocks it may answer
    budget: AtomicUsize,
    /// flip a byte in every block it sends
    corrupt: AtomicBool,
    /// close the connection
    hangup: AtomicBool,
}
impl Peer {
    fn new(serve: bool) -> Arc<Self> {
        Arc::new(Peer {
            requests: AtomicUsize::new(0),
            cancels: AtomicUsize::new(0),
            pending: AtomicUsize::new(0),
            serve: AtomicBool::new(serve),
            slow: AtomicBool::new(false),
            budget: AtomicUsize::new(usize::MAX),
            corrupt: AtomicBool::new(false),
            hangup: AtomicBool::new(false),
        })
    }
}
/// Every block request any scripted peer received: (piece, begin) -> how many times.
type Log = Arc<Mutex<HashMap<(u32, u32), usize>>>;

async fn scripted_peer(hash: [u8; 20], data: Arc<Vec<u8>>, npieces: usize, me: Arc<Peer>, log: Log) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            let (data, me, log) = (data.clone(), me.clone(), log.clone());
            tokio::spawn(async move {
                let mut hs = Handshake::new(hash, [0xCD; 20]);
                hs.reserved = [0; 8];
                let mut out = hs.encode().to_vec();
                Message::Bitfield(Bitfield::full(npieces).as_bytes()).encode_into(&mut out);
                Message::Unchoke.encode_into(&mut out);
                if s.write_all(&out).await.is_err() {
                    return;
                }
                let mut buf: Vec<u8> = Vec::new();
                let mut got_hs = false;
                let mut pending: VecDeque<(u32, u32, u32)> = VecDeque::new();
                let mut tick = tokio::time::interval(Duration::from_millis(20));
                let mut chunk = [0u8; 16384];
                loop {
                    tokio::select! {
                        r = s.read(&mut chunk) => {
                            match r { Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]), _ => return }
                            if !got_hs {
                                if buf.len() < 68 { continue; }
                                buf.drain(..68);
                                got_hs = true;
                            }
                            let mut pos = 0;
                            while let Ok(Some((m, used))) = Message::decode(&buf[pos..]) {
                                pos += used;
                                match m {
                                    Message::Request { index, begin, length } => {
                                        me.requests.fetch_add(1, Ordering::SeqCst);
                                        *log.lock().unwrap().entry((index, begin)).or_default() += 1;
                                        pending.push_back((index, begin, length));
                                    }
                                    Message::Cancel { index, begin, length } => {
                                        me.cancels.fetch_add(1, Ordering::SeqCst);
                                        pending.retain(|p| *p != (index, begin, length));
                                    }
                                    _ => {}
                                }
                            }
                            buf.drain(..pos);
                            me.pending.store(pending.len(), Ordering::SeqCst);
                        }
                        _ = tick.tick() => {
                            if me.hangup.load(Ordering::SeqCst) { return; }
                            if me.serve.load(Ordering::SeqCst) && !pending.is_empty() {
                                let budget = me.budget.load(Ordering::SeqCst);
                                let batch = if me.slow.load(Ordering::SeqCst) { 1 } else { pending.len() }.min(budget);
                                if batch > 0 {
                                    let mut o = Vec::new();
                                    for (index, begin, length) in pending.drain(..batch.min(pending.len())).collect::<Vec<_>>() {
                                        let at = index as usize * PLEN + begin as usize;
                                        let mut block = data[at..at + length as usize].to_vec();
                                        if me.corrupt.load(Ordering::SeqCst) { block[0] ^= 0xFF; }
                                        Message::Piece { index, begin, block: &block }.encode_into(&mut o);
                                        if budget != usize::MAX { me.budget.fetch_sub(1, Ordering::SeqCst); }
                                    }
                                    me.pending.store(pending.len(), Ordering::SeqCst);
                                    if s.write_all(&o).await.is_err() { return; }
                                }
                            }
                        }
                    }
                }
            });
        }
    });
    addr
}

struct Rig {
    data: Arc<Vec<u8>>,
    torrent: Vec<u8>,
    hash: [u8; 20],
    npieces: usize,
    log: Log,
}
fn rig(pieces: usize) -> Rig {
    let data = content(pieces * PLEN);
    let t = torrent(&data);
    Rig {
        hash: Metainfo::parse(&t).unwrap().info_hash,
        npieces: pieces,
        data: Arc::new(data),
        torrent: t,
        log: Log::default(),
    }
}
fn cfg(request_timeout: Duration, endgame: bool, copies: usize) -> EngineConfig {
    EngineConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        peer: PeerConfig {
            pipeline: 8,
            pipeline_max: 8,
            tick: Duration::from_millis(50),
            request_timeout,
            snub_timeout: Duration::ZERO, // isolate endgame from anti-snubbing
            endgame,
            endgame_copies: copies,
            unchoke_slots: 4,
            ..PeerConfig::default()
        },
        ..Default::default()
    }
}
async fn leecher(r: &Rig, c: EngineConfig, tag: &str) -> (Engine, TorrentHandle, Tmp) {
    let d = Tmp::new(tag);
    let e = Engine::start(c).await.unwrap();
    let h = e.add_torrent(&r.torrent, &d.0).await.unwrap();
    (e, h, d)
}
async fn seeder(r: &Rig, tag: &str) -> (Engine, Tmp) {
    let d = Tmp::new(tag);
    std::fs::write(d.0.join("blob"), &*r.data).unwrap();
    let e = Engine::start(cfg(Duration::from_secs(30), true, 3)).await.unwrap();
    let h = e.add_torrent(&r.torrent, &d.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.wait_complete()).await.expect("seed check");
    (e, d)
}
async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[tokio::test]
async fn the_last_pieces_do_not_wait_for_a_peer_that_never_answers() {
    let r = rig(19);
    let mute = Peer::new(false);
    let mute_addr = scripted_peer(r.hash, r.data.clone(), r.npieces, mute.clone(), r.log.clone()).await;
    let (_e, h, dd) = leecher(&r, cfg(Duration::from_secs(6), true, 3), "last").await;
    h.add_peer(mute_addr);
    until("the mute peer holds a full window", 5, || mute.pending.load(Ordering::SeqCst) == 8).await;
    // a slow but honest peer: one block per 20 ms keeps the endgame visible to a polling observer
    let good = Peer::new(true);
    good.slow.store(true, Ordering::SeqCst);
    let good_addr = scripted_peer(r.hash, r.data.clone(), r.npieces, good.clone(), r.log.clone()).await;
    let t0 = Instant::now();
    h.add_peer(good_addr);
    let mut saw_endgame = false;
    while h.stats().pieces_have < h.stats().pieces_total && t0.elapsed() < Duration::from_secs(15) {
        saw_endgame |= h.stats().endgame;
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let took = t0.elapsed();
    assert_eq!(h.stats().pieces_have, h.stats().pieces_total, "did not finish");
    assert!(saw_endgame, "the stats never reported endgame");
    // the mute peer sits on 4 pieces for 6 s: only duplicating them elsewhere can finish sooner
    assert!(took < Duration::from_secs(4), "took {took:?}: the pinned pieces were not fetched from the other peer");
    assert_eq!(h.stats().peers, 2, "the mute peer was not what finished it");
    assert_eq!(std::fs::read(dd.0.join("blob")).unwrap(), *r.data);
}

#[tokio::test]
async fn with_endgame_off_the_same_download_waits_for_the_timeout() {
    let r = rig(19);
    let mute = Peer::new(false);
    let mute_addr = scripted_peer(r.hash, r.data.clone(), r.npieces, mute.clone(), r.log.clone()).await;
    let (_e, h, dd) = leecher(&r, cfg(Duration::from_secs(3), false, 3), "off").await;
    let t0 = Instant::now();
    h.add_peer(mute_addr);
    until("the mute peer holds a full window", 5, || mute.pending.load(Ordering::SeqCst) == 8).await;
    let (seed, _sd) = seeder(&r, "off-seed").await;
    h.add_peer(seed.listen_addr().unwrap());
    tokio::time::timeout(Duration::from_secs(20), h.wait_complete())
        .await
        .expect("finishes after the mute peer is dropped");
    assert!(
        t0.elapsed() >= Duration::from_secs(3),
        "finished in {:?}, before the timeout could have freed the pieces",
        t0.elapsed()
    );
    assert!(!h.stats().endgame || h.stats().pieces_have == h.stats().pieces_total);
    assert_eq!(h.stats().wasted, 0, "nothing is requested twice without endgame");
    assert_eq!(std::fs::read(dd.0.join("blob")).unwrap(), *r.data);
}

#[tokio::test]
async fn a_finished_piece_is_cancelled_at_the_other_peers_and_the_waste_is_bounded() {
    let r = rig(8);
    let (a, b) = (Peer::new(true), Peer::new(true));
    for p in [&a, &b] {
        p.slow.store(true, Ordering::SeqCst);
    }
    let aa = scripted_peer(r.hash, r.data.clone(), r.npieces, a.clone(), r.log.clone()).await;
    let bb = scripted_peer(r.hash, r.data.clone(), r.npieces, b.clone(), r.log.clone()).await;
    let (_e, h, dd) = leecher(&r, cfg(Duration::from_secs(10), true, 2), "cancel").await;
    h.add_peer(aa);
    h.add_peer(bb);
    tokio::time::timeout(Duration::from_secs(30), h.wait_complete()).await.expect("download");
    assert_eq!(std::fs::read(dd.0.join("blob")).unwrap(), *r.data);
    let blocks = r.npieces * 2;
    let total = a.requests.load(Ordering::SeqCst) + b.requests.load(Ordering::SeqCst);
    assert!(total > blocks, "{total} requests for {blocks} blocks: nothing was duplicated, so endgame never ran");
    assert!(
        a.cancels.load(Ordering::SeqCst) + b.cancels.load(Ordering::SeqCst) > 0,
        "finished pieces must be cancelled elsewhere"
    );
    assert!(total <= blocks * 2, "{total} requests: more than 2 copies of some block");
    let wasted = h.stats().wasted;
    assert!(wasted <= (blocks as u64) * 16384, "wasted {wasted} bytes: more than a full second copy");
}

#[tokio::test]
async fn no_block_is_requested_from_more_peers_than_the_copy_limit() {
    let r = rig(10);
    let peers: Vec<_> = (0..4).map(|_| Peer::new(true)).collect();
    let mut addrs = Vec::new();
    for p in &peers {
        p.slow.store(true, Ordering::SeqCst);
        addrs.push(scripted_peer(r.hash, r.data.clone(), r.npieces, p.clone(), r.log.clone()).await);
    }
    let (_e, h, dd) = leecher(&r, cfg(Duration::from_secs(10), true, 2), "copies").await;
    for a in addrs {
        h.add_peer(a);
    }
    tokio::time::timeout(Duration::from_secs(30), h.wait_complete()).await.expect("download");
    assert_eq!(std::fs::read(dd.0.join("blob")).unwrap(), *r.data);
    let worst = r.log.lock().unwrap().values().copied().max().unwrap();
    assert!(worst <= 2, "a block was requested {worst} times with endgame_copies = 2");
    assert!(
        r.log.lock().unwrap().values().any(|n| *n == 2),
        "four slow peers must have produced at least one duplicate"
    );
}

#[tokio::test]
async fn a_piece_whose_shared_buffer_was_lost_to_a_failed_hash_is_recovered() {
    // One piece, two blocks. A corrupt peer and a good peer both work on it; the good one has
    // delivered block 0 and has block 1 on the way when the corrupt peer's block 1 completes the piece,
    // the hash check fails and takes the shared buffer. The good peer's late block 1 then lands in a
    // fresh, incomplete buffer and its session has nothing left to wait for: only the sweep frees it.
    let r = rig(1);
    let (bad, good) = (Peer::new(false), Peer::new(true));
    bad.budget.store(2, Ordering::SeqCst);
    good.budget.store(1, Ordering::SeqCst); // answers block 0, then goes quiet
    bad.corrupt.store(true, Ordering::SeqCst);
    let ba = scripted_peer(r.hash, r.data.clone(), r.npieces, bad.clone(), r.log.clone()).await;
    let ga = scripted_peer(r.hash, r.data.clone(), r.npieces, good.clone(), r.log.clone()).await;
    let (_e, h, dd) = leecher(&r, cfg(Duration::from_secs(30), true, 3), "lost").await;
    h.add_peer(ba);
    until("the corrupt peer holds the piece", 5, || bad.requests.load(Ordering::SeqCst) == 2).await;
    h.add_peer(ga);
    until("the good peer is a duplicate holder with block 1 outstanding", 5, || {
        good.requests.load(Ordering::SeqCst) == 2 && good.pending.load(Ordering::SeqCst) == 1
    })
    .await;
    bad.serve.store(true, Ordering::SeqCst); // block 0 is a duplicate, block 1 completes the piece: hash failure
                                             // the corrupt blocks arrive, the hash fails, the piece goes back to the picker
    until("the failed hash was noticed", 5, || h.stats().wasted > 0 || bad.requests.load(Ordering::SeqCst) > 2).await;
    good.budget.store(usize::MAX, Ordering::SeqCst); // now the late block 1 arrives
                                                     // far below the 30 s request timeout: only the sweep, or the endgame, can get there
    tokio::time::timeout(Duration::from_secs(10), h.wait_complete()).await.expect("the piece was never recovered");
    assert_eq!(std::fs::read(dd.0.join("blob")).unwrap(), *r.data);
}

#[tokio::test]
async fn a_duplicate_holder_leaving_does_not_throw_away_what_the_other_holder_has_buffered() {
    // One piece, two blocks. A delivers block 0 and goes quiet; B joins as a duplicate (asking only for
    // block 1) and then disconnects. A's block 0 must survive B leaving, so that A's block 1 completes it
    // without anything being requested again.
    let r = rig(1);
    let (a, b) = (Peer::new(true), Peer::new(false));
    a.budget.store(1, Ordering::SeqCst);
    let aa = scripted_peer(r.hash, r.data.clone(), r.npieces, a.clone(), r.log.clone()).await;
    let bb = scripted_peer(r.hash, r.data.clone(), r.npieces, b.clone(), r.log.clone()).await;
    let (_e, h, dd) = leecher(&r, cfg(Duration::from_secs(30), true, 3), "leave").await;
    h.add_peer(aa);
    until("A answered block 0 and holds block 1", 5, || {
        a.requests.load(Ordering::SeqCst) == 2 && a.pending.load(Ordering::SeqCst) == 1
    })
    .await;
    h.add_peer(bb);
    until("B duplicates only the missing block", 5, || b.requests.load(Ordering::SeqCst) == 1).await;
    b.hangup.store(true, Ordering::SeqCst);
    until("B is gone", 5, || h.stats().peers == 1).await;
    a.budget.store(usize::MAX, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(10), h.wait_complete()).await.expect("download");
    assert_eq!(std::fs::read(dd.0.join("blob")).unwrap(), *r.data);
    let total: usize = r.log.lock().unwrap().values().sum();
    assert_eq!(total, 3, "A's two blocks and B's one duplicate: nothing may be requested again after B left");
}
