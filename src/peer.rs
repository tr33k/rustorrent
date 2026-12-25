//! One peer session over any async byte stream (TCP, or an in-memory pipe in tests).
use crate::choker::{ChokeParams, PeerStats};
use crate::disk::{BlockOutcome, Buffered, DiskError, BLOCK, MAX_READ};
use crate::picker::{Bitfield, Picker};
use crate::storage::Storage;
use crate::torrent::{flag, Limits, PeerLive, Torrent};
use crate::wire::{self, encode_piece_header, Handshake, Message};
use std::collections::HashSet;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::time::{interval, timeout};

#[derive(Debug)]
pub enum PeerError {
    Io(io::Error),
    Wire(wire::Error),
    Disk(DiskError),
    Protocol(&'static str),
    InfoHashMismatch,
    SelfConnection,
    Timeout(&'static str),
    TooManyHashFailures,
}
impl fmt::Display for PeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PeerError::Io(e) => write!(f, "i/o: {e}"),
            PeerError::Wire(e) => write!(f, "wire: {e}"),
            PeerError::Disk(e) => write!(f, "disk: {e}"),
            PeerError::Protocol(m) => write!(f, "protocol violation: {m}"),
            PeerError::InfoHashMismatch => write!(f, "peer is on a different torrent"),
            PeerError::SelfConnection => write!(f, "connected to ourselves"),
            PeerError::Timeout(w) => write!(f, "timed out: {w}"),
            PeerError::TooManyHashFailures => write!(f, "peer sent too much corrupt data"),
        }
    }
}
impl std::error::Error for PeerError {}
impl From<io::Error> for PeerError {
    fn from(e: io::Error) -> Self {
        PeerError::Io(e)
    }
}
impl From<wire::Error> for PeerError {
    fn from(e: wire::Error) -> Self {
        PeerError::Wire(e)
    }
}
impl From<DiskError> for PeerError {
    fn from(e: DiskError) -> Self {
        PeerError::Disk(e)
    }
}

#[derive(Debug, Clone)]
pub struct PeerConfig {
    /// Outstanding block requests per peer at the start. The queue then follows the peer's speed: about three seconds
    /// of what it delivers, growing by at most one request per block received.
    pub pipeline: usize,
    /// The most that queue may grow to (set it to `pipeline` to keep the queue fixed).
    pub pipeline_max: usize,
    /// Pieces being downloaded from one peer at the same time.
    pub active_pieces: usize,
    pub request_timeout: Duration,
    pub keepalive: Duration,
    pub idle_timeout: Duration,
    pub handshake_timeout: Duration,
    pub tick: Duration,
    pub max_hash_failures: u32,
    /// Peers unchoked by upload/download rate (plus one optimistic).
    pub unchoke_slots: usize,
    /// How often the choking decision is re-evaluated.
    pub rechoke_interval: Duration,
    /// The optimistic unchoke moves every this many rounds (0 = never unchoke optimistically).
    pub optimistic_rounds: u64,
    /// A peer that unchoked us and has requests waiting but sent no block for this long is snubbed:
    /// its requests are cancelled and its pieces given back to the others, it may hold only one
    /// piece at a time until it delivers again, and it loses its upload slot. Zero disables this;
    /// a value of `request_timeout` or more never triggers, because the peer is dropped first.
    pub snub_timeout: Duration,
    /// Endgame: once every missing piece is being fetched, also ask for pieces other peers are
    /// already fetching, so the last pieces do not wait on the slowest peer.
    pub endgame: bool,
    /// Speed cap for each single peer (bytes/second, `None` = none), on top of the torrent's and the
    /// engine's. It is only where a torrent has no per-peer default of its own.
    pub peer_download_limit: Option<u64>,
    pub peer_upload_limit: Option<u64>,
    /// Most pieces one session fetches as an endgame duplicate at a time.
    pub endgame_pieces: usize,
    /// Most sessions fetching the same piece at once (the original plus its duplicates).
    pub endgame_copies: usize,
    /// Exchange peer lists with peers (BEP 11). Always off for private torrents.
    pub pex: bool,
    /// Minimum time between our PEX messages to one peer (BEP 11 asks for about a minute).
    pub pex_interval: Duration,
    /// The port we accept connections on, told to peers so they can share and dial us (0 = none).
    pub listen_port: u16,
}
impl PeerConfig {
    pub fn choke_params(&self) -> ChokeParams {
        ChokeParams {
            slots: self.unchoke_slots,
            interval: self.rechoke_interval,
            optimistic_rounds: self.optimistic_rounds,
        }
    }
}
impl Default for PeerConfig {
    fn default() -> Self {
        PeerConfig {
            pipeline: 32,
            pipeline_max: 512,
            active_pieces: 4,
            request_timeout: Duration::from_secs(30),
            keepalive: Duration::from_secs(60),
            idle_timeout: Duration::from_secs(120),
            handshake_timeout: Duration::from_secs(10),
            tick: Duration::from_secs(5),
            max_hash_failures: 3,
            unchoke_slots: 4,
            rechoke_interval: Duration::from_secs(10),
            optimistic_rounds: 3,
            snub_timeout: Duration::from_secs(15),
            endgame: true,
            peer_download_limit: None,
            peer_upload_limit: None,
            endgame_pieces: 2,
            endgame_copies: 3,
            pex: true,
            pex_interval: Duration::from_secs(60),
            listen_port: 0,
        }
    }
}

/// How long the requests queued on one peer should take it to serve.
const QUEUE_TIME: Duration = Duration::from_secs(3);
/// The least an adapting queue shrinks to: a slow peer should not sit on more than this.
const MIN_QUEUE: usize = 4;
/// Upload requests accepted per received batch.
const MAX_BATCH_REQUESTS: usize = 4096;
/// Pieces a new peer may fetch from us while choked (BEP 6), and the most of theirs we remember.
const ALLOWED_FAST: usize = 10;
const MAX_ALLOWED_FAST: usize = 64;
/// Hash requests are refused while this much is already waiting to be written (they amplify).
const MAX_HASH_BACKLOG: usize = 1 << 20;
const READ_CHUNK: usize = 128 * 1024;
/// Most bytes of blocks read for one peer before writing them out. Queued requests past it wait their turn, so
/// a peer that asks for much and takes nothing cannot make us hold it all.
const MAX_SERVE_BYTES: u64 = 1 << 20;
/// Most memory for the blocks of pieces nobody is fetching at the moment.
const MAX_PARTIAL_BYTES: u64 = 128 << 20;

/// A piece that was hashed: the verdict, and whether more than one peer may have contributed to it.
type Finished = (u32, Result<BlockOutcome, DiskError>, bool);

/// Hand a piece back to the picker. What has arrived of it is kept: whoever takes it up asks only for the rest.
fn release_piece<S: Storage + 'static>(t: &Torrent<S>, picker: &mut Picker, piece: u32) {
    if !picker.release(piece as usize) {
        return; // somebody else is still fetching it
    }
    if !t.disk.has_data(piece) || !picker.keep_partial(piece as usize) {
        picker.forget_data(piece as usize);
        t.disk.discard(piece);
        return;
    }
    let keep = (MAX_PARTIAL_BYTES / t.disk.layout().piece_length.max(1)).max(4) as usize;
    while let Some(old) = picker.trim_partial(keep) {
        t.disk.discard(old as u32);
    }
}

struct Progress {
    piece: u32,
    plen: u32,
    next: u32,
    blocks: u32,
    /// Endgame: another session is fetching this piece too.
    dup: bool,
    /// Some of its blocks may be here already.
    partly: bool,
}

struct Session<S: Storage + 'static> {
    t: Arc<Torrent<S>>,
    cfg: PeerConfig,
    n: usize,
    am_choking: bool,
    am_interested: bool,
    /// The peer told us it is interested in what we have.
    peer_interested: bool,
    /// What the statistics API sees of this session.
    live: Arc<PeerLive>,
    /// The last (flags, in flight, queued) published to `live`.
    published: (u32, usize, usize),
    peer_choking: bool,
    peer_bf: Bitfield,
    got_bitfield: bool,
    told: Bitfield,
    cur: Vec<Progress>,
    inflight: HashSet<(u32, u32)>,
    fails: u32,
    fast: bool,
    /// Pieces we let this peer fetch while choked, and how many such requests it has left.
    granted: Vec<u32>,
    granted_left: usize,
    /// Pieces it lets us fetch while it chokes us.
    allowed: HashSet<u32>,
    /// Pieces it refused to send; not asked again until it unchokes us.
    rejected: HashSet<u32>,
    fin_tx: mpsc::UnboundedSender<Finished>,
    finishing: usize,
    /// Pieces whose last block we delivered and that are being hashed: still pending in the picker.
    verifying: Vec<u32>,
    reads: Vec<(u32, u32, u32)>,
    /// Blocks per piece (for sizing how many pieces must be active).
    bpp: usize,
    /// Current target number of outstanding requests, adapted to this peer's speed.
    depth: usize,
    meter: RateMeter,
    cleaned: bool,
    /// Peer speaks the extension protocol (BEP 10).
    ext: bool,
    /// The peer unchoked us, has our requests, and went quiet: see `PeerConfig::snub_timeout`.
    snubbed: bool,
    /// Where the peer is (known for peers we dialed and for accepted connections).
    remote: Option<SocketAddr>,
    initiator: bool,
    /// We advertised ut_pex to this peer.
    pex_on: bool,
    /// Id the peer asked us to use for ut_pex messages to it.
    peer_pex_id: Option<u8>,
    /// Our entry in the torrent's PEX hub (0 = not listed: nobody can dial this peer).
    pex_id: u64,
    /// Addresses we already told this peer about.
    pex_sent: HashSet<SocketAddr>,
    pex_next: Instant,
    pex_last_in: Option<Instant>,
    pex_accepted: usize,
    /// Our entry in the torrent's choker, and the counters it reads.
    cid: u64,
    pstats: Arc<PeerStats>,
    /// This peer's own speed limits.
    plimits: Limits,
    /// Uploads are deferred until then (upload limit reached).
    up_wake: Option<Instant>,
    /// Socket reads are paused until then (download limit reached).
    dl_pause: Instant,
    /// Last time a block arrived (or the first request went out): the progress clock for timeouts.
    last_block: Instant,
    /// Id the peer asked us to use for ut_metadata messages to it.
    peer_meta_id: Option<u8>,
    meta_served: usize,
}

/// How fast one peer has been delivering, to size its request queue.
///
/// Speed alone decides it. A round trip timed while our own requests wait ahead includes that wait, so a queue sized
/// by round trips asks for an ever longer one.
struct RateMeter {
    /// The queue the measured speed calls for.
    want: usize,
    /// When the window being filled began, and the bytes in it. `None` until the first block.
    window: Option<(Instant, u64)>,
    /// The fastest window of the current second and of the one before.
    best: [f64; 2],
    second: Instant,
}

impl RateMeter {
    fn new(now: Instant, start: usize) -> Self {
        RateMeter { want: start, window: None, best: [0.0; 2], second: now }
    }
    /// The queue to keep after one more block, now `depth`: toward what the speed calls for, up by at most one so
    /// that a quick burst cannot fill it, and down at once.
    fn depth_after(&mut self, now: Instant, bytes: usize, depth: usize, cfg: &PeerConfig) -> usize {
        if let Some(rate) = self.sample(now, bytes) {
            self.want = queue_for(rate, cfg);
        }
        self.want.min(depth + 1)
    }
    /// Feed one received block; returns the speed in bytes per second when a window closes.
    fn sample(&mut self, now: Instant, bytes: usize) -> Option<f64> {
        let Some((since, sum)) = &mut self.window else {
            self.window = Some((now, 0)); // the first block only starts the clock
            return None;
        };
        *sum += bytes as u64;
        let elapsed = now.duration_since(*since);
        if elapsed < Duration::from_millis(100) {
            return None;
        }
        let rate = *sum as f64 / elapsed.as_secs_f64();
        (*since, *sum) = (now, 0);
        // the best of a second or two, so that one quiet spell does not shrink the queue
        if now.duration_since(self.second) > Duration::from_secs(1) {
            self.best = [0.0, self.best[0]];
            self.second = now;
        }
        self.best[0] = self.best[0].max(rate);
        Some(self.best[0].max(self.best[1]))
    }
}

/// The request queue for a peer that delivers `rate` bytes per second: what it serves in [`QUEUE_TIME`].
fn queue_for(rate: f64, cfg: &PeerConfig) -> usize {
    if cfg.pipeline_max <= cfg.pipeline {
        return cfg.pipeline; // not adapting
    }
    let want = (rate * QUEUE_TIME.as_secs_f64() / f64::from(BLOCK)).ceil() as usize;
    want.clamp(cfg.pipeline.min(MIN_QUEUE), cfg.pipeline_max)
}

/// One socket read of at most `chunk` bytes appended to `buf`.
async fn read_some<R: AsyncRead + Unpin>(rd: &mut R, buf: &mut Vec<u8>, chunk: usize) -> io::Result<usize> {
    buf.reserve(chunk);
    if chunk >= READ_CHUNK {
        rd.read_buf(buf).await
    } else {
        (&mut *rd).take(chunk as u64).read_buf(buf).await
    }
}

/// Read a peer's handshake, rejecting garbage as soon as the prefix is wrong.
pub async fn read_handshake<R: AsyncRead + Unpin>(rd: &mut R) -> Result<Handshake, PeerError> {
    let mut buf = [0u8; Handshake::LEN];
    let mut got = 0;
    loop {
        if let Some(h) = Handshake::decode(&buf[..got])? {
            return Ok(h);
        }
        let n = rd.read(&mut buf[got..]).await?;
        if n == 0 {
            return Err(PeerError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
        got += n;
    }
}

fn validate<S: Storage + 'static>(t: &Torrent<S>, theirs: &Handshake) -> Result<(), PeerError> {
    if theirs.info_hash != t.info_hash {
        return Err(PeerError::InfoHashMismatch);
    }
    if theirs.peer_id == t.peer_id {
        return Err(PeerError::SelfConnection);
    }
    Ok(())
}

/// The handshake of a connection we dialed: ours out, theirs in.
pub(crate) async fn greet<S, IO>(t: &Torrent<S>, io: &mut IO) -> Result<Handshake, PeerError>
where
    S: Storage + 'static,
    IO: AsyncRead + AsyncWrite + Unpin,
{
    io.write_all(&Handshake::new(t.info_hash, t.peer_id).encode()).await?;
    io.flush().await?;
    let theirs = read_handshake(io).await?;
    validate(t, &theirs)?;
    Ok(theirs)
}

/// How a session ended, for whoever decides whether to dial that peer again.
pub(crate) struct Ended {
    pub result: Result<(), PeerError>,
    /// Data moved, one way or the other.
    pub traded: bool,
    /// The peer has every piece.
    pub seed: bool,
    /// We closed it to make room.
    pub closed: bool,
}

/// Run a dialed connection whose handshake [`greet`] already did.
pub(crate) async fn run_greeted<S, IO>(
    t: Arc<Torrent<S>>,
    io: IO,
    theirs: Handshake,
    cfg: PeerConfig,
    remote: Option<SocketAddr>,
) -> Ended
where
    S: Storage + 'static,
    IO: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (rd, wr) = tokio::io::split(io);
    session(t, rd, wr, theirs, cfg, remote, true).await
}

/// Run one peer connection to completion. `initiator` = we dialed out.
pub async fn run_peer<S, IO>(t: Arc<Torrent<S>>, io: IO, initiator: bool, cfg: PeerConfig) -> Result<(), PeerError>
where
    S: Storage + 'static,
    IO: AsyncRead + AsyncWrite + Unpin + Send,
{
    run_peer_with(t, io, initiator, cfg, None).await
}

/// Like [`run_peer`], told where the peer is (needed to take part in peer exchange).
pub async fn run_peer_with<S, IO>(
    t: Arc<Torrent<S>>,
    io: IO,
    initiator: bool,
    cfg: PeerConfig,
    remote: Option<SocketAddr>,
) -> Result<(), PeerError>
where
    S: Storage + 'static,
    IO: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (mut rd, mut wr) = tokio::io::split(io);
    let ours = Handshake::new(t.info_hash, t.peer_id);
    let theirs = timeout(cfg.handshake_timeout, async {
        if initiator {
            wr.write_all(&ours.encode()).await?;
            wr.flush().await?;
        }
        let theirs = read_handshake(&mut rd).await?;
        validate(&t, &theirs)?;
        if !initiator {
            wr.write_all(&ours.encode()).await?;
            wr.flush().await?;
        }
        Ok::<_, PeerError>(theirs)
    })
    .await
    .map_err(|_| PeerError::Timeout("handshake"))??;
    session(t, rd, wr, theirs, cfg, remote, initiator).await.result
}

/// Continue as the responder on a connection whose handshake the caller already read
/// (so it could pick the right torrent by info-hash).
pub async fn accept_peer<S, IO>(t: Arc<Torrent<S>>, io: IO, theirs: Handshake, cfg: PeerConfig) -> Result<(), PeerError>
where
    S: Storage + 'static,
    IO: AsyncRead + AsyncWrite + Unpin + Send,
{
    accept_peer_with(t, io, theirs, cfg, None).await
}

/// Like [`accept_peer`], told the remote address (needed to take part in peer exchange).
pub async fn accept_peer_with<S, IO>(
    t: Arc<Torrent<S>>,
    io: IO,
    theirs: Handshake,
    cfg: PeerConfig,
    remote: Option<SocketAddr>,
) -> Result<(), PeerError>
where
    S: Storage + 'static,
    IO: AsyncRead + AsyncWrite + Unpin + Send,
{
    validate(&t, &theirs)?;
    let (rd, mut wr) = tokio::io::split(io);
    let ours = Handshake::new(t.info_hash, t.peer_id);
    timeout(cfg.handshake_timeout, async {
        wr.write_all(&ours.encode()).await?;
        wr.flush().await
    })
    .await
    .map_err(|_| PeerError::Timeout("handshake"))??;
    session(t, rd, wr, theirs, cfg, remote, false).await.result
}

async fn session<S, R, W>(
    t: Arc<Torrent<S>>,
    mut rd: R,
    mut wr: W,
    hs: Handshake,
    cfg: PeerConfig,
    remote: Option<SocketAddr>,
    initiator: bool,
) -> Ended
where
    S: Storage + 'static,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let n = t.disk.num_pieces();
    let (fin_tx, fin_rx) = mpsc::unbounded_channel();
    let bpp = t.disk.layout().piece_length.div_ceil(u64::from(BLOCK)).max(1) as usize;
    let depth = cfg.pipeline;
    let pex_on = cfg.pex && !t.private && hs.supports_extensions();
    let pstats = Arc::new(PeerStats::default());
    let cid = t.choker.register(pstats.clone());
    let live = Arc::new(PeerLive::new(hs.peer_id, !initiator, pstats.clone()));
    let plimits = t.register_peer(cid, remote, (cfg.peer_download_limit, cfg.peer_upload_limit), live.clone());
    let mut s = Session {
        t,
        cfg,
        n,
        am_choking: true,
        am_interested: false,
        peer_interested: false,
        live: live.clone(),
        published: (u32::MAX, usize::MAX, usize::MAX),
        peer_choking: true,
        peer_bf: Bitfield::new(n),
        got_bitfield: false,
        told: Bitfield::new(n),
        cur: Vec::new(),
        inflight: HashSet::new(),
        fails: 0,
        fast: hs.supports_fast(),
        granted: Vec::new(),
        granted_left: 0,
        allowed: HashSet::new(),
        rejected: HashSet::new(),
        fin_tx,
        finishing: 0,
        verifying: Vec::new(),
        reads: Vec::new(),
        bpp,
        depth,
        meter: RateMeter::new(Instant::now(), depth),
        cleaned: false,
        ext: hs.supports_extensions(),
        snubbed: false,
        remote,
        initiator,
        pex_on,
        peer_pex_id: None,
        pex_id: 0,
        pex_sent: HashSet::new(),
        pex_next: Instant::now(),
        pex_last_in: None,
        pex_accepted: 0,
        cid,
        pstats,
        plimits,
        up_wake: None,
        dl_pause: Instant::now(),
        last_block: Instant::now(),
        peer_meta_id: None,
        meta_served: 0,
    };
    // a peer we dialed is known to be reachable at that address
    if initiator && !s.t.private {
        if let Some(a) = remote.filter(crate::pex::dialable) {
            s.pex_id = s.t.pex.register(a, crate::pex::FLAG_OUTGOING);
        }
    }
    let result = s.drive(&mut rd, &mut wr, fin_rx).await;
    let moved = |c: &std::sync::atomic::AtomicU64| c.load(std::sync::atomic::Ordering::Relaxed);
    Ended {
        result,
        traded: moved(&s.pstats.down) + moved(&s.pstats.up) > 0,
        seed: s.n > 0 && s.peer_bf.count_ones() == s.n,
        closed: s.live.close.load(std::sync::atomic::Ordering::Relaxed),
    }
    // `s` is dropped here, or when this future is cancelled: Drop releases everything
}

impl<S: Storage + 'static> Session<S> {
    async fn drive<R, W>(
        &mut self,
        rd: &mut R,
        wr: &mut W,
        mut fin_rx: mpsc::UnboundedReceiver<Finished>,
    ) -> Result<(), PeerError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut out: Vec<u8> = Vec::new();
        if self.ext {
            let hs = crate::ext::our_handshake(
                self.t.info_bytes.len(),
                self.pex_on,
                if self.pex_on { self.cfg.listen_port } else { 0 },
            );
            Message::Extended { id: 0, payload: &hs }.encode_into(&mut out);
        }
        let have = self.t.have_snapshot();
        if have.count_ones() > 0 {
            Message::Bitfield(have.as_bytes()).encode_into(&mut out);
        } else if self.fast {
            Message::HaveNone.encode_into(&mut out);
        }
        self.grant_fast(&have, &mut out);
        self.told = have;
        let mut have_rx = self.t.subscribe_have();
        let mut choke_rx = self.t.choker.subscribe();
        let mut work_rx = self.t.subscribe_work();
        let mut tick = interval(self.cfg.tick.min(self.cfg.rechoke_interval));
        let mut inbuf: Vec<u8> = Vec::new();
        let (mut last_recv, mut last_send) = (Instant::now(), Instant::now());

        loop {
            self.publish();
            if !out.is_empty() {
                crate::stat!(SOCK_WRITES);
                crate::stat!(SOCK_WRITE_BYTES, out.len());
                // the other timeouts are checked by this same loop, so a peer that stops reading needs one here
                tokio::time::timeout(self.cfg.idle_timeout, async {
                    wr.write_all(&out).await?;
                    wr.flush().await
                })
                .await
                .map_err(|_| PeerError::Timeout("peer stopped reading"))??;
                out.clear();
                last_send = Instant::now();
            }
            // speed limits: read in small steps (so a pause stays short) and stop reading while in debt
            let limited = self.t.download_limited(&self.plimits);
            let chunk = if limited {
                (self.t.download_limit(&self.plimits).unwrap_or(READ_CHUNK as u64) / 8).clamp(4096, READ_CHUNK as u64)
                    as usize
            } else {
                READ_CHUNK
            };
            let (dl_pause, up_wake) = (self.dl_pause, self.up_wake);
            let paused = limited && dl_pause > Instant::now();
            tokio::select! {
                r = read_some(&mut *rd, &mut inbuf, chunk), if !paused => {
                    let nread = r?;
                    if nread == 0 { return Ok(()); }
                    crate::stat!(SOCK_READS);
                    crate::stat!(SOCK_READ_BYTES, nread);
                    last_recv = Instant::now();
                    if limited {
                        let w = self.t.download_pause(&self.plimits, nread as u64);
                        if !w.is_zero() {
                            self.dl_pause = last_recv + w;
                        }
                    }
                    let mut pos = 0;
                    while let Some((m, used)) = Message::decode(&inbuf[pos..])? {
                        self.on_message(m, &mut out).await?;
                        pos += used;
                    }
                    inbuf.drain(..pos);
                    self.serve_reads(&mut out).await?;
                }
                Some((done, res, mixed)) = fin_rx.recv() => {
                    self.finishing -= 1;
                    self.verifying.retain(|p| *p != done);
                    match res? {
                        BlockOutcome::PieceVerified => self.update_interest(&mut out),
                        BlockOutcome::PieceFailed if !mixed => {
                            self.fails += 1;
                            if self.fails >= self.cfg.max_hash_failures { return Err(PeerError::TooManyHashFailures); }
                        }
                        BlockOutcome::PieceFailed | BlockOutcome::Buffered | BlockOutcome::Duplicate => {}
                    }
                    self.refill(&mut out);
                }
                // the rest of a large batch of requests, a slice at a time
                _ = std::future::ready(()), if !self.reads.is_empty() && self.up_wake.is_none() => {
                    self.serve_reads(&mut out).await?;
                }
                _ = tokio::time::sleep_until(dl_pause.into()), if paused => {}
                _ = tokio::time::sleep_until(up_wake.unwrap_or_else(Instant::now).into()), if up_wake.is_some() => {
                    self.up_wake = None;
                    self.serve_reads(&mut out).await?;
                }
                _ = choke_rx.changed() => self.sync_choke(&mut out),
                _ = work_rx.changed() => {
                    // what we want may have changed too (file priorities)
                    self.update_interest(&mut out);
                    self.refill(&mut out);
                }
                ev = have_rx.recv() => match ev {
                    Ok(i) => {
                        if !self.told.get(i as usize) {
                            self.told.set(i as usize);
                            Message::Have(i).encode_into(&mut out);
                        }
                        self.piece_finished(i, &mut out);
                        self.update_interest(&mut out);
                    }
                    Err(RecvError::Lagged(_)) => {
                        let have = self.t.have_snapshot();
                        for i in have.iter_ones() {
                            if !self.told.get(i) { self.told.set(i); Message::Have(i as u32).encode_into(&mut out); }
                        }
                        let ours: Vec<u32> = self.cur.iter().map(|c| c.piece).collect();
                        for i in ours {
                            if have.get(i as usize) {
                                self.piece_finished(i, &mut out);
                            }
                        }
                        self.update_interest(&mut out);
                    }
                    Err(RecvError::Closed) => {}
                },
                _ = tick.tick() => {
                    if self.live.close.load(std::sync::atomic::Ordering::Relaxed) {
                        return Ok(()); // the engine wants this place for someone else
                    }
                    let now = Instant::now();
                    // silence caused by our own download limit is not the peer's fault
                    let throttled = self.dl_pause > now;
                    // a peer is dead when nothing has arrived for a while, however many requests wait on it
                    if !throttled && !self.inflight.is_empty() && now.duration_since(self.last_block) > self.cfg.request_timeout {
                        return Err(PeerError::Timeout("block request"));
                    }
                    if !throttled && now.duration_since(last_recv) > self.cfg.idle_timeout {
                        return Err(PeerError::Timeout("idle peer"));
                    }
                    self.sweep_lost_pieces();
                    if self.peer_choking && !self.allowed.is_empty() {
                        self.refill(&mut out);
                    }
                    if !self.snubbed && !throttled && !self.cfg.snub_timeout.is_zero() && !self.peer_choking && !self.inflight.is_empty() && now.duration_since(self.last_block) > self.cfg.snub_timeout {
                        self.snub(&mut out);
                    }
                    self.t.choker.maybe_rechoke(&self.cfg.choke_params(), self.t.is_complete());
                    self.sync_choke(&mut out);
                    self.maybe_send_pex(&mut out);
                    if now.duration_since(last_send) > self.cfg.keepalive {
                        Message::KeepAlive.encode_into(&mut out);
                    }
                }
            }
        }
    }

    /// BEP 10 / BEP 9. Anything malformed is ignored: extensions are optional, never a reason to drop a peer.
    fn on_extended(&mut self, id: u8, payload: &[u8], out: &mut Vec<u8>) {
        if !self.ext {
            return;
        }
        if id == 0 {
            if let Some(e) = crate::ext::parse_handshake(payload) {
                self.peer_meta_id = e.ut_metadata;
                if self.pex_on {
                    self.peer_pex_id = e.ut_pex;
                }
                // an inbound peer tells us its listen port; its address is then (its ip, that port)
                if !self.initiator && self.pex_id == 0 && !self.t.private {
                    if let (Some(r), Some(port)) = (self.remote, e.listen_port) {
                        let a = SocketAddr::new(r.ip(), port);
                        if crate::pex::dialable(&a) {
                            self.pex_id = self.t.pex.register(a, 0);
                        }
                    }
                }
                self.pex_next = Instant::now();
                self.maybe_send_pex(out);
            }
        } else if id == crate::pex::UT_PEX {
            if self.pex_on {
                self.on_pex(payload);
            }
        } else if id == crate::ext::UT_METADATA {
            let (Some(their_id), Some(crate::ext::MetaMsg::Request(piece))) =
                (self.peer_meta_id, crate::ext::parse_metadata_msg(payload))
            else {
                return;
            };
            // bounded, so a peer cannot use us to pull unlimited data for a tiny request
            let cap = (2 * crate::ext::piece_count(self.t.info_bytes.len())).max(64);
            if self.meta_served >= cap {
                return;
            }
            self.meta_served += 1;
            let reply = crate::ext::answer_request(&self.t.info_bytes, piece);
            Message::Extended { id: their_id, payload: &reply }.encode_into(out);
        }
    }

    /// Tell the peer which peers we know that it does not: additions and removals since last time.
    fn maybe_send_pex(&mut self, out: &mut Vec<u8>) {
        let Some(their_id) = self.peer_pex_id else { return };
        let now = Instant::now();
        if now < self.pex_next {
            return;
        }
        self.pex_next = now + self.cfg.pex_interval;
        if self.pex_id != 0 {
            let seed = self.n > 0 && self.peer_bf.count_ones() == self.n;
            let flags = (if self.initiator { crate::pex::FLAG_OUTGOING } else { 0 })
                | (if seed { crate::pex::FLAG_SEED } else { 0 });
            self.t.pex.set_flags(self.pex_id, flags);
        }
        let cur = self.t.pex.snapshot(self.pex_id);
        let added: Vec<(SocketAddr, u8)> = cur
            .iter()
            .filter(|(a, _)| !self.pex_sent.contains(*a))
            .map(|(a, f)| (*a, *f))
            .take(crate::pex::MAX_PER_MESSAGE)
            .collect();
        let dropped: Vec<SocketAddr> =
            self.pex_sent.iter().filter(|a| !cur.contains_key(*a)).copied().take(crate::pex::MAX_PER_MESSAGE).collect();
        if added.is_empty() && dropped.is_empty() {
            return;
        }
        for (a, _) in &added {
            self.pex_sent.insert(*a);
        }
        for a in &dropped {
            self.pex_sent.remove(a);
        }
        let payload = crate::pex::encode(&crate::pex::PexMessage { added, dropped });
        Message::Extended { id: their_id, payload: &payload }.encode_into(out);
    }

    /// Peers a neighbour told us about. Bounded per message and per connection, and rate-limited.
    fn on_pex(&mut self, payload: &[u8]) {
        let now = Instant::now();
        if self.pex_last_in.is_some_and(|last| now.duration_since(last) < self.cfg.pex_interval / 4) {
            return; // a peer talking faster than the protocol allows is not worth listening to
        }
        let Some(m) = crate::pex::decode(payload) else { return };
        self.pex_last_in = Some(now);
        for (addr, _) in m.added {
            if self.pex_accepted >= crate::pex::MAX_ACCEPT_PER_PEER {
                break;
            }
            if Some(addr) == self.remote || self.t.pex.contains_addr(&addr) {
                continue; // that is the peer itself, or someone we are already connected to
            }
            if self.t.pex_discovered(addr) {
                self.pex_accepted += 1;
            }
        }
    }

    async fn on_message(&mut self, m: Message<'_>, out: &mut Vec<u8>) -> Result<(), PeerError> {
        match m {
            Message::KeepAlive | Message::Port(_) | Message::Unknown { .. } => {}
            Message::Extended { id, payload } => self.on_extended(id, payload, out),
            Message::HashRequest(spec) => {
                let reply = self
                    .t
                    .trees
                    .get(&spec.pieces_root)
                    .filter(|_| out.len() < MAX_HASH_BACKLOG)
                    .and_then(|t| t.answer(spec.base_layer, spec.index, spec.length, spec.proof_layers));
                match &reply {
                    Some(hashes) => Message::Hashes { spec, hashes }.encode_into(out),
                    None => Message::HashReject(spec).encode_into(out),
                }
            }
            // we only ask for hashes while fetching metadata, so none arrive here
            Message::Hashes { .. } | Message::HashReject(_) => {}
            // a suggestion is only that: rarest-first picks better than the peer can for us
            Message::Cancel { .. } | Message::SuggestPiece(_) => {}
            Message::AllowedFast(i) => {
                if self.fast && (i as usize) < self.n && self.allowed.len() < MAX_ALLOWED_FAST {
                    self.allowed.insert(i);
                    self.update_interest(out);
                    self.refill(out);
                }
            }
            Message::RejectRequest { index, begin, .. } => {
                if self.fast && self.inflight.remove(&(index, begin)) {
                    self.give_up_piece(index);
                    self.refill(out);
                }
            }
            Message::Bitfield(b) => {
                if self.got_bitfield {
                    return Err(PeerError::Protocol("second bitfield"));
                }
                self.got_bitfield = true;
                let bf = Bitfield::from_wire(b, self.n).map_err(|_| PeerError::Protocol("invalid bitfield"))?;
                self.set_peer_bitfield(bf, out);
            }
            Message::HaveAll if self.fast => {
                self.got_bitfield = true;
                self.set_peer_bitfield(Bitfield::full(self.n), out);
            }
            Message::HaveNone if self.fast => self.got_bitfield = true,
            Message::HaveAll | Message::HaveNone => {
                return Err(PeerError::Protocol("fast message without fast extension"))
            }
            Message::Have(i) => {
                let i = i as usize;
                if i >= self.n {
                    return Err(PeerError::Protocol("have out of range"));
                }
                if !self.peer_bf.get(i) {
                    self.peer_bf.set(i);
                    self.live.pieces.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.t.picker.lock().unwrap().peer_has(i);
                }
                self.update_interest(out);
                self.refill(out);
            }
            Message::Interested => {
                self.peer_interested = true;
                self.t.choker.set_interested(self.cid, true, &self.cfg.choke_params());
                self.sync_choke(out);
            }
            Message::NotInterested => {
                self.peer_interested = false;
                self.t.choker.set_interested(self.cid, false, &self.cfg.choke_params());
                self.sync_choke(out);
            }
            Message::Choke => {
                self.peer_choking = true;
                self.abandon_requests();
                self.set_snubbed(false); // choked, not snubbing: it told us so
            }
            Message::Unchoke => {
                self.peer_choking = false;
                self.rejected.clear();
                self.refill(out);
            }
            Message::Request { index, begin, length } => {
                if length == 0 || length > MAX_READ || index as usize >= self.n {
                    return Err(PeerError::Protocol("invalid request"));
                }
                let early = self.am_choking && self.may_fetch_early(index);
                if (self.am_choking && !early) || !self.t.picker.lock().unwrap().have().get(index as usize) {
                    // choked or we don't have it: fast-extension peers are told, others are ignored
                    if self.fast {
                        Message::RejectRequest { index, begin, length }.encode_into(out);
                    }
                    return Ok(());
                }
                if self.reads.len() >= MAX_BATCH_REQUESTS {
                    return Err(PeerError::Protocol("request flood"));
                }
                if early {
                    self.granted_left -= 1;
                }
                self.reads.push((index, begin, length)); // served in one batch after this read
            }
            Message::Piece { index, begin, block } => {
                if !self.inflight.remove(&(index, begin)) {
                    return Ok(()); // unsolicited or late (after choke): ignore
                }
                self.t.downloaded.fetch_add(block.len() as u64, std::sync::atomic::Ordering::Relaxed);
                self.pstats.down.fetch_add(block.len() as u64, std::sync::atomic::Ordering::Relaxed);
                self.last_block = Instant::now();
                if self.snubbed {
                    self.set_snubbed(false); // it answered the probe
                }
                self.depth = self.meter.depth_after(self.last_block, block.len(), self.depth, &self.cfg);
                match self.t.disk.buffer_block(index, begin, block)? {
                    Buffered::Pending => {}
                    Buffered::Duplicate => {
                        self.t.wasted.fetch_add(block.len() as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                    Buffered::Complete(piece) => {
                        // Hash + write on a blocking thread while we keep reading the socket.
                        self.cur.retain(|p| p.piece != index);
                        self.finishing += 1;
                        self.verifying.push(index);
                        self.t.picker.lock().unwrap().set_checking(index as usize, true);
                        let (t, tx) = (self.t.clone(), self.fin_tx.clone());
                        tokio::task::spawn_blocking(move || {
                            crate::stat!(PIECES_FINISHED);
                            let r = t.disk.finish_piece(piece);
                            let mut mixed = false;
                            match &r {
                                Ok(BlockOutcome::PieceVerified) => t.piece_done(index as usize),
                                _ => {
                                    let mut picker = t.picker.lock().unwrap();
                                    mixed = picker.is_mixed(index as usize);
                                    picker.set_checking(index as usize, false);
                                    if picker.release(index as usize) {
                                        picker.forget_data(index as usize);
                                    }
                                    drop(picker);
                                    t.notify_work();
                                }
                            }
                            let _ = tx.send((index, r, mixed));
                        });
                    }
                }
                self.refill(out);
            }
        }
        Ok(())
    }

    /// Answer every queued request with one thread hop, reading file data straight into `out`.
    async fn serve_reads(&mut self, out: &mut Vec<u8>) -> Result<(), PeerError> {
        if self.reads.is_empty() {
            return Ok(());
        }
        if self.am_choking {
            self.drop_pending_reads(out);
            if self.reads.is_empty() {
                return Ok(());
            }
        }
        let mut bytes = 0;
        let batch = self
            .reads
            .iter()
            .take_while(|r| {
                bytes += u64::from(r.2);
                bytes <= MAX_SERVE_BYTES
            })
            .count();
        // upload limit: serve as many queued requests as the budget allows, the rest wait for the timer
        let allowed = if self.t.upload_limited(&self.plimits) {
            let mut k = 0;
            for r in &self.reads[..batch] {
                match self.t.try_upload(&self.plimits, u64::from(r.2) + 13) {
                    Ok(()) => k += 1,
                    Err(w) => {
                        self.up_wake = Some(Instant::now() + w);
                        break;
                    }
                }
            }
            k
        } else {
            batch
        };
        if allowed == 0 {
            return Ok(());
        }
        let reqs: Vec<_> = if allowed == self.reads.len() {
            std::mem::take(&mut self.reads)
        } else {
            self.reads.drain(..allowed).collect()
        };
        if self.reads.is_empty() {
            self.up_wake = None;
        }
        let total: u64 = reqs.iter().map(|r| u64::from(r.2)).sum();
        crate::stat!(SERVE_CALLS);
        crate::stat!(SERVE_REQS, reqs.len());
        let disk = self.t.disk.clone();
        let mut buf = std::mem::take(out);
        let (buf, res) = tokio::task::spawn_blocking(move || {
            for &(index, begin, len) in &reqs {
                let at = buf.len() + 13;
                encode_piece_header(&mut buf, index, begin, len as usize);
                buf.resize(at + len as usize, 0);
                if let Err(e) = disk.read_block(index, begin, &mut buf[at..]) {
                    return (buf, Err(e));
                }
            }
            (buf, Ok(()))
        })
        .await
        .map_err(|_| PeerError::Protocol("disk task failed"))?;
        *out = buf;
        if res.is_ok() {
            self.t.uploaded.fetch_add(total, std::sync::atomic::Ordering::Relaxed);
            self.pstats.up.fetch_add(total, std::sync::atomic::Ordering::Relaxed);
        }
        match res {
            Ok(()) => Ok(()),
            Err(DiskError::InvalidBlock) => Err(PeerError::Protocol("request outside piece")),
            Err(e) => Err(e.into()),
        }
    }

    /// Apply the choker's current decision for this peer.
    fn sync_choke(&mut self, out: &mut Vec<u8>) {
        let want_unchoked = self.t.choker.is_unchoked(self.cid);
        if want_unchoked && self.am_choking {
            self.am_choking = false;
            Message::Unchoke.encode_into(out);
        } else if !want_unchoked && !self.am_choking {
            self.am_choking = true;
            Message::Choke.encode_into(out);
            self.drop_pending_reads(out);
        }
    }

    /// Requests we queued but will no longer serve. Fast-extension peers are told so they can re-ask elsewhere.
    fn drop_pending_reads(&mut self, out: &mut Vec<u8>) {
        let (fast, granted) = (self.fast, &self.granted);
        self.reads.retain(|&(index, begin, length)| {
            let keep = granted.contains(&index);
            if !keep && fast {
                Message::RejectRequest { index, begin, length }.encode_into(out);
            }
            keep
        });
        self.up_wake = None;
    }

    /// Tell a peer which pieces it may fetch before we unchoke it, so that it has something to trade.
    fn grant_fast(&mut self, have: &Bitfield, out: &mut Vec<u8>) {
        let ip = self.remote.map(|a| a.ip().to_canonical());
        let Some(std::net::IpAddr::V4(ip)) = ip else { return };
        // on a small torrent the set would be most of it, and choking would mean nothing
        if !self.fast || self.n < 4 * ALLOWED_FAST {
            return;
        }
        for index in crate::wire::allowed_fast_set(ip, &self.t.info_hash, self.n, ALLOWED_FAST) {
            if have.get(index as usize) {
                self.granted.push(index);
                Message::AllowedFast(index).encode_into(out);
            }
        }
        // room to fetch each of them twice over, and no more
        self.granted_left = 2 * self.granted.len() * self.bpp;
    }

    /// Only a peer that still has next to nothing gets the head start.
    fn may_fetch_early(&self, index: u32) -> bool {
        self.fast && self.granted_left > 0 && self.granted.contains(&index) && self.peer_bf.count_ones() < ALLOWED_FAST
    }

    /// The peer refused a block: hand the whole piece back so that somebody else fetches it.
    fn give_up_piece(&mut self, index: u32) {
        self.rejected.insert(index);
        self.inflight.retain(|&(piece, _)| piece != index);
        if let Some(at) = self.cur.iter().position(|p| p.piece == index) {
            self.cur.remove(at);
            release_piece(&self.t, &mut self.t.picker.lock().unwrap(), index);
            self.t.notify_work();
        }
    }

    /// The pieces worth asking this peer for, when that is fewer than all it has.
    fn askable(&self) -> Option<Bitfield> {
        if !self.peer_choking && self.rejected.is_empty() {
            return None;
        }
        let mut bf = Bitfield::new(self.n);
        for i in self.peer_bf.iter_ones() {
            let index = i as u32;
            if !self.rejected.contains(&index) && (!self.peer_choking || self.allowed.contains(&index)) {
                bf.set(i);
            }
        }
        Some(bf)
    }

    fn set_peer_bitfield(&mut self, bf: Bitfield, out: &mut Vec<u8>) {
        self.t.picker.lock().unwrap().peer_joined(&bf);
        self.live.pieces.store(bf.count_ones(), std::sync::atomic::Ordering::Relaxed);
        self.peer_bf = bf;
        self.update_interest(out);
        self.refill(out);
    }

    fn update_interest(&mut self, out: &mut Vec<u8>) {
        let wants = self.t.picker.lock().unwrap().wants(&self.peer_bf);
        if wants != self.am_interested {
            self.am_interested = wants;
            if wants { Message::Interested } else { Message::NotInterested }.encode_into(out);
            if !wants {
                self.set_snubbed(false); // nothing left to snub it for
            }
        }
    }

    /// Top up the request pipeline from the pieces this peer is working on.
    fn refill(&mut self, out: &mut Vec<u8>) {
        if (self.peer_choking && self.allowed.is_empty()) || !self.am_interested {
            return;
        }
        // the allowed pieces are scattered; in sequential order, wait to be unchoked instead
        if self.peer_choking && self.t.picker.lock().unwrap().sequential() {
            return;
        }
        let askable = self.askable();
        // a snubbed peer gets one piece at a time: enough to notice it recovering, too little to hoard
        let (depth, active_cap) = if self.snubbed {
            (self.depth.min(self.bpp), 1)
        } else {
            (self.depth, self.cfg.active_pieces.max(self.depth.div_ceil(self.bpp)))
        };
        let finish_cap = self.depth.max(8);
        while self.inflight.len() < depth {
            let slot = self.cur.iter().position(|p| p.next < p.blocks);
            let i = match slot {
                Some(i) => i,
                None => {
                    if self.cur.len() >= active_cap || self.finishing >= finish_cap {
                        break;
                    }
                    let mut dup = false;
                    let mut picked;
                    {
                        let mut picker = self.t.picker.lock().unwrap();
                        let bf = askable.as_ref().unwrap_or(&self.peer_bf);
                        picked = if self.snubbed { picker.pick_fresh(bf) } else { picker.pick(bf) };
                        // nothing new to ask for: help with a piece somebody else is fetching
                        if picked.is_none()
                            && self.cfg.endgame
                            && !self.snubbed
                            && self.cur.iter().filter(|c| c.dup).count() < self.cfg.endgame_pieces
                        {
                            let (cur, verifying) = (&self.cur, &self.verifying);
                            picked = picker.endgame_pick(
                                bf,
                                |p| cur.iter().any(|c| c.piece as usize == p) || verifying.contains(&(p as u32)),
                                self.cfg.endgame_copies,
                            );
                            dup = picked.is_some();
                        }
                        if let Some(p) = picked {
                            picker.mark_source(p, self.cid);
                        }
                    }
                    let Some(piece) = picked else { break };
                    let plen = self.t.disk.layout().piece_len(piece) as u32;
                    let blocks = plen.div_ceil(BLOCK);
                    let partly = dup || self.t.disk.has_data(piece as u32);
                    self.cur.push(Progress { piece: piece as u32, plen, next: 0, blocks, dup, partly });
                    self.cur.len() - 1
                }
            };
            if self.inflight.is_empty() {
                self.last_block = Instant::now();
            }
            let p = &mut self.cur[i];
            if p.partly {
                // do not ask for what is already here
                while p.next < p.blocks && self.t.disk.has_block(p.piece, p.next * BLOCK) {
                    p.next += 1;
                }
                if p.next >= p.blocks {
                    continue;
                }
            }
            let begin = p.next * BLOCK;
            let length = BLOCK.min(p.plen - begin);
            p.next += 1;
            Message::Request { index: p.piece, begin, length }.encode_into(out);
            self.inflight.insert((p.piece, begin));
        }
    }

    /// A piece we were fetching (as the original or as an endgame duplicate) was completed by
    /// another session: stop asking for it.
    fn piece_finished(&mut self, index: u32, out: &mut Vec<u8>) {
        let Some(pos) = self.cur.iter().position(|p| p.piece == index) else { return };
        self.cur.remove(pos);
        let waiting: Vec<(u32, u32)> = self.inflight.iter().filter(|k| k.0 == index).copied().collect();
        for (i, begin) in waiting {
            let plen = self.t.disk.layout().piece_len(i as usize) as u32;
            Message::Cancel { index: i, begin, length: BLOCK.min(plen.saturating_sub(begin)) }.encode_into(out);
            self.inflight.remove(&(i, begin));
        }
        self.t.disk.discard(index); // a block that slipped in before we heard: nothing is left to complete
        self.refill(out);
    }

    /// A piece whose blocks were all requested and answered, yet which never completed, lost its
    /// shared buffer (another session's copy failed its hash check and took it). Give it back. One that is being
    /// hashed is not lost: it stays until the verdict.
    fn sweep_lost_pieces(&mut self) {
        if self.cur.iter().all(|p| p.next < p.blocks) {
            return;
        }
        let inflight = &self.inflight;
        let mut picker = self.t.picker.lock().unwrap();
        let lost: Vec<u32> = self
            .cur
            .iter()
            .filter(|p| p.next >= p.blocks && !inflight.iter().any(|k| k.0 == p.piece))
            .map(|p| p.piece)
            .filter(|&p| !picker.is_checking(p as usize))
            .collect();
        if lost.is_empty() {
            return;
        }
        for &piece in &lost {
            release_piece(&self.t, &mut picker, piece);
        }
        drop(picker);
        self.cur.retain(|p| !lost.contains(&p.piece));
        self.t.notify_work();
    }

    /// Make the session's state visible to the statistics API (a few loads and a compare when nothing changed).
    fn publish(&mut self) {
        let mut f = 0;
        for (on, bit) in [
            (self.am_choking, flag::WE_CHOKE),
            (self.peer_choking, flag::THEY_CHOKE),
            (self.am_interested, flag::WE_INTERESTED),
            (self.peer_interested, flag::THEY_INTERESTED),
            (self.snubbed, flag::SNUBBED),
        ] {
            if on {
                f |= bit;
            }
        }
        let now = (f, self.inflight.len(), self.reads.len());
        if now != self.published {
            self.published = now;
            let o = std::sync::atomic::Ordering::Relaxed;
            self.live.flags.store(now.0, o);
            self.live.inflight.store(now.1, o);
            self.live.queued.store(now.2, o);
        }
    }

    fn set_snubbed(&mut self, on: bool) {
        if self.snubbed != on {
            self.snubbed = on;
            self.t.choker.set_snubbed(self.cid, on, &self.cfg.choke_params(), self.t.is_complete());
        }
    }

    /// The peer unchoked us but went quiet: tell it to forget our requests, hand its pieces back to
    /// the others, and ask it for a single piece to see whether it comes back.
    fn snub(&mut self, out: &mut Vec<u8>) {
        self.set_snubbed(true);
        let waiting: Vec<(u32, u32)> = self.inflight.iter().copied().collect();
        for (index, begin) in waiting {
            let plen = self.t.disk.layout().piece_len(index as usize) as u32;
            Message::Cancel { index, begin, length: BLOCK.min(plen.saturating_sub(begin)) }.encode_into(out);
        }
        self.abandon_requests();
        self.refill(out);
    }

    /// Give everything we were fetching back (choked, or the session is ending).
    fn abandon_requests(&mut self) {
        if self.cur.is_empty() {
            self.inflight.clear();
            return;
        }
        let mut picker = self.t.picker.lock().unwrap();
        for p in self.cur.drain(..) {
            release_piece(&self.t, &mut picker, p.piece);
        }
        drop(picker);
        self.inflight.clear();
        self.t.notify_work(); // other sessions may be idle for lack of pieces: these are free again
    }

    fn cleanup(&mut self) {
        if std::mem::replace(&mut self.cleaned, true) {
            return;
        }
        self.abandon_requests();
        self.t.unregister_peer_limits(self.cid);
        self.t.picker.lock().unwrap().peer_left(&self.peer_bf);
        self.t.choker.unregister(self.cid, &self.cfg.choke_params(), self.t.is_complete());
        if self.pex_id != 0 {
            self.t.pex.unregister(self.pex_id);
        }
    }
}

impl<S: Storage + 'static> Drop for Session<S> {
    /// Runs on normal exit, on error, and when the session future is cancelled (pause/remove/shutdown).
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::Metainfo;
    use crate::picker::Bitfield;
    use crate::storage::{MemStorage, Storage};
    use sha1::{Digest, Sha1};
    use tokio::io::duplex;

    const PIECE: usize = 32768;

    fn payload(len: usize) -> Vec<u8> {
        let mut x = 0x2545F4914F6CDD1Du64;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }
    fn torrent_bytes(data: &[u8]) -> Vec<u8> {
        let mut hashes = Vec::new();
        for c in data.chunks(PIECE) {
            hashes.extend_from_slice(&Sha1::digest(c));
        }
        let mut info =
            format!("d6:lengthi{}e4:name4:blob12:piece lengthi{PIECE}e6:pieces{}:", data.len(), hashes.len())
                .into_bytes();
        info.extend_from_slice(&hashes);
        info.push(b'e');
        let mut t = b"d4:info".to_vec();
        t.extend_from_slice(&info);
        t.push(b'e');
        t
    }
    fn fast_cfg() -> PeerConfig {
        PeerConfig {
            tick: Duration::from_millis(20),
            request_timeout: Duration::from_millis(300),
            ..PeerConfig::default()
        }
    }
    fn pid(b: u8) -> [u8; 20] {
        [b; 20]
    }
    /// A torrent whose storage already holds `data` (a seeder).
    fn seeder(meta: &Metainfo<'_>, data: &[u8], id: u8) -> Arc<Torrent<MemStorage>> {
        let st = MemStorage::new(data.len() as u64);
        st.write_at(0, data).unwrap();
        let t = Torrent::new(meta, st, pid(id));
        t.mark_have(&Bitfield::full(meta.num_pieces()));
        t
    }
    fn leecher(meta: &Metainfo<'_>, id: u8) -> Arc<Torrent<MemStorage>> {
        Torrent::new(meta, MemStorage::new(meta.total_length), pid(id))
    }
    fn connect(
        a: &Arc<Torrent<MemStorage>>,
        b: &Arc<Torrent<MemStorage>>,
        cfg: PeerConfig,
    ) -> (tokio::task::JoinHandle<Result<(), PeerError>>, tokio::task::JoinHandle<Result<(), PeerError>>) {
        let (x, y) = duplex(1 << 20);
        (tokio::spawn(run_peer(a.clone(), x, true, cfg.clone())), tokio::spawn(run_peer(b.clone(), y, false, cfg)))
    }
    async fn wait_done(t: &Torrent<MemStorage>) {
        let mut rx = t.subscribe_done();
        timeout(Duration::from_secs(10), async {
            while !*rx.borrow_and_update() {
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("download did not finish in time");
    }

    #[tokio::test]
    async fn leecher_downloads_everything_from_a_seeder() {
        let data = payload(PIECE * 7 + 12_345); // short last piece
        let tb = torrent_bytes(&data);
        let meta = Metainfo::parse(&tb).unwrap();
        let (s, l) = (seeder(&meta, &data, 1), leecher(&meta, 2));
        let (hs, hl) = connect(&l, &s, PeerConfig::default());
        wait_done(&l).await;
        assert_eq!(l.progress(), (8, 8));
        // verify the bytes, not just the bookkeeping
        let mut got = vec![0u8; data.len()];
        l.disk.storage().read_at(0, &mut got).unwrap();
        assert_eq!(got, data);
        hs.abort();
        hl.abort();
    }

    #[tokio::test]
    async fn two_seeders_share_one_picker() {
        let data = payload(PIECE * 20);
        let tb = torrent_bytes(&data);
        let meta = Metainfo::parse(&tb).unwrap();
        let (s1, s2, l) = (seeder(&meta, &data, 1), seeder(&meta, &data, 2), leecher(&meta, 3));
        let a = connect(&l, &s1, PeerConfig::default());
        let b = connect(&l, &s2, PeerConfig::default());
        wait_done(&l).await;
        let mut got = vec![0u8; data.len()];
        l.disk.storage().read_at(0, &mut got).unwrap();
        assert_eq!(got, data);
        for h in [a.0, a.1, b.0, b.1] {
            h.abort();
        }
    }

    #[tokio::test]
    async fn leecher_becomes_a_seeder_for_a_third_peer() {
        let data = payload(PIECE * 6);
        let tb = torrent_bytes(&data);
        let meta = Metainfo::parse(&tb).unwrap();
        let (s, l1, l2) = (seeder(&meta, &data, 1), leecher(&meta, 2), leecher(&meta, 3));
        let a = connect(&l1, &s, PeerConfig::default());
        wait_done(&l1).await;
        a.0.abort();
        a.1.abort(); // original seed goes away
        let b = connect(&l2, &l1, PeerConfig::default());
        wait_done(&l2).await;
        let mut got = vec![0u8; data.len()];
        l2.disk.storage().read_at(0, &mut got).unwrap();
        assert_eq!(got, data);
        b.0.abort();
        b.1.abort();
    }

    #[tokio::test]
    async fn corrupt_seeder_is_dropped_after_repeated_hash_failures() {
        let data = payload(PIECE * 4);
        let tb = torrent_bytes(&data);
        let meta = Metainfo::parse(&tb).unwrap();
        let mut bad = data.clone();
        bad[PIECE + 100] ^= 0xff; // damage piece 1 only
        let st = MemStorage::new(bad.len() as u64);
        st.write_at(0, &bad).unwrap();
        let s = Torrent::new(&meta, st, pid(1));
        s.mark_have(&Bitfield::full(4));
        let l = leecher(&meta, 2);
        let cfg = PeerConfig { max_hash_failures: 3, ..PeerConfig::default() };
        let (leech_task, seed_task) = connect(&l, &s, cfg);
        let r = timeout(Duration::from_secs(10), leech_task).await.expect("session should end").unwrap();
        assert!(matches!(r, Err(PeerError::TooManyHashFailures)), "got {r:?}");
        let have = l.have_snapshot();
        assert!(!have.get(1), "corrupt piece must never be accepted");
        seed_task.abort();
    }

    #[tokio::test]
    async fn wrong_torrent_is_rejected() {
        let d1 = payload(PIECE * 2);
        let d2 = payload(PIECE * 3);
        let (t1, t2) = (torrent_bytes(&d1), torrent_bytes(&d2));
        let (m1, m2) = (Metainfo::parse(&t1).unwrap(), Metainfo::parse(&t2).unwrap());
        let (a, b) = (leecher(&m1, 1), leecher(&m2, 2));
        let (ha, hb) = connect(&a, &b, PeerConfig::default());
        let rb = timeout(Duration::from_secs(5), hb).await.unwrap().unwrap();
        assert!(matches!(rb, Err(PeerError::InfoHashMismatch)), "{rb:?}");
        ha.abort();
    }

    #[tokio::test]
    async fn connecting_to_ourselves_is_rejected() {
        let d = payload(PIECE * 2);
        let tb = torrent_bytes(&d);
        let m = Metainfo::parse(&tb).unwrap();
        let a = leecher(&m, 7);
        let (ha, hb) = connect(&a, &a, PeerConfig::default());
        let r = timeout(Duration::from_secs(5), hb).await.unwrap().unwrap();
        assert!(matches!(r, Err(PeerError::SelfConnection)), "{r:?}");
        ha.abort();
    }

    /// A scripted peer: completes the handshake, then runs `script` on the raw stream.
    async fn fake_peer<F, Fut>(t: &Arc<Torrent<MemStorage>>, cfg: PeerConfig, script: F) -> Result<(), PeerError>
    where
        F: FnOnce(tokio::io::DuplexStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (mine, mut theirs) = duplex(1 << 20);
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 68];
            theirs.read_exact(&mut buf).await.unwrap(); // our handshake
            let hs = Handshake { reserved: [0; 8], info_hash: buf[28..48].try_into().unwrap(), peer_id: [0xEE; 20] };
            theirs.write_all(&hs.encode()).await.unwrap();
            script(theirs).await;
        });
        let r = run_peer(t.clone(), mine, true, cfg).await;
        task.abort();
        r
    }

    /// Like `fake_peer`, but the script speaks the fast extension from a known address.
    async fn fast_peer<F, Fut>(t: &Arc<Torrent<MemStorage>>, script: F)
    where
        F: FnOnce(tokio::io::DuplexStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (mine, mut theirs) = duplex(1 << 20);
        let info_hash = t.info_hash;
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 68];
            theirs.read_exact(&mut buf).await.unwrap();
            let mut hs = Handshake::new(info_hash, [0xEE; 20]);
            hs.reserved[5] = 0;
            theirs.write_all(&hs.encode()).await.unwrap();
            script(theirs).await;
        });
        let remote = Some("80.4.4.200:1".parse().unwrap());
        let (t, cfg) = (t.clone(), fast_cfg());
        let session = tokio::spawn(async move { run_peer_with(t, mine, true, cfg, remote).await });
        task.await.unwrap();
        session.abort();
    }

    /// Read messages until `want` picks one.
    async fn until<R>(
        s: &mut tokio::io::DuplexStream,
        buf: &mut Vec<u8>,
        mut want: impl FnMut(&Message<'_>) -> Option<R>,
    ) -> R {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                while let Some((m, used)) = Message::decode(buf).unwrap() {
                    let found = want(&m);
                    buf.drain(..used);
                    if let Some(r) = found {
                        return r;
                    }
                }
                assert!(s.read_buf(buf).await.unwrap() > 0, "closed");
            }
        })
        .await
        .expect("the message never came")
    }

    #[tokio::test]
    async fn a_new_peer_may_fetch_its_allowed_pieces_while_choked_and_nothing_else() {
        let data = payload(PIECE * 40);
        let tb = torrent_bytes(&data);
        let meta = Metainfo::parse(&tb).unwrap();
        let s = seeder(&meta, &data, 1);
        let set = crate::wire::allowed_fast_set("80.4.4.200".parse().unwrap(), &meta.info_hash, 40, ALLOWED_FAST);
        fast_peer(&s, move |mut st| async move {
            let mut inb = Vec::new();
            // it is told the whole set
            let mut told = Vec::new();
            let want = set.len();
            until(&mut st, &mut inb, |m| {
                if let Message::AllowedFast(i) = m {
                    told.push(*i);
                }
                (told.len() == want).then_some(())
            })
            .await;
            assert_eq!(told, set);
            let other = (0..40).find(|i| !set.contains(i)).unwrap();
            let mut m = Vec::new();
            Message::Request { index: other, begin: 0, length: 16384 }.encode_into(&mut m);
            Message::Request { index: set[0], begin: 0, length: 16384 }.encode_into(&mut m);
            st.write_all(&m).await.unwrap();
            until(&mut st, &mut inb, |m| {
                matches!(m, Message::RejectRequest { index, .. } if *index == other).then_some(())
            })
            .await;
            until(&mut st, &mut inb, |m| matches!(m, Message::Piece { index, .. } if *index == set[0]).then_some(()))
                .await;
        })
        .await;
    }

    #[tokio::test]
    async fn we_fetch_allowed_pieces_while_choked_and_move_on_when_refused() {
        let data = payload(PIECE * 6);
        let tb = torrent_bytes(&data);
        let meta = Metainfo::parse(&tb).unwrap();
        let l = leecher(&meta, 2);
        fast_peer(&l, |mut st| async move {
            let mut inb = Vec::new();
            let mut m = Vec::new();
            Message::HaveAll.encode_into(&mut m);
            Message::AllowedFast(2).encode_into(&mut m);
            st.write_all(&m).await.unwrap();
            // asked for piece 2, and only for it, without ever being unchoked
            let begin = until(&mut st, &mut inb, |m| match m {
                Message::Request { index, begin, .. } => {
                    assert_eq!(*index, 2);
                    Some(*begin)
                }
                _ => None,
            })
            .await;
            let mut m = Vec::new();
            Message::RejectRequest { index: 2, begin, length: 16384 }.encode_into(&mut m);
            Message::AllowedFast(4).encode_into(&mut m);
            st.write_all(&m).await.unwrap();
            until(&mut st, &mut inb, |m| matches!(m, Message::Request { index: 4, .. }).then_some(())).await;
        })
        .await;
    }

    #[tokio::test]
    async fn silent_peer_times_out_and_pieces_are_returned_to_the_picker() {
        let data = payload(PIECE * 4);
        let tb = torrent_bytes(&data);
        let meta = Metainfo::parse(&tb).unwrap();
        let l = leecher(&meta, 1);
        let r = fake_peer(&l, fast_cfg(), |mut s| async move {
            let mut m = Vec::new();
            Message::Bitfield(&[0xf0]).encode_into(&mut m);
            Message::Unchoke.encode_into(&mut m);
            s.write_all(&m).await.unwrap();
            // read (and ignore) our requests, never answer
            let mut sink = [0u8; 4096];
            loop {
                if s.read(&mut sink).await.unwrap_or(0) == 0 {
                    break;
                }
            }
        })
        .await;
        assert!(matches!(r, Err(PeerError::Timeout(_))), "{r:?}");
        // all four pieces must be pickable again by another peer
        let mut p = l.picker.lock().unwrap();
        let full = Bitfield::full(4);
        let mut n = 0;
        while p.pick(&full).is_some() {
            n += 1;
        }
        assert_eq!(n, 4);
        drop(p);
        assert_eq!(l.disk.buffered_bytes(), 0);
    }

    #[tokio::test]
    async fn blocks_already_received_are_not_asked_for_again() {
        let data = payload(PIECE); // one piece of two blocks
        let tb = torrent_bytes(&data);
        let meta = Metainfo::parse(&tb).unwrap();
        let l = leecher(&meta, 2);
        fn greeting() -> Vec<u8> {
            let mut m = Vec::new();
            Message::Bitfield(&[0x80]).encode_into(&mut m);
            Message::Unchoke.encode_into(&mut m);
            m
        }
        // the first peer sends one block and is gone
        let block = data[..16384].to_vec();
        let _ = fake_peer(&l, fast_cfg(), |mut s| async move {
            let mut inb = Vec::new();
            s.write_all(&greeting()).await.unwrap();
            until(&mut s, &mut inb, |m| matches!(m, Message::Request { begin: 0, .. }).then_some(())).await;
            let mut m = Vec::new();
            Message::Piece { index: 0, begin: 0, block: &block }.encode_into(&mut m);
            s.write_all(&m).await.unwrap();
        })
        .await;
        assert_eq!(l.disk.buffered_bytes(), 16384, "what arrived is kept");

        let (block, t) = (data[16384..].to_vec(), l.clone());
        let _ = fake_peer(&l, fast_cfg(), |mut s| async move {
            let mut inb = Vec::new();
            s.write_all(&greeting()).await.unwrap();
            let first = until(&mut s, &mut inb, |m| match m {
                Message::Request { begin, .. } => Some(*begin),
                _ => None,
            })
            .await;
            assert_eq!(first, 16384, "only the missing block is asked for");
            let mut m = Vec::new();
            Message::Piece { index: 0, begin: 16384, block: &block }.encode_into(&mut m);
            s.write_all(&m).await.unwrap();
            wait_done(&t).await;
        })
        .await;
        assert_eq!(l.progress(), (1, 1));
        let mut got = vec![0u8; data.len()];
        l.disk.storage().read_at(0, &mut got).unwrap();
        assert_eq!(got, data);
    }

    #[tokio::test]
    async fn choking_in_the_middle_of_a_bad_piece_does_not_escape_the_blame() {
        let data = payload(PIECE); // one piece of two blocks
        let tb = torrent_bytes(&data);
        let meta = Metainfo::parse(&tb).unwrap();
        let l = leecher(&meta, 2);
        let mut bad = data.clone();
        bad[100] ^= 0xff;
        let cfg = PeerConfig { max_hash_failures: 3, ..fast_cfg() };
        let r = fake_peer(&l, cfg, |mut s| async move {
            let mut inb = Vec::new();
            let mut m = Vec::new();
            Message::Bitfield(&[0x80]).encode_into(&mut m);
            Message::Unchoke.encode_into(&mut m);
            s.write_all(&m).await.unwrap();
            for _ in 0..3 {
                until(&mut s, &mut inb, |m| matches!(m, Message::Request { begin: 0, .. }).then_some(())).await;
                let mut m = Vec::new();
                Message::Piece { index: 0, begin: 0, block: &bad[..16384] }.encode_into(&mut m);
                Message::Choke.encode_into(&mut m);
                Message::Unchoke.encode_into(&mut m);
                Message::Piece { index: 0, begin: 16384, block: &bad[16384..] }.encode_into(&mut m);
                s.write_all(&m).await.unwrap();
            }
            std::future::pending::<()>().await;
        });
        let r = timeout(Duration::from_secs(10), r).await.expect("the peer was never blamed");
        assert!(matches!(r, Err(PeerError::TooManyHashFailures)), "{r:?}");
    }

    #[test]
    fn the_request_queue_follows_the_peers_speed() {
        let cfg = PeerConfig::default();
        let mut now = Instant::now();
        let mut meter = RateMeter::new(now, cfg.pipeline);
        let mut depth = cfg.pipeline;
        // a block every `gap` microseconds, `count` times over
        let mut deliver = |gap: u64, count: usize| {
            for _ in 0..count {
                now += Duration::from_micros(gap);
                depth = meter.depth_after(now, BLOCK as usize, depth, &cfg);
            }
            depth
        };
        let burst = deliver(5_000, 40);
        assert!(burst > cfg.pipeline && burst <= cfg.pipeline + 40, "a burst adds no more than it delivered: {burst}");
        assert_eq!(deliver(15_625, 640), 192, "1 MiB/s for ten seconds: three seconds of it");
        assert_eq!(deliver(30_000_000, 1), 192, "a pause says nothing about the speed");
        assert_eq!(deliver(1_000_000, 10), MIN_QUEUE, "a slow peer is left with little to sit on");
        assert_eq!(deliver(100, 50_000), cfg.pipeline_max, "a fast one stops at the limit");
        let fixed = PeerConfig { pipeline: 8, pipeline_max: 8, ..PeerConfig::default() };
        assert_eq!(queue_for(1e9, &fixed), 8, "a fixed queue stays fixed");
    }

    #[tokio::test]
    async fn malformed_bitfield_is_a_protocol_error() {
        let data = payload(PIECE * 10);
        let tb = torrent_bytes(&data);
        let meta = Metainfo::parse(&tb).unwrap();
        let l = leecher(&meta, 1);
        // 10 pieces => 2 bytes, but send 1
        let r = fake_peer(&l, PeerConfig::default(), |mut s| async move {
            let mut m = Vec::new();
            Message::Bitfield(&[0xff]).encode_into(&mut m);
            s.write_all(&m).await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        })
        .await;
        assert!(matches!(r, Err(PeerError::Protocol(_))), "{r:?}");
        // spare bits set
        let r = fake_peer(&l, PeerConfig::default(), |mut s| async move {
            let mut m = Vec::new();
            Message::Bitfield(&[0xff, 0xff]).encode_into(&mut m);
            s.write_all(&m).await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        })
        .await;
        assert!(matches!(r, Err(PeerError::Protocol(_))), "{r:?}");
    }

    #[tokio::test]
    async fn abusive_requests_disconnect_but_unknown_pieces_do_not_panic() {
        let data = payload(PIECE * 3);
        let tb = torrent_bytes(&data);
        let meta = Metainfo::parse(&tb).unwrap();
        let s = seeder(&meta, &data, 1);
        let r = fake_peer(&s, PeerConfig::default(), |mut st| async move {
            let mut m = Vec::new();
            Message::Interested.encode_into(&mut m);
            Message::Request { index: 99, begin: 0, length: 16384 }.encode_into(&mut m);
            st.write_all(&m).await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        })
        .await;
        assert!(matches!(r, Err(PeerError::Protocol(_))), "{r:?}");
        let r = fake_peer(&s, PeerConfig::default(), |mut st| async move {
            let mut m = Vec::new();
            Message::Interested.encode_into(&mut m);
            Message::Request { index: 0, begin: 0, length: 10_000_000 }.encode_into(&mut m);
            st.write_all(&m).await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        })
        .await;
        assert!(matches!(r, Err(PeerError::Protocol(_))), "{r:?}");
    }
}
