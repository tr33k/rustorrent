//! State shared by every peer session of one torrent.
use crate::choker::{Choker, PeerStats};
use crate::disk::Disk;
use crate::limiter::{self, RateLimiter};
use crate::metainfo::Metainfo;
use crate::pex::PexHub;
use crate::picker::{Bitfield, Picker, Priority};
use crate::storage::Storage;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, watch};

/// A pair of limiters, one per direction.
#[derive(Debug, Clone)]
pub struct Limits {
    pub down: Arc<RateLimiter>,
    pub up: Arc<RateLimiter>,
}
impl Limits {
    pub fn new(down: Option<u64>, up: Option<u64>) -> Self {
        Limits { down: Arc::new(RateLimiter::new(down)), up: Arc::new(RateLimiter::new(up)) }
    }
}

/// Bits of [`PeerLive::flags`].
pub mod flag {
    pub const WE_CHOKE: u32 = 1;
    pub const THEY_CHOKE: u32 = 2;
    pub const WE_INTERESTED: u32 = 4;
    pub const THEY_INTERESTED: u32 = 8;
    pub const SNUBBED: u32 = 16;
}

/// What a session publishes about itself for the statistics API. Everything is an atomic the
/// session stores to when it changes, so reading it never blocks a session.
#[derive(Debug)]
pub struct PeerLive {
    pub peer_id: [u8; 20],
    /// The peer connected to us.
    pub incoming: bool,
    pub since: Instant,
    /// Payload byte counters (shared with the choker).
    pub stats: Arc<PeerStats>,
    pub flags: AtomicU32,
    /// Pieces the peer has.
    pub pieces: AtomicUsize,
    /// Block requests we sent that are unanswered.
    pub inflight: AtomicUsize,
    /// Block requests from the peer waiting to be served.
    pub queued: AtomicUsize,
    /// Set to have the session end, to make room for another.
    pub(crate) close: AtomicBool,
    rate: Mutex<RateSample>,
}
#[derive(Debug)]
struct RateSample {
    at: Instant,
    down: u64,
    up: u64,
    down_rate: f64,
    up_rate: f64,
}
impl PeerLive {
    pub fn new(peer_id: [u8; 20], incoming: bool, stats: Arc<PeerStats>) -> Self {
        let now = Instant::now();
        PeerLive {
            peer_id,
            incoming,
            since: now,
            stats,
            flags: AtomicU32::new(flag::WE_CHOKE | flag::THEY_CHOKE),
            pieces: AtomicUsize::new(0),
            inflight: AtomicUsize::new(0),
            queued: AtomicUsize::new(0),
            close: AtomicBool::new(false),
            rate: Mutex::new(RateSample { at: now, down: 0, up: 0, down_rate: 0.0, up_rate: 0.0 }),
        }
    }
    /// Bytes per second (download, upload) over the time since the previous call, once at least
    /// a second has passed; before that the previous figure is returned. The first call averages
    /// over the whole connection.
    pub fn rates(&self) -> (u64, u64) {
        let (d, u) = (self.stats.down.load(Ordering::Relaxed), self.stats.up.load(Ordering::Relaxed));
        let now = Instant::now();
        let mut r = self.rate.lock().unwrap();
        let dt = now.saturating_duration_since(r.at).as_secs_f64();
        let first = r.at == self.since;
        if dt >= 1.0 || (first && dt >= 0.05) {
            r.down_rate = d.saturating_sub(r.down) as f64 / dt;
            r.up_rate = u.saturating_sub(r.up) as f64 / dt;
            (r.at, r.down, r.up) = (now, d, u);
        }
        (r.down_rate as u64, r.up_rate as u64)
    }
}

/// What the torrent knows about one connected session.
#[derive(Debug, Clone)]
pub struct PeerSlot {
    pub addr: Option<SocketAddr>,
    pub limits: Limits,
    pub live: Arc<PeerLive>,
}

pub struct Torrent<S: Storage + 'static> {
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
    pub disk: Arc<Disk<S>>,
    pub picker: Mutex<Picker>,
    /// Payload bytes received from / sent to peers over this torrent's lifetime.
    pub downloaded: AtomicU64,
    pub uploaded: AtomicU64,
    /// Payload bytes received that we already had (endgame duplicates that lost the race).
    pub wasted: AtomicU64,
    /// Raw `info` dictionary, served to peers that ask for it (BEP 9).
    pub info_bytes: Arc<[u8]>,
    /// The piece layers of a v2 torrent, served to peers that ask for hashes (BEP 52).
    pub(crate) trees: HashMap<[u8; 32], crate::merkle::Tree>,
    /// This torrent's own speed limits (unlimited by default).
    pub limits: Limits,
    /// Per-peer limits of every connected session, by session id.
    pub peer_slots: Mutex<HashMap<u64, PeerSlot>>,
    /// The limit new sessions start with: (download, upload). `None` = never set, so the
    /// session's configuration decides; `Some(None)` = explicitly unlimited.
    pub peer_default: Mutex<(Option<Option<u64>>, Option<Option<u64>>)>,
    /// Limits shared with other torrents, attached by the engine.
    global: OnceLock<Limits>,
    /// Decides which peers are unchoked.
    pub choker: Choker,
    /// BEP 27: private torrents use no PEX (nor DHT).
    pub private: bool,
    /// Dialable addresses of the peers connected right now (source of PEX messages).
    pub pex: PexHub,
    /// Peers learned through PEX, waiting for the engine to dial them.
    pex_tx: mpsc::Sender<SocketAddr>,
    pex_rx: Mutex<Option<mpsc::Receiver<SocketAddr>>>,
    /// How many PEX-discovered addresses were accepted.
    pub pex_found: AtomicU64,
    have_tx: broadcast::Sender<u32>,
    /// Bumped when pieces go back to the picker (a peer choked us, timed out, was snubbed, or a hash
    /// check failed), so sessions that had nothing left to ask for look again.
    work_tx: watch::Sender<u64>,
    done_tx: watch::Sender<bool>,
}

impl<S: Storage + 'static> Torrent<S> {
    pub fn new(meta: &Metainfo<'_>, storage: S, peer_id: [u8; 20]) -> Arc<Self> {
        let disk = Arc::new(Disk::new(meta, storage));
        let picker = Picker::new(disk.num_pieces());
        let (pex_tx, pex_rx) = mpsc::channel(1024);
        Arc::new(Torrent {
            info_hash: meta.info_hash,
            peer_id,
            disk,
            picker: Mutex::new(picker),
            downloaded: AtomicU64::new(0),
            uploaded: AtomicU64::new(0),
            wasted: AtomicU64::new(0),
            info_bytes: Arc::from(meta.info_bytes),
            trees: meta.v2.as_ref().map_or_else(HashMap::new, |v2| {
                let tree = |l: &[[u8; 32]]| crate::merkle::Tree::new(l.to_vec(), meta.piece_length);
                v2.layers.iter().map(|(root, layer)| (*root, tree(layer))).collect()
            }),
            limits: Limits::new(None, None),
            peer_slots: Mutex::new(HashMap::new()),
            peer_default: Mutex::new((None, None)),
            global: OnceLock::new(),
            choker: Choker::new(),
            private: meta.private,
            pex: PexHub::default(),
            pex_tx,
            pex_rx: Mutex::new(Some(pex_rx)),
            pex_found: AtomicU64::new(0),
            have_tx: broadcast::channel(1024).0,
            work_tx: watch::channel(0).0,
            done_tx: watch::channel(false).0,
        })
    }

    /// Record pieces already on disk (e.g. from `Disk::recheck`).
    pub fn mark_have(&self, have: &Bitfield) {
        let mut p = self.picker.lock().unwrap();
        for i in have.iter_ones() {
            p.complete(i);
        }
        self.publish_done(&p);
    }

    /// Tell the subscribers when "everything wanted is here" changes. Called with the picker locked,
    /// so two changes cannot be published in the wrong order.
    fn publish_done(&self, p: &Picker) {
        let done = p.is_complete();
        self.done_tx.send_if_modified(|d| std::mem::replace(d, done) != done);
    }

    /// Set how much every piece is wanted (one entry per piece) and wake the sessions.
    pub fn set_piece_priorities(&self, priorities: &[Priority]) {
        {
            let mut p = self.picker.lock().unwrap();
            for (i, &prio) in priorities.iter().enumerate() {
                p.set_priority(i, prio);
            }
            self.publish_done(&p);
        }
        self.notify_work();
    }

    /// A piece was verified and stored: update the picker and tell every session.
    pub(crate) fn piece_done(&self, index: usize) {
        let mut p = self.picker.lock().unwrap();
        p.complete(index);
        // the announcement goes out before "done" does, as sessions expect
        let _ = self.have_tx.send(index as u32);
        self.publish_done(&p);
    }

    pub fn subscribe_work(&self) -> watch::Receiver<u64> {
        self.work_tx.subscribe()
    }
    /// Announce that pieces were given back to the picker.
    pub fn notify_work(&self) {
        self.work_tx.send_modify(|g| *g = g.wrapping_add(1));
    }
    pub fn subscribe_have(&self) -> broadcast::Receiver<u32> {
        self.have_tx.subscribe()
    }
    /// `true` while every wanted piece is verified.
    pub fn subscribe_done(&self) -> watch::Receiver<bool> {
        self.done_tx.subscribe()
    }
    /// Attach limits shared with other torrents (once; later calls are ignored).
    pub fn set_global_limits(&self, l: Limits) {
        let _ = self.global.set(l);
    }
    /// Offer a peer learned through PEX to whoever dials (dropped if the queue is full).
    pub fn pex_discovered(&self, addr: SocketAddr) -> bool {
        let ok = self.pex_tx.try_send(addr).is_ok();
        if ok {
            self.pex_found.fetch_add(1, Ordering::Relaxed);
        }
        ok
    }
    /// The stream of PEX-discovered peers; there is exactly one consumer, the first caller.
    pub fn take_pex_receiver(&self) -> Option<mpsc::Receiver<SocketAddr>> {
        self.pex_rx.lock().unwrap().take()
    }
    pub fn is_complete(&self) -> bool {
        *self.done_tx.borrow()
    }

    /// Account `n` received bytes against the peer's, the torrent's and the engine's limits;
    /// returns how long the receiver should pause to honour all of them.
    #[inline]
    pub fn download_pause(&self, peer: &Limits, n: u64) -> Duration {
        let now = Instant::now();
        match self.global.get() {
            Some(g) => limiter::take_all(&[&peer.down, &self.limits.down, &g.down], n, now),
            None => limiter::take_all(&[&peer.down, &self.limits.down], n, now),
        }
    }
    /// Permission to send `n` bytes to a peer now, or how long to wait. All limits or none are charged.
    #[inline]
    pub fn try_upload(&self, peer: &Limits, n: u64) -> Result<(), Duration> {
        let now = Instant::now();
        match self.global.get() {
            Some(g) => limiter::try_take_all(&[&peer.up, &self.limits.up, &g.up], n, now),
            None => limiter::try_take_all(&[&peer.up, &self.limits.up], n, now),
        }
    }
    pub fn download_limited(&self, peer: &Limits) -> bool {
        peer.down.is_limited()
            || self.limits.down.is_limited()
            || self.global.get().is_some_and(|g| g.down.is_limited())
    }
    pub fn upload_limited(&self, peer: &Limits) -> bool {
        peer.up.is_limited() || self.limits.up.is_limited() || self.global.get().is_some_and(|g| g.up.is_limited())
    }
    /// The tightest download limit currently in force for this peer.
    pub fn download_limit(&self, peer: &Limits) -> Option<u64> {
        match self.global.get() {
            Some(g) => limiter::min_rate(&[&peer.down, &self.limits.down, &g.down]),
            None => limiter::min_rate(&[&peer.down, &self.limits.down]),
        }
    }

    /// Give a new session its own limiters. The torrent's per-peer default wins over the config's.
    pub(crate) fn register_peer(
        &self,
        id: u64,
        addr: Option<SocketAddr>,
        start: (Option<u64>, Option<u64>),
        live: Arc<PeerLive>,
    ) -> Limits {
        let (d, u) = {
            let def = self.peer_default.lock().unwrap();
            (def.0.unwrap_or(start.0), def.1.unwrap_or(start.1))
        };
        let limits = Limits::new(d, u);
        self.peer_slots.lock().unwrap().insert(id, PeerSlot { addr, limits: limits.clone(), live });
        limits
    }
    /// Set the per-peer limit of every connected session and of every future one.
    pub fn set_all_peer_limits(&self, down: Option<Option<u64>>, up: Option<Option<u64>>) {
        let mut def = self.peer_default.lock().unwrap();
        if down.is_some() {
            def.0 = down;
        }
        if up.is_some() {
            def.1 = up;
        }
        for slot in self.peer_slots.lock().unwrap().values() {
            if let Some(d) = down {
                slot.limits.down.set_rate(d);
            }
            if let Some(u) = up {
                slot.limits.up.set_rate(u);
            }
        }
    }
    /// Limit one connected session. `false` when it is gone.
    pub fn set_peer_limits(&self, id: u64, down: Option<u64>, up: Option<u64>) -> bool {
        match self.peer_slots.lock().unwrap().get(&id) {
            Some(slot) => {
                slot.limits.down.set_rate(down);
                slot.limits.up.set_rate(up);
                true
            }
            None => false,
        }
    }
    pub(crate) fn unregister_peer_limits(&self, id: u64) {
        self.peer_slots.lock().unwrap().remove(&id);
    }

    pub fn progress(&self) -> (usize, usize) {
        let p = self.picker.lock().unwrap();
        (p.have().count_ones(), p.num_pieces())
    }
    pub fn have_snapshot(&self) -> Bitfield {
        self.picker.lock().unwrap().have().clone()
    }
}

/// Azureus-style peer id: `-RO0001-` + 12 non-secret pseudo-random bytes.
pub fn generate_peer_id() -> [u8; 20] {
    let mut id = [0u8; 20];
    id[..8].copy_from_slice(b"-RO0001-");
    // a process-wide counter keeps ids distinct even when the clock does not advance between calls
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    let n = COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let mut x = (t ^ n ^ (u64::from(std::process::id()) << 32)) | 1;
    for b in &mut id[8..] {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x >> 11) as u8;
    }
    id
}
