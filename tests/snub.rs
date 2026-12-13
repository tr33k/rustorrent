//! Anti-snubbing, against a scripted peer that unchokes us, accepts our requests and then goes quiet.
use rustorrent::engine::{Engine, EngineConfig, TorrentHandle};
use rustorrent::metainfo::Metainfo;
use rustorrent::peer::PeerConfig;
use rustorrent::picker::Bitfield;
use rustorrent::wire::{Handshake, Message};
use sha1::{Digest, Sha1};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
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
    (0..n).map(|i| ((i * 29) ^ (i >> 6)) as u8).collect()
}
struct Tmp(std::path::PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-snub-{tag}-{}", std::process::id()));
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

/// What the scripted peer saw.
#[derive(Default)]
struct Seen {
    requests: AtomicUsize,
    cancels: AtomicUsize,
    chokes: AtomicUsize,
    unchokes: AtomicUsize,
    /// requests received and neither cancelled nor answered yet
    pending: AtomicUsize,
    /// false = silent (accept requests, answer none); true = answer everything waiting
    serve: AtomicBool,
    /// when serving, answer only one request per 20 ms tick, so a download stays in progress long enough to watch
    slow: AtomicBool,
}

/// A peer with every piece that unchokes whoever connects, says it is interested, and then answers
/// requests only while `serve` is set.
async fn scripted_peer(hash: [u8; 20], data: Arc<Vec<u8>>, npieces: usize, seen: Arc<Seen>) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            let (data, seen) = (data.clone(), seen.clone());
            tokio::spawn(async move {
                let mut hs = Handshake::new(hash, [0xAB; 20]);
                hs.reserved = [0; 8]; // plain protocol: no extensions, no fast set
                let mut out = hs.encode().to_vec();
                Message::Bitfield(Bitfield::full(npieces).as_bytes()).encode_into(&mut out);
                Message::Unchoke.encode_into(&mut out);
                Message::Interested.encode_into(&mut out);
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
                                        seen.requests.fetch_add(1, Ordering::SeqCst);
                                        pending.push_back((index, begin, length));
                                    }
                                    Message::Cancel { index, begin, length } => {
                                        seen.cancels.fetch_add(1, Ordering::SeqCst);
                                        pending.retain(|p| *p != (index, begin, length));
                                    }
                                    Message::Choke => { seen.chokes.fetch_add(1, Ordering::SeqCst); }
                                    Message::Unchoke => { seen.unchokes.fetch_add(1, Ordering::SeqCst); }
                                    _ => {}
                                }
                            }
                            buf.drain(..pos);
                            seen.pending.store(pending.len(), Ordering::SeqCst);
                        }
                        _ = tick.tick() => {
                            if seen.serve.load(Ordering::SeqCst) && !pending.is_empty() {
                                let mut o = Vec::new();
                                let batch = if seen.slow.load(Ordering::SeqCst) { 1 } else { pending.len() };
                                for (index, begin, length) in pending.drain(..batch.min(pending.len())).collect::<Vec<_>>() {
                                    let at = index as usize * PLEN + begin as usize;
                                    Message::Piece { index, begin, block: &data[at..at + length as usize] }.encode_into(&mut o);
                                }
                                seen.pending.store(pending.len(), Ordering::SeqCst);
                                if s.write_all(&o).await.is_err() { return; }
                            }
                        }
                    }
                }
            });
        }
    });
    addr
}

fn cfg(snub: Duration) -> EngineConfig {
    EngineConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        peer: PeerConfig {
            pipeline: 8,
            pipeline_max: 8,
            tick: Duration::from_millis(50),
            request_timeout: Duration::from_secs(8),
            snub_timeout: snub,
            unchoke_slots: 1,
            optimistic_rounds: 0,
            ..PeerConfig::default()
        },
        ..Default::default()
    }
}
async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for: {what}");
}
struct Rig {
    data: Arc<Vec<u8>>,
    torrent: Vec<u8>,
    hash: [u8; 20],
    npieces: usize,
}
fn rig(len: usize) -> Rig {
    let data = content(len);
    let t = torrent(&data);
    Rig {
        hash: Metainfo::parse(&t).unwrap().info_hash,
        npieces: data.len().div_ceil(PLEN),
        data: Arc::new(data),
        torrent: t,
    }
}
async fn leecher(r: &Rig, snub: Duration, tag: &str) -> (Engine, TorrentHandle, Tmp) {
    let d = Tmp::new(tag);
    let e = Engine::start(cfg(snub)).await.unwrap();
    let h = e.add_torrent(&r.torrent, &d.0).await.unwrap();
    (e, h, d)
}

#[tokio::test]
async fn a_peer_that_goes_quiet_is_snubbed_its_requests_cancelled_and_its_pieces_given_to_others() {
    let r = rig(19 * PLEN);
    let seen = Arc::new(Seen::default());
    let mute = scripted_peer(r.hash, r.data.clone(), r.npieces, seen.clone()).await;
    let (_e, h, dd) = leecher(&r, Duration::from_millis(400), "release").await;
    h.add_peer(mute);

    until("the quiet peer is flagged", 6, || h.stats().peers_snubbed == 1).await;
    assert!(seen.requests.load(Ordering::SeqCst) >= 8, "it was asked for a full window first");
    until("its requests are cancelled", 3, || seen.cancels.load(Ordering::SeqCst) >= 8).await;
    // after the snub it holds at most one piece (two 16 KiB blocks), not the whole window
    until("only a probe piece remains", 3, || seen.pending.load(Ordering::SeqCst) <= 2).await;
    assert_eq!(h.stats().peers, 1, "snubbed is not disconnected");
    let p = h.peers().remove(0);
    assert!(p.snubbed && !p.they_choke && p.we_interested, "the peer list shows it as snubbed: {p:?}");
    assert!(p.requests_in_flight <= 2, "only the probe is outstanding: {p:?}");

    // a real seeder joins. Everything except the probe piece arrives at once; the probe piece, still
    // held by the quiet peer for up to the 8 s request timeout, is fetched from the seeder as an
    // endgame duplicate, so the download does not have to wait for it.
    let sd = Tmp::new("release-seed");
    std::fs::write(sd.0.join("blob"), &*r.data).unwrap();
    let seeder = Engine::start(cfg(Duration::from_millis(400))).await.unwrap();
    let s = seeder.add_torrent(&r.torrent, &sd.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), s.wait_complete()).await.expect("seed check");
    let t0 = std::time::Instant::now();
    h.add_peer(seeder.listen_addr().unwrap());
    tokio::time::timeout(Duration::from_secs(6), h.wait_complete())
        .await
        .expect("download completes before the quiet peer's request timeout");
    assert!(t0.elapsed() < Duration::from_secs(5), "took {:?}: the probe piece was waited for", t0.elapsed());
    assert_eq!(h.stats().peers, 2, "the quiet peer was still connected: the timeout did not do it");
    assert_eq!(std::fs::read(dd.0.join("blob")).unwrap(), *r.data);
}

#[tokio::test]
async fn a_snubbed_peer_that_answers_again_is_trusted_again() {
    let r = rig(60 * PLEN);
    let seen = Arc::new(Seen::default());
    seen.slow.store(true, Ordering::SeqCst);
    let slow = scripted_peer(r.hash, r.data.clone(), r.npieces, seen.clone()).await;
    let (_e, h, dd) = leecher(&r, Duration::from_millis(400), "recover").await;
    h.add_peer(slow);
    until("flagged", 6, || h.stats().peers_snubbed == 1).await;
    assert!(h.peers()[0].snubbed);
    let before = h.stats().pieces_have;
    seen.serve.store(true, Ordering::SeqCst); // it wakes up and answers the probe
    until("the flag clears when it delivers", 6, || h.stats().peers_snubbed == 0).await;
    let mid = h.stats();
    assert!(
        mid.pieces_have < mid.pieces_total,
        "the flag must clear because it delivered, not because the download ended"
    );
    assert_eq!(mid.peers, 1);
    until("the peer list agrees", 2, || !h.peers()[0].snubbed).await;
    tokio::time::timeout(Duration::from_secs(30), h.wait_complete())
        .await
        .expect("finishes from the recovered peer alone");
    assert!(h.stats().pieces_have > before);
    assert_eq!(std::fs::read(dd.0.join("blob")).unwrap(), *r.data);
    assert!(seen.cancels.load(Ordering::SeqCst) >= 8);
}

#[tokio::test]
async fn a_snubbed_peer_loses_its_upload_slot() {
    let r = rig(10 * PLEN);
    let seen = Arc::new(Seen::default());
    let mute = scripted_peer(r.hash, r.data.clone(), r.npieces, seen.clone()).await;
    // one regular slot, no optimistic one: the quiet peer is interested in us and gets that slot
    let (_e, h, _dd) = leecher(&r, Duration::from_millis(500), "slot").await;
    h.add_peer(mute);
    until("we unchoke the interested peer", 5, || seen.unchokes.load(Ordering::SeqCst) >= 1).await;
    assert_eq!(seen.chokes.load(Ordering::SeqCst), 0);
    until("then choke it once it is snubbed", 6, || {
        h.stats().peers_snubbed == 1 && seen.chokes.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(h.stats().peers_unchoked, 0);
}

#[tokio::test]
async fn with_snubbing_off_a_quiet_peer_is_left_alone_until_the_request_timeout() {
    let r = rig(10 * PLEN);
    let seen = Arc::new(Seen::default());
    let mute = scripted_peer(r.hash, r.data.clone(), r.npieces, seen.clone()).await;
    let (_e, h, _dd) = leecher(&r, Duration::ZERO, "off").await;
    h.add_peer(mute);
    until("requests sent", 5, || seen.requests.load(Ordering::SeqCst) >= 8).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(h.stats().peers_snubbed, 0);
    assert_eq!(seen.cancels.load(Ordering::SeqCst), 0);
    assert_eq!(seen.pending.load(Ordering::SeqCst), 8, "the whole window stays pinned on it");
}

#[tokio::test]
async fn a_healthy_peer_is_never_snubbed() {
    let r = rig(40 * PLEN);
    let seen = Arc::new(Seen::default());
    seen.serve.store(true, Ordering::SeqCst);
    let good = scripted_peer(r.hash, r.data.clone(), r.npieces, seen.clone()).await;
    let (_e, h, dd) = leecher(&r, Duration::from_millis(300), "healthy").await;
    h.add_peer(good);
    let mut worst = 0;
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end && h.stats().pieces_have < h.stats().pieces_total {
        worst = worst.max(h.stats().peers_snubbed);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(h.stats().pieces_have, h.stats().pieces_total, "download finished");
    assert_eq!(worst, 0, "a peer that keeps delivering must never be flagged");
    assert_eq!(seen.cancels.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(dd.0.join("blob")).unwrap(), *r.data);
}

#[tokio::test]
async fn pieces_freed_by_a_timed_out_peer_are_picked_up_by_sessions_that_had_gone_idle() {
    // Not about snubbing (it is off): a peer sits on requests until it times out, and the only other
    // peer, which has long since asked for everything else, must be told that pieces came free.
    let r = rig(12 * PLEN);
    let seen = Arc::new(Seen::default());
    let mute = scripted_peer(r.hash, r.data.clone(), r.npieces, seen.clone()).await;
    let d = Tmp::new("idle");
    let mut c = cfg(Duration::ZERO);
    c.peer.request_timeout = Duration::from_millis(1500);
    let e = Engine::start(c).await.unwrap();
    let h = e.add_torrent(&r.torrent, &d.0).await.unwrap();
    h.add_peer(mute);
    until("the quiet peer holds a full window", 5, || seen.pending.load(Ordering::SeqCst) == 8).await;

    let sd = Tmp::new("idle-seed");
    std::fs::write(sd.0.join("blob"), &*r.data).unwrap();
    let seeder = Engine::start(cfg(Duration::ZERO)).await.unwrap();
    let s = seeder.add_torrent(&r.torrent, &sd.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), s.wait_complete()).await.expect("seed check");
    h.add_peer(seeder.listen_addr().unwrap());
    // the seeder gets the 12 - 4 pieces nobody else holds, then has nothing to ask for until the timeout frees 4 more
    tokio::time::timeout(Duration::from_secs(15), h.wait_complete())
        .await
        .expect("the freed pieces were never re-requested");
    assert_eq!(std::fs::read(d.0.join("blob")).unwrap(), *r.data);
}
