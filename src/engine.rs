//! The `Engine`: owns many torrents, accepts inbound peers, dials outbound peers.
//!
//! ```no_run
//! # async fn demo() -> Result<(), rustorrent::engine::EngineError> {
//! use rustorrent::engine::{Engine, EngineConfig};
//! let engine = Engine::start(EngineConfig { listen: Some("0.0.0.0:6881".parse().unwrap()), ..Default::default() }).await?;
//! let bytes = std::fs::read("example.torrent").unwrap();
//! let torrent = engine.add_torrent(&bytes, "downloads").await?;
//! torrent.add_peer("203.0.113.7:6881".parse().unwrap());
//! torrent.wait_complete().await;
//! # Ok(()) }
//! ```
use crate::dht::{Announced, Dht, DhtConfig};
use crate::ext::{fetch_torrent_from, Fetched};
use crate::magnet::{self, Magnet};
use crate::metainfo::{self, Metainfo};
use crate::mse::{self, Encryption, Secured};
use crate::peer::{accept_peer_with, greet, read_handshake, run_greeted, Ended, PeerConfig, PeerError};
use crate::picker::{PieceState, Priority};
use crate::pool::{self, End, Pool, Standing};
use crate::seeding::{SeedPolicy, SeedProgress, StopReason};
use crate::storage::{FileStorage, Layout};
use crate::torrent::{flag, generate_peer_id, Limits, Torrent};
use crate::tracker::{AnnounceParams, Event, TrackerList};
use crate::upnp::{Gateway, Protocol, UpnpConfig, UpnpError};
use crate::utp::{UtpConfig, UtpSocket, UtpStream};
use crate::webseed;
use crate::wire::Handshake;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{mpsc, watch, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::timeout;

#[derive(Debug)]
pub enum EngineError {
    Metainfo(metainfo::Error),
    Io(io::Error),
    /// A torrent with the same info-hash is already loaded.
    Duplicate,
    NotFound,
    /// Unusable magnet link.
    Magnet(String),
    /// Could not obtain the torrent's metadata from the swarm.
    Metadata(String),
    /// A choice of files that cannot be applied.
    Selection(String),
}
impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::Metainfo(e) => write!(f, "bad torrent: {e}"),
            EngineError::Io(e) => write!(f, "i/o error: {e}"),
            EngineError::Duplicate => write!(f, "torrent already added"),
            EngineError::NotFound => write!(f, "no such torrent"),
            EngineError::Magnet(m) => write!(f, "bad magnet link: {m}"),
            EngineError::Metadata(m) => write!(f, "metadata unavailable: {m}"),
            EngineError::Selection(m) => write!(f, "file selection: {m}"),
        }
    }
}
impl std::error::Error for EngineError {}
impl From<io::Error> for EngineError {
    fn from(e: io::Error) -> Self {
        EngineError::Io(e)
    }
}
impl From<metainfo::Error> for EngineError {
    fn from(e: metainfo::Error) -> Self {
        EngineError::Metainfo(e)
    }
}

/// Which transports the engine uses to reach peers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UtpMode {
    /// TCP only.
    Off,
    /// Listen on both and dial TCP and uTP together: TCP gets a head start, uTP joins after a moment (or at once if
    /// TCP is refused), and whichever connects first is used. The default.
    #[default]
    Auto,
    /// No TCP at all: neither listening nor dialing. For networks that block TCP, and for testing. The listen
    /// address then names the UDP socket (port 0 = any, see [`Engine::utp_addr`]).
    Only,
}

/// How long TCP has to connect before a uTP attempt starts alongside it.
const UTP_HEAD_START: Duration = Duration::from_millis(750);
/// Peers being dialed at the same time for one torrent.
const MAX_DIALING: usize = 40;
/// How often a torrent looks for connections that are not worth their place, and how long one is given first.
const TURNOVER: Duration = Duration::from_secs(30);
const PROVE_WITHIN: Duration = Duration::from_secs(60);
/// Tracker tiers announced to side by side; any more take turns with the last.
const MAX_TIERS: usize = 16;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Address to accept inbound peers on. `None` = outbound connections only.
    pub listen: Option<SocketAddr>,
    /// Also listen on IPv6, on the same port, and run a second DHT node there (BEP 32). It mirrors an IPv4
    /// `listen` address: every interface for `0.0.0.0`, `::1` for `127.0.0.1`, nothing for any other. A machine
    /// without IPv6 is not an error.
    pub ipv6: bool,
    pub peer: PeerConfig,
    /// Connections kept for one torrent. Further addresses wait in line and are dialed as places free up.
    pub max_peers_per_torrent: usize,
    /// Total simultaneous peer connections across all torrents.
    pub max_connections: usize,
    /// Connections accepted from one address at a time, so that one host cannot take every slot.
    pub max_inbound_per_ip: usize,
    /// Download from the web servers a torrent lists (BEP 19).
    pub web_seeds: bool,
    /// Let those servers be on this machine or its link. Off by default, since the torrent chooses the URL.
    pub web_seeds_local: bool,
    /// Send/receive buffer for peer sockets. ~1 MiB measurably helps deep request windows.
    pub socket_buffer: u32,
    /// Threads used to hash-check existing data when a torrent is added.
    pub recheck_threads: usize,
    /// Record what we have at a graceful shutdown or removal (in `.<info hash>.resume` beside the files), and
    /// trust it on the next start instead of hashing everything, as long as no file has changed.
    pub fast_resume: bool,
    /// Make every outgoing connection through this SOCKS5 proxy. Whatever cannot go through it is switched off,
    /// so that nothing goes around: incoming connections, uTP, the DHT, UDP trackers, local discovery and UPnP.
    pub proxy: Option<crate::proxy::Proxy>,
    /// Announce torrents to the local network and dial whoever announces ours there (BEP 14). Off by default.
    pub lsd: Option<crate::lsd::LsdConfig>,
    /// Peers at these addresses are neither dialed nor accepted. Trackers, DHT nodes and web seeds are not
    /// covered.
    pub ip_filter: Option<Arc<crate::ipfilter::IpFilter>>,
    pub connect_timeout: Duration,
    /// How long before a peer is dialed again: after a connection that did some good, and after the first
    /// failure (three times as long after the second, up to 180 times).
    pub peer_retry: Duration,
    /// Port to tell trackers about. Default: the listen port (0 if not listening).
    /// Set it when a router forwards a different external port to you.
    pub announce_port: Option<u16>,
    /// Never announce more often than this, whatever a tracker asks for.
    pub tracker_min_interval: Duration,
    /// Wait after every tracker failed (doubles per failure up to `tracker_max_retry`).
    pub tracker_retry: Duration,
    pub tracker_max_retry: Duration,
    /// Per-tracker request timeout.
    pub tracker_timeout: Duration,
    /// Extra trusted certificates for HTTPS trackers (a private tracker's own CA). Certificates and
    /// host names are always verified, against the system's trusted roots plus these.
    pub tracker_tls: crate::tracker::TlsConfig,
    /// Peers requested per announce.
    pub tracker_num_want: u32,
    /// Run a DHT node (BEP 5). `None` = trackers and manual peers only.
    pub dht: Option<DhtConfig>,
    /// How often to refresh DHT peers and re-announce once peers were found.
    pub dht_interval: Duration,
    /// Retry delay while the DHT has produced nothing yet.
    pub dht_retry: Duration,
    /// Total download / upload speed limit in bytes per second across all torrents (`None` = unlimited).
    /// Changeable later with [`Engine::set_download_limit`] / [`Engine::set_upload_limit`].
    pub download_limit: Option<u64>,
    pub upload_limit: Option<u64>,
    /// Give up on a magnet link's metadata after this long.
    pub metadata_timeout: Duration,
    /// Peers asked for metadata at the same time.
    pub metadata_fetchers: usize,
    /// When a torrent that has completed stops seeding on its own. The default seeds until told otherwise;
    /// change one torrent with [`TorrentHandle::set_seed_policy`].
    pub seed_policy: SeedPolicy,
    /// How often the seeding rules are checked (and seeding/idle time measured).
    pub seed_check_interval: Duration,
    /// Whether to use uTP (BEP 29) besides TCP. Its UDP socket uses the listen port, and shares it with the DHT
    /// when both are bound to the same address.
    pub utp: UtpMode,
    pub utp_config: UtpConfig,
    /// Ask the router to forward our ports (UPnP) while the engine runs. Off unless set: it changes
    /// the router's settings. The mappings are removed by [`Engine::shutdown_graceful`].
    pub upnp: Option<UpnpConfig>,
    /// Protocol encryption (MSE/PE) on peer connections. See [`Encryption`].
    pub encryption: Encryption,
}
impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            listen: None,
            ipv6: true,
            peer: PeerConfig::default(),
            max_peers_per_torrent: 100,
            max_connections: 500,
            max_inbound_per_ip: 16,
            web_seeds: true,
            web_seeds_local: false,
            socket_buffer: 1 << 20,
            recheck_threads: 4,
            fast_resume: false,
            ip_filter: None,
            lsd: None,
            proxy: None,
            connect_timeout: Duration::from_secs(10),
            peer_retry: Duration::from_secs(10),
            announce_port: None,
            tracker_min_interval: Duration::from_secs(30),
            tracker_retry: Duration::from_secs(30),
            tracker_max_retry: Duration::from_secs(15 * 60),
            tracker_timeout: Duration::from_secs(15),
            tracker_tls: Default::default(),
            tracker_num_want: 200,
            dht: None,
            download_limit: None,
            upload_limit: None,
            dht_interval: Duration::from_secs(15 * 60),
            dht_retry: Duration::from_secs(20),
            metadata_timeout: Duration::from_secs(120),
            metadata_fetchers: 16,
            seed_policy: SeedPolicy::NONE,
            seed_check_interval: Duration::from_secs(1),
            utp: UtpMode::Auto,
            utp_config: UtpConfig::default(),
            upnp: None,
            encryption: Encryption::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Hash-checking existing files.
    Checking,
    Downloading,
    Seeding,
    Paused,
    /// Done: the seeding policy stopped it (see `TorrentStats::stop_reason`). `resume()` starts it again.
    Finished,
    /// See `TorrentStats::error`.
    Error,
}

#[derive(Debug, Clone)]
pub struct TorrentStats {
    pub name: String,
    pub state: State,
    pub pieces_have: usize,
    pub pieces_total: usize,
    pub bytes_done: u64,
    /// Size of what is being downloaded: the pieces of the wanted files (the whole torrent
    /// when every file is wanted).
    pub bytes_total: u64,
    /// Size of the whole torrent.
    pub torrent_size: u64,
    /// Payload bytes received / sent since this torrent was added.
    pub downloaded: u64,
    pub uploaded: u64,
    pub peers: usize,
    pub error: Option<String>,
    /// Outcome of the most recent tracker announce (`None` until one has been attempted).
    pub tracker: Option<TrackerStatus>,
    /// Peers returned by the most recent DHT lookup (0 if the DHT is off or the torrent is private).
    pub dht_peers: usize,
    /// Peers we currently let download from us.
    pub peers_unchoked: usize,
    /// Peers that unchoked us but stopped delivering (anti-snubbing).
    pub peers_snubbed: usize,
    /// Every missing piece is already being fetched, so the last ones are fetched from several peers at once.
    pub endgame: bool,
    /// Payload bytes received twice (endgame duplicates that lost the race).
    pub wasted: u64,
    /// Peers other peers told us about (PEX) and that we accepted for dialing.
    pub peers_from_pex: u64,
    /// Why the seeding policy stopped this torrent, if it did (the state is then `Finished`).
    pub stop_reason: Option<StopReason>,
    /// Time spent seeding since completion (only while running).
    pub seeding_time: Duration,
    /// Uploaded bytes over the torrent's size: how many times the whole torrent has been shared.
    pub share_ratio: f64,
    /// Recent transfer speeds in bytes per second (payload only).
    pub download_rate: u64,
    pub upload_rate: u64,
}

#[derive(Debug, Clone)]
pub struct TrackerStatus {
    /// The tracker that answered (or, on failure, the last one tried is not recorded).
    pub url: Option<String>,
    /// `None` = success.
    pub error: Option<String>,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub peers_returned: usize,
    pub announces: u32,
}

/// The state of the router's port forwarding.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PortMapping {
    /// Not asked for, or nothing to forward because we do not listen.
    #[default]
    Off,
    Searching,
    Mapped {
        /// The router's internet-side address, if it says.
        external_ip: Option<IpAddr>,
        ports: Vec<(Protocol, u16)>,
        /// The router would not give a lease, so these stay until removed: if the process is
        /// killed they are left behind.
        permanent: bool,
    },
    /// Why not; it is tried again later.
    Failed(String),
}

/// What to forward: the TCP listener, and the UDP sockets uTP and the DHT use.
fn forwarded_ports(inner: &Inner) -> Vec<(Protocol, u16)> {
    let mut ports = Vec::new();
    if inner.cfg.listen.is_none() {
        return ports;
    }
    if inner.cfg.utp != UtpMode::Only {
        ports.extend(inner.local_addr.map(|a| (Protocol::Tcp, a.port())));
    }
    // a router's port forwarding is for IPv4; IPv6 needs none
    let utp = inner.utp.as_ref().and_then(|u| u.local_addr().ok()).map(|a| a.port());
    let dht = inner.dht.as_ref().map(|d| d.local_addr().port());
    for port in [utp, dht].into_iter().flatten() {
        if !ports.contains(&(Protocol::Udp, port)) {
            ports.push((Protocol::Udp, port));
        }
    }
    ports
}

/// Forward `ports`, renewing until the engine shuts down, then remove what was added. Requests to
/// the router are never abandoned half way, so we always know what there is to remove.
async fn map_ports(inner: Arc<Inner>, cfg: UpnpConfig, ports: Vec<(Protocol, u16)>) {
    let mut down = inner.shutdown.subscribe();
    let mut gateway: Option<Gateway> = None;
    let mut added: Vec<(Protocol, u16)> = Vec::new();
    let mut lease = cfg.lease;
    while !*down.borrow() {
        if gateway.is_none() {
            let found = tokio::select! {
                r = Gateway::discover(&cfg) => r,
                _ = down.wait_for(|s| *s) => break,
            };
            match found {
                Ok(g) => gateway = Some(g),
                Err(e) => {
                    inner.port_mapping.send_replace(PortMapping::Failed(e.to_string()));
                }
            }
        }
        let mut wait = cfg.retry;
        if let Some(g) = &gateway {
            let mut failure = None;
            for &(protocol, port) in &ports {
                if *down.borrow() {
                    break;
                }
                let mut result = g.add(protocol, port, lease).await;
                // 725: only permanent leases are supported
                if matches!(result, Err(UpnpError::Refused(725, _))) {
                    lease = Duration::ZERO;
                    result = g.add(protocol, port, lease).await;
                }
                match result {
                    Ok(()) if added.contains(&(protocol, port)) => {}
                    Ok(()) => added.push((protocol, port)),
                    Err(e) => failure = Some(e),
                }
            }
            match failure {
                None if !*down.borrow() => {
                    let external_ip = g.external_ip().await.ok();
                    let permanent = lease.is_zero();
                    inner.port_mapping.send_replace(PortMapping::Mapped {
                        external_ip,
                        ports: added.clone(),
                        permanent,
                    });
                    wait = (cfg.lease / 2).max(Duration::from_millis(50));
                }
                Some(e) => {
                    // a router that stopped answering may have moved: look again next time
                    if !matches!(e, UpnpError::Refused(..)) && added.is_empty() {
                        gateway = None;
                    }
                    inner.port_mapping.send_replace(PortMapping::Failed(e.to_string()));
                }
                None => {}
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = down.wait_for(|s| *s) => {}
        }
    }
    if let Some(g) = gateway {
        for (protocol, port) in added {
            let _ = g.delete(protocol, port).await;
        }
    }
    inner.port_mapping.send_replace(PortMapping::Off);
}

/// Which files of a torrent to fetch, and in what order. File numbers are 0-based, in the order
/// [`TorrentHandle::files`] lists them. The default is every file, rarest pieces first.
#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    /// Download only these files; empty means all of them.
    pub only_files: Vec<usize>,
    /// Do not download these.
    pub skip_files: Vec<usize>,
    /// Fetch these before the other wanted files.
    pub first_files: Vec<usize>,
    /// Fetch pieces in index order instead of rarest first.
    pub sequential: bool,
}

impl AddOptions {
    fn priorities(&self, files: usize) -> Result<Vec<Priority>, EngineError> {
        let all = self.only_files.iter().chain(&self.skip_files).chain(&self.first_files);
        if let Some(&bad) = all.into_iter().find(|&&i| i >= files) {
            return Err(EngineError::Selection(format!("file {} does not exist; the torrent has {files}", bad + 1)));
        }
        let start = if self.only_files.is_empty() { Priority::Normal } else { Priority::Skip };
        let mut p = vec![start; files];
        self.only_files.iter().for_each(|&i| p[i] = Priority::Normal);
        self.first_files.iter().for_each(|&i| p[i] = Priority::High);
        self.skip_files.iter().for_each(|&i| p[i] = Priority::Skip);
        check_selection(&p)?;
        Ok(p)
    }
}

fn check_selection(p: &[Priority]) -> Result<(), EngineError> {
    if p.iter().all(|&p| p == Priority::Skip) {
        return Err(EngineError::Selection("that leaves no file to download".to_string()));
    }
    Ok(())
}

/// A piece is wanted as much as the most wanted file it holds any byte of.
fn piece_priorities(layout: &Layout, files: &[Priority]) -> Vec<Priority> {
    let mut pieces = vec![Priority::Skip; layout.num_pieces()];
    for (f, &p) in layout.files.iter().zip(files) {
        if f.length == 0 || f.pad {
            continue;
        }
        let first = (f.offset / layout.piece_length) as usize;
        let last = ((f.offset + f.length - 1) / layout.piece_length) as usize;
        pieces[first..=last].iter_mut().for_each(|x| *x = (*x).max(p));
    }
    pieces
}

/// One file of a torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    /// Relative to the download directory.
    pub path: PathBuf,
    pub size: u64,
    /// Bytes of this file held in verified pieces.
    pub done: u64,
    pub priority: Priority,
}

struct Entry {
    t: Arc<Torrent<FileStorage>>,
    /// One per file.
    priorities: Mutex<Vec<Priority>>,
    name: String,
    root: PathBuf,
    files: Vec<PathBuf>,
    bytes_total: u64,
    ready: watch::Sender<bool>,
    stop: watch::Sender<bool>,
    paused: AtomicBool,
    removed: AtomicBool,
    /// Seeding rules for this torrent; changed with `set_seed_policy`.
    policy: watch::Sender<SeedPolicy>,
    /// Set when the policy stopped the torrent.
    stopped: Mutex<Option<StopReason>>,
    /// Running time since completion, and since the last upload.
    seed_clock: Mutex<(Duration, Duration)>,
    peers: AtomicUsize,
    /// Every address heard of, and which to dial next.
    pool: Mutex<Pool>,
    /// Dials in progress.
    dialing: AtomicUsize,
    /// Wakes the dialer: a new address, or a place came free.
    dial_wake: Notify,
    /// Connected peers that are on uTP rather than TCP (for [`PeerInfo::utp`]).
    utp_peers: Mutex<HashSet<SocketAddr>>,
    /// Connected peers whose traffic is encrypted (for [`PeerInfo::encrypted`]).
    encrypted_peers: Mutex<HashSet<SocketAddr>>,
    error: Mutex<Option<String>>,
    /// What the tracker of each tier said last.
    tracker_status: Mutex<Vec<Option<TrackerStatus>>>,
    announces: std::sync::atomic::AtomicU32,
    /// BEP 27: private torrents never use the DHT.
    private: bool,
    dht_peers: AtomicUsize,
    rate_sample: Mutex<RateSample>,
}

struct RateSample {
    at: std::time::Instant,
    down: u64,
    up: u64,
    down_rate: u64,
    up_rate: u64,
}

impl Entry {
    /// Speeds over the last sampling window (at least half a second, so the number is steady).
    fn rates(&self) -> (u64, u64) {
        let mut s = self.rate_sample.lock().unwrap();
        let dt = s.at.elapsed();
        if dt >= Duration::from_millis(500) {
            let (d, u) = (self.t.downloaded.load(Ordering::Relaxed), self.t.uploaded.load(Ordering::Relaxed));
            s.down_rate = ((d - s.down) as f64 / dt.as_secs_f64()) as u64;
            s.up_rate = ((u - s.up) as f64 / dt.as_secs_f64()) as u64;
            s.at = std::time::Instant::now();
            s.down = d;
            s.up = u;
        }
        (s.down_rate, s.up_rate)
    }

    fn state(&self) -> State {
        if self.error.lock().unwrap().is_some() {
            State::Error
        } else if !*self.ready.borrow() {
            State::Checking
        } else if self.stopped.lock().unwrap().is_some() {
            State::Finished
        } else if self.paused.load(Ordering::Relaxed) || self.removed.load(Ordering::Relaxed) {
            State::Paused
        } else if *self.t.subscribe_done().borrow() {
            State::Seeding
        } else {
            State::Downloading
        }
    }
    fn accepting(&self) -> bool {
        !self.paused.load(Ordering::Relaxed) && !self.removed.load(Ordering::Relaxed)
    }
    /// Note addresses some source told us about, for the dialer.
    fn offer(&self, addrs: impl IntoIterator<Item = SocketAddr>) {
        let mut pool = self.pool.lock().unwrap();
        let mut new = false;
        for a in addrs {
            new |= pool.add(a);
        }
        drop(pool);
        if new {
            self.dial_wake.notify_one();
        }
    }
    /// A dial, or the connection it led to, is over.
    fn dialed(&self, addr: SocketAddr, end: End) {
        self.pool.lock().unwrap().report(addr, end, Instant::now());
        self.dial_wake.notify_one();
    }
}

/// One summary of what the trackers of every tier said last.
fn tracker_summary(tiers: &[Option<TrackerStatus>]) -> Option<TrackerStatus> {
    let said = || tiers.iter().flatten();
    // each status carries the announce count at its time, so the highest is the latest
    let announces = said().map(|s| s.announces).max()?;
    let answered = || said().filter(|s| s.url.is_some());
    let fullest = answered().max_by_key(|s| (s.seeders.unwrap_or(0) + s.leechers.unwrap_or(0), s.peers_returned));
    Some(match fullest {
        Some(best) => TrackerStatus {
            seeders: answered().filter_map(|s| s.seeders).max(),
            leechers: answered().filter_map(|s| s.leechers).max(),
            peers_returned: answered().map(|s| s.peers_returned).sum(),
            announces,
            ..best.clone()
        },
        None => TrackerStatus { announces, ..said().max_by_key(|s| s.announces)?.clone() },
    })
}

/// Counts a live peer connection and reports how it went, however the task ends.
struct Live {
    e: Arc<Entry>,
    addr: Option<SocketAddr>,
    end: End,
    /// Set when the connection is uTP: where the peer is, for the `utp_peers` list.
    utp: Option<SocketAddr>,
    /// The same, for `encrypted_peers`.
    encrypted: Option<SocketAddr>,
}
impl Live {
    fn new(e: &Arc<Entry>, addr: Option<SocketAddr>) -> Self {
        e.peers.fetch_add(1, Ordering::Relaxed);
        Live { e: e.clone(), addr, end: End::Dropped, utp: None, encrypted: None }
    }
    /// Note that this connection is uTP (if `remote` is known).
    fn with_transport(mut self, io: &Secured<PeerIo>, remote: Option<SocketAddr>) -> Self {
        if let (PeerIo::Utp(_), Some(a)) = (io.get_ref(), remote) {
            self.e.utp_peers.lock().unwrap().insert(a);
            self.utp = Some(a);
        }
        if let (true, Some(a)) = (io.is_encrypted(), remote) {
            self.e.encrypted_peers.lock().unwrap().insert(a);
            self.encrypted = Some(a);
        }
        self
    }
}
impl Drop for Live {
    fn drop(&mut self) {
        self.e.peers.fetch_sub(1, Ordering::Relaxed);
        if let Some(a) = self.utp {
            self.e.utp_peers.lock().unwrap().remove(&a);
        }
        if let Some(a) = self.encrypted {
            self.e.encrypted_peers.lock().unwrap().remove(&a);
        }
        match self.addr {
            Some(a) => self.e.dialed(a, self.end),
            None => self.e.dial_wake.notify_one(),
        }
    }
}
/// A dial in progress: counted while it lasts, and reported to the pool if it gets no further.
struct DialSlot {
    /// `None` once a [`Live`] has taken over.
    e: Option<Arc<Entry>>,
    addr: SocketAddr,
    end: End,
}
impl DialSlot {
    fn new(e: &Arc<Entry>, addr: SocketAddr) -> Self {
        e.dialing.fetch_add(1, Ordering::Relaxed);
        DialSlot { e: Some(e.clone()), addr, end: End::Dropped }
    }
    fn hand_over(&mut self) {
        if let Some(e) = self.e.take() {
            e.dialing.fetch_sub(1, Ordering::Relaxed);
        }
    }
}
impl Drop for DialSlot {
    fn drop(&mut self) {
        if let Some(e) = &self.e {
            e.dialing.fetch_sub(1, Ordering::Relaxed);
            e.dialed(self.addr, self.end);
        }
    }
}

struct Inner {
    cfg: EngineConfig,
    peer_id: [u8; 20],
    torrents: Mutex<HashMap<[u8; 20], Arc<Entry>>>,
    local_addr: Option<SocketAddr>,
    shutdown: watch::Sender<bool>,
    slots: Arc<Semaphore>,
    dht: Option<Dht>,
    /// Wakes the local-discovery loop when a torrent is added.
    lsd_kick: tokio::sync::Notify,
    /// The IPv6 node, with a routing table of its own.
    dht6: Option<Dht>,
    /// The IPv6 TCP listener's address, and the uTP socket beside it.
    local_addr6: Option<SocketAddr>,
    utp6: Option<UtpSocket>,
    /// Speed limits shared by every torrent.
    global: Limits,
    /// The uTP socket, when uTP is on and its UDP socket could be bound.
    utp: Option<UtpSocket>,
    /// How many tracker loops are still running (each may owe its tracker a `stopped` announce).
    tracker_loops: watch::Sender<usize>,
    port_mapping: watch::Sender<PortMapping>,
    /// Accepted connections per source address (see [`EngineConfig::max_inbound_per_ip`]).
    inbound: Mutex<HashMap<IpAddr, usize>>,
}

impl Inner {
    /// The uTP socket that can reach `addr`, if any: each speaks one address family.
    fn utp_for(&self, addr: SocketAddr) -> Option<&UtpSocket> {
        [&self.utp, &self.utp6]
            .into_iter()
            .flatten()
            .find(|u| u.local_addr().is_ok_and(|a| a.is_ipv4() == addr.is_ipv4()))
    }

    fn blocked(&self, ip: IpAddr) -> bool {
        self.cfg.ip_filter.as_ref().is_some_and(|f| f.blocks(ip))
    }

    fn dhts(&self) -> impl Iterator<Item = &Dht> {
        [&self.dht, &self.dht6].into_iter().flatten()
    }
}

/// Everything IPv6 (see [`EngineConfig::ipv6`]). Each part is optional: what cannot be bound is left out.
#[derive(Default)]
struct Ipv6Side {
    listener: Option<tokio::net::TcpListener>,
    local_addr: Option<SocketAddr>,
    utp: Option<UtpSocket>,
    dht: Option<Dht>,
}

impl Ipv6Side {
    async fn open(cfg: &EngineConfig, local_addr: Option<SocketAddr>, with_dht: bool) -> Self {
        let mirror = |ip: IpAddr| match ip {
            IpAddr::V4(v) if v.is_unspecified() => Some(IpAddr::V6(Ipv6Addr::UNSPECIFIED)),
            IpAddr::V4(v) if v == Ipv4Addr::LOCALHOST => Some(IpAddr::V6(Ipv6Addr::LOCALHOST)),
            _ => None,
        };
        let mut six = Ipv6Side::default();
        let (Some(listen), Some(local), true) = (cfg.listen, local_addr, cfg.ipv6) else { return six };
        let Some(ip) = mirror(listen.ip()) else { return six };
        let want = SocketAddr::new(ip, local.port());
        if cfg.utp != UtpMode::Only {
            six.listener = listen_v6_only(want, cfg.socket_buffer as usize).ok();
            six.local_addr = six.listener.as_ref().and_then(|l| l.local_addr().ok());
        }
        // the DHT shares the uTP socket when their ports agree, as on IPv4
        let dht_cfg = cfg.dht.as_ref().filter(|_| with_dht).and_then(|d| {
            let bind = SocketAddr::new(mirror(d.bind.ip())?, d.bind.port());
            Some(crate::dht::DhtConfig { bind, ..d.clone() })
        });
        let mut dht_feed = None;
        if cfg.utp != UtpMode::Off {
            six.utp = crate::utp::bind_udp_one_family(want, cfg.socket_buffer as usize).ok().map(|sock| {
                let sock = Arc::new(sock);
                let share = dht_cfg.as_ref().is_some_and(|d| d.bind == want);
                let feed = share.then(|| {
                    let (tx, rx) = mpsc::channel(1024);
                    dht_feed = Some((sock.clone(), rx));
                    tx
                });
                UtpSocket::new(sock, cfg.utp_config.clone(), feed)
            });
            if cfg.utp == UtpMode::Only {
                six.local_addr = six.utp.as_ref().and_then(|u| u.local_addr().ok());
            }
        }
        six.dht = match (dht_cfg, dht_feed) {
            (Some(d), Some((sock, rx))) => Dht::start_shared(d, sock, rx).ok(),
            (Some(d), None) => Dht::start(d).await.ok(),
            (None, _) => None,
        };
        six
    }
}

fn listen_v6_only(addr: SocketAddr, buffer: usize) -> io::Result<tokio::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    s.set_only_v6(true)?;
    #[cfg(unix)]
    s.set_reuse_address(true)?;
    if buffer > 0 {
        s.set_send_buffer_size(buffer).ok();
        s.set_recv_buffer_size(buffer).ok();
    }
    s.bind(&addr.into())?;
    s.listen(1024)?;
    s.set_nonblocking(true)?;
    tokio::net::TcpListener::from_std(s.into())
}

fn listen_tcp(addr: SocketAddr, buffer: u32) -> io::Result<TcpListener> {
    let sock = if addr.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
    sock.set_reuseaddr(true).ok();
    if buffer > 0 {
        sock.set_send_buffer_size(buffer).ok();
        sock.set_recv_buffer_size(buffer).ok();
    }
    sock.bind(addr)?;
    sock.listen(1024)
}

/// How many ports to try. Windows reserves UDP ports in blocks of about a hundred.
const PORT_TRIES: usize = 128;

/// Listen on TCP and, through `udp`, on the same port number. When the system picks the port (`addr` asks for 0),
/// a number that is not free for UDP is passed over; a port that was asked for is used either way.
fn listen_pair<U>(
    addr: SocketAddr,
    buffer: u32,
    mut udp: impl FnMut(SocketAddr) -> io::Result<Option<U>>,
) -> io::Result<(TcpListener, Option<U>)> {
    // held until we are done, so that the system does not offer the same port again
    let mut passed_over = Vec::new();
    loop {
        let listener = listen_tcp(addr, buffer)?;
        match udp(listener.local_addr()?) {
            Ok(u) => return Ok((listener, u)),
            Err(_) if addr.port() == 0 && passed_over.len() + 1 < PORT_TRIES => passed_over.push(listener),
            Err(_) => return Ok((listener, None)),
        }
    }
}

/// Counts a tracker loop while it lives, so [`Engine::shutdown_graceful`] can wait for the farewell announces.
struct TrackerLoopGuard(Arc<Inner>);
impl Drop for TrackerLoopGuard {
    fn drop(&mut self) {
        self.0.tracker_loops.send_modify(|n| *n -= 1);
    }
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

#[derive(Clone)]
pub struct TorrentHandle {
    entry: Arc<Entry>,
}

impl fmt::Debug for TorrentHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let h: String = self.entry.t.info_hash.iter().map(|b| format!("{b:02x}")).collect();
        f.debug_struct("TorrentHandle").field("name", &self.entry.name).field("info_hash", &h).finish()
    }
}

impl Engine {
    /// Create an engine and, if `cfg.listen` is set, start accepting inbound peers.
    pub async fn start(mut cfg: EngineConfig) -> Result<Engine, EngineError> {
        if cfg.proxy.is_some() {
            if cfg.utp == UtpMode::Only {
                let why = "uTP cannot go through a SOCKS5 proxy";
                return Err(EngineError::Io(io::Error::new(io::ErrorKind::InvalidInput, why)));
            }
            (cfg.listen, cfg.utp, cfg.ipv6) = (None, UtpMode::Off, false);
            (cfg.dht, cfg.lsd, cfg.upnp) = (None, None, None);
        }
        cfg.tracker_tls.proxy = cfg.proxy.clone();
        let (listener, mut udp) = match cfg.listen.filter(|_| cfg.utp != UtpMode::Only) {
            Some(addr) => {
                let udp = |at| match cfg.utp {
                    UtpMode::Off => Ok(None),
                    _ => crate::utp::bind_udp(at, cfg.socket_buffer as usize).map(Some),
                };
                let (l, u) = listen_pair(addr, cfg.socket_buffer, udp)?;
                (Some(l), u)
            }
            None => (None, None),
        };
        let local_addr = listener.as_ref().and_then(|l| l.local_addr().ok());
        // uTP lives on a UDP socket with the TCP listen port's number, which is where peers look for it. The DHT
        // uses UDP too, and by default the same port: then one socket serves both and the uTP reader hands the
        // DHT its datagrams (a DHT packet is bencode and starts with `d`, a uTP packet with 0x01..0x41).
        let mut dht_feed = None;
        let utp = if cfg.utp == UtpMode::Off {
            None
        } else {
            let want = match (cfg.listen, local_addr) {
                (Some(l), Some(a)) => SocketAddr::new(l.ip(), a.port()),
                (Some(l), None) => l, // no TCP socket: the listen address is the UDP address
                _ => SocketAddr::from(([0, 0, 0, 0], 0)),
            };
            // a busy port only costs us uTP
            udp.take().or_else(|| crate::utp::bind_udp(want, cfg.socket_buffer as usize).ok()).map(|sock| {
                let sock = Arc::new(sock);
                let share = cfg.dht.as_ref().is_some_and(|d| d.bind == want);
                let feed = share.then(|| {
                    let (tx, rx) = mpsc::channel(1024);
                    dht_feed = Some((sock.clone(), rx));
                    tx
                });
                UtpSocket::new(sock, cfg.utp_config.clone(), feed)
            })
        };
        // with no TCP socket, the UDP socket is where we listen (announce its port to trackers, and so on)
        let local_addr =
            local_addr.or_else(|| utp.as_ref().filter(|_| cfg.listen.is_some()).and_then(|u| u.local_addr().ok()));
        let dht_err = |e: crate::dht::DhtError| EngineError::Io(io::Error::other(e.to_string()));
        let dht = match (cfg.dht.clone(), dht_feed) {
            (Some(d), Some((sock, rx))) => Some(Dht::start_shared(d, sock, rx).map_err(dht_err)?),
            (Some(d), None) => Some(Dht::start(d).await.map_err(dht_err)?),
            (None, _) => None,
        };
        let six = Ipv6Side::open(&cfg, local_addr, dht.is_some()).await;
        let global = Limits::new(cfg.download_limit, cfg.upload_limit);
        let inner = Arc::new(Inner {
            slots: Arc::new(Semaphore::new(cfg.max_connections.max(1))),
            cfg,
            peer_id: generate_peer_id(),
            torrents: Mutex::new(HashMap::new()),
            local_addr,
            shutdown: watch::channel(false).0,
            dht,
            lsd_kick: tokio::sync::Notify::new(),
            dht6: six.dht,
            local_addr6: six.local_addr,
            utp6: six.utp,
            global,
            utp,
            tracker_loops: watch::channel(0).0,
            port_mapping: watch::channel(PortMapping::Off).0,
            inbound: Mutex::new(HashMap::new()),
        });
        if let Some(upnp) = inner.cfg.upnp.clone() {
            let ports = forwarded_ports(&inner);
            if !ports.is_empty() {
                inner.port_mapping.send_replace(PortMapping::Searching);
                // counted with the tracker loops, so a graceful shutdown waits for the removal
                inner.tracker_loops.send_modify(|n| *n += 1);
                let guard = TrackerLoopGuard(inner.clone());
                let inner = inner.clone();
                tokio::spawn(async move {
                    let _guard = guard;
                    map_ports(inner, upnp, ports).await;
                });
            }
        }
        if let Some(lsd) = inner.cfg.lsd.clone() {
            // a busy port only costs us local discovery
            if let Ok(sock) = crate::lsd::open(&lsd) {
                tokio::spawn(lsd_loop(inner.clone(), lsd, sock));
            }
        }
        for l in [listener, six.listener].into_iter().flatten() {
            tokio::spawn(accept_loop(inner.clone(), l));
        }
        if inner.cfg.listen.is_some() {
            for (v6, on) in [(false, inner.utp.is_some()), (true, inner.utp6.is_some())] {
                if on {
                    tokio::spawn(utp_accept_loop(inner.clone(), v6));
                }
            }
        }
        Ok(Engine { inner })
    }

    /// Where port forwarding stands (see [`EngineConfig::upnp`]).
    pub fn port_mapping(&self) -> PortMapping {
        self.inner.port_mapping.borrow().clone()
    }

    pub fn listen_addr(&self) -> Option<SocketAddr> {
        self.inner.local_addr
    }
    /// Where uTP is listening (UDP), or `None` when uTP is off or its socket could not be bound.
    pub fn utp_addr(&self) -> Option<SocketAddr> {
        self.inner.utp.as_ref().and_then(|u| u.local_addr().ok())
    }
    /// uTP connections currently open (including ones lingering after they ended).
    pub fn utp_connections(&self) -> usize {
        [&self.inner.utp, &self.inner.utp6].into_iter().flatten().map(UtpSocket::connections).sum()
    }
    pub fn peer_id(&self) -> [u8; 20] {
        self.inner.peer_id
    }
    /// Change the total download speed limit (bytes/second, `None` = unlimited) for all torrents.
    /// Limits below 1 KiB/s are raised to 1 KiB/s.
    pub fn set_download_limit(&self, bytes_per_sec: Option<u64>) {
        self.inner.global.down.set_rate(bytes_per_sec);
    }
    pub fn set_upload_limit(&self, bytes_per_sec: Option<u64>) {
        self.inner.global.up.set_rate(bytes_per_sec);
    }
    pub fn download_limit(&self) -> Option<u64> {
        self.inner.global.down.rate()
    }
    pub fn upload_limit(&self) -> Option<u64> {
        self.inner.global.up.rate()
    }
    /// The DHT node, if enabled.
    pub fn dht(&self) -> Option<&Dht> {
        self.inner.dht.as_ref()
    }
    /// The IPv6 DHT node (BEP 32).
    pub fn dht6(&self) -> Option<&Dht> {
        self.inner.dht6.as_ref()
    }
    /// Where IPv6 peers can reach us, when [`EngineConfig::ipv6`] could be honoured.
    pub fn listen_addr6(&self) -> Option<SocketAddr> {
        self.inner.local_addr6
    }

    /// Load a torrent. Existing files in `dir` are hash-checked in the background (state `Checking`),
    /// so a half-finished download resumes where it left off.
    pub async fn add_torrent(&self, bytes: &[u8], dir: impl AsRef<Path>) -> Result<TorrentHandle, EngineError> {
        self.add_torrent_with(bytes, dir, AddOptions::default()).await
    }

    /// [`add_torrent`](Self::add_torrent), choosing files and order from the start, so that
    /// nothing is created or requested for a file that is not wanted.
    pub async fn add_torrent_with(
        &self,
        bytes: &[u8],
        dir: impl AsRef<Path>,
        options: AddOptions,
    ) -> Result<TorrentHandle, EngineError> {
        let meta = Metainfo::parse(bytes)?;
        let hash = meta.info_hash;
        if self.inner.torrents.lock().unwrap().contains_key(&hash) {
            return Err(EngineError::Duplicate);
        }
        let layout = Layout::from_metainfo(&meta);
        let files: Vec<PathBuf> = layout.files.iter().map(|f| f.path.clone()).collect();
        let root = dir.as_ref().to_path_buf();
        let priorities = options.priorities(files.len())?;
        let pieces = piece_priorities(&layout, &priorities);
        let side: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        let storage = FileStorage::with_max_open(&root, layout, 64).with_part_file(root.join(format!(".{side}.parts")));
        for (i, &p) in priorities.iter().enumerate() {
            storage.set_skipped(i, p == Priority::Skip);
        }
        let t = Torrent::new(&meta, storage, self.inner.peer_id);
        t.set_global_limits(self.inner.global.clone());
        t.picker.lock().unwrap().set_sequential(options.sequential);
        t.set_piece_priorities(&pieces);
        let tiers = TrackerList::new(
            meta.announce.as_deref(),
            &meta.announce_list,
            u64::from_le_bytes(self.inner.peer_id[8..16].try_into().unwrap()) ^ u64::from(hash[0]),
        )
        // BEP 27: a private torrent talks to one tracker at a time, and moves on only when that one fails
        .split(if meta.private { 1 } else { MAX_TIERS });
        let entry = Arc::new(Entry {
            t,
            priorities: Mutex::new(priorities),
            name: meta.name.clone(),
            root,
            files,
            bytes_total: meta.total_length,
            ready: watch::channel(false).0,
            stop: watch::channel(false).0,
            paused: AtomicBool::new(false),
            removed: AtomicBool::new(false),
            policy: watch::channel(self.inner.cfg.seed_policy).0,
            stopped: Mutex::new(None),
            seed_clock: Mutex::new((Duration::ZERO, Duration::ZERO)),
            peers: AtomicUsize::new(0),
            pool: Mutex::new(Pool::new(self.inner.cfg.peer_retry)),
            dialing: AtomicUsize::new(0),
            dial_wake: Notify::new(),
            utp_peers: Mutex::new(HashSet::new()),
            encrypted_peers: Mutex::new(HashSet::new()),
            error: Mutex::new(None),
            tracker_status: Mutex::new(vec![None; tiers.len()]),
            announces: std::sync::atomic::AtomicU32::new(0),
            private: meta.private,
            dht_peers: AtomicUsize::new(0),
            rate_sample: Mutex::new(RateSample {
                at: std::time::Instant::now(),
                down: 0,
                up: 0,
                down_rate: 0,
                up_rate: 0,
            }),
        });
        {
            let mut map = self.inner.torrents.lock().unwrap();
            if map.contains_key(&hash) {
                return Err(EngineError::Duplicate);
            }
            map.insert(hash, entry.clone());
        }
        tokio::spawn(initialise(entry.clone(), self.inner.cfg.recheck_threads, self.inner.cfg.fast_resume));
        for (tier, list) in tiers.into_iter().enumerate() {
            self.inner.tracker_loops.send_modify(|n| *n += 1);
            let guard = TrackerLoopGuard(self.inner.clone());
            let (inner, e) = (self.inner.clone(), entry.clone());
            tokio::spawn(async move {
                let _guard = guard;
                tracker_loop(inner, e, tier, list).await;
            });
        }
        tokio::spawn(dial_loop(self.inner.clone(), entry.clone()));
        tokio::spawn(seed_loop(self.inner.clone(), entry.clone()));
        self.inner.lsd_kick.notify_one();
        for dht in self.inner.dhts() {
            tokio::spawn(dht_loop(self.inner.clone(), entry.clone(), dht.clone()));
        }
        if self.inner.cfg.web_seeds {
            for url in &meta.web_seeds {
                let settings = webseed::Settings {
                    url: url.clone(),
                    multi_file: meta.multi_file,
                    allow_local: self.inner.cfg.web_seeds_local,
                    tls: self.inner.cfg.tracker_tls.clone(),
                };
                // two connections a server, so one slow request does not leave the line idle
                for _ in 0..2 {
                    tokio::spawn(web_seed_loop(self.inner.clone(), entry.clone(), settings.clone()));
                }
            }
        }
        if !meta.private && self.inner.cfg.peer.pex {
            tokio::spawn(pex_loop(self.inner.clone(), entry.clone()));
        }
        Ok(TorrentHandle { entry })
    }

    /// Add a torrent from a magnet link. Finds peers (the link's `tr`/`x.pe` entries and the DHT),
    /// downloads and verifies the torrent metadata from them, then starts the download.
    /// Resolves once the metadata is in (or fails after `metadata_timeout`).
    pub async fn add_magnet(&self, uri: &str, dir: impl AsRef<Path>) -> Result<TorrentHandle, EngineError> {
        self.add_magnet_with(uri, dir, AddOptions::default()).await
    }

    /// [`add_magnet`](Self::add_magnet) with a choice of files and order. File numbers can only
    /// be checked once the metadata has arrived.
    pub async fn add_magnet_with(
        &self,
        uri: &str,
        dir: impl AsRef<Path>,
        options: AddOptions,
    ) -> Result<TorrentHandle, EngineError> {
        let m = magnet::parse(uri).map_err(|e| EngineError::Magnet(e.to_string()))?;
        if self.inner.torrents.lock().unwrap().contains_key(&m.info_hash) {
            return Err(EngineError::Duplicate);
        }
        let (got, peers) = discover_metadata(&self.inner, &m).await?;
        let h = self
            .add_torrent_with(&magnet::assemble(&got.info, &m.trackers, &m.web_seeds, &got.layers), dir, options)
            .await?;
        h.entry.offer(peers);
        Ok(h)
    }

    pub async fn add_torrent_file(
        &self,
        path: impl AsRef<Path>,
        dir: impl AsRef<Path>,
    ) -> Result<TorrentHandle, EngineError> {
        let p = path.as_ref().to_path_buf();
        let bytes = tokio::task::spawn_blocking(move || std::fs::read(p))
            .await
            .map_err(|_| io::Error::other("read task failed"))??;
        self.add_torrent(&bytes, dir).await
    }

    pub fn get(&self, info_hash: &[u8; 20]) -> Option<TorrentHandle> {
        let e = self.inner.torrents.lock().unwrap().get(info_hash)?.clone();
        Some(TorrentHandle { entry: e })
    }
    pub fn torrents(&self) -> Vec<TorrentHandle> {
        let v: Vec<_> = self.inner.torrents.lock().unwrap().values().cloned().collect();
        v.into_iter().map(|entry| TorrentHandle { entry }).collect()
    }

    /// Stop a torrent and forget it. With `delete_files`, also delete exactly the files that
    /// belong to it (and any directories that become empty) - nothing else in the folder is touched.
    pub async fn remove_torrent(&self, info_hash: &[u8; 20], delete_files: bool) -> Result<(), EngineError> {
        let entry = self.inner.torrents.lock().unwrap().remove(info_hash).ok_or(EngineError::NotFound)?;
        entry.removed.store(true, Ordering::SeqCst);
        entry.stop.send_replace(true);
        if delete_files {
            tokio::task::spawn_blocking(move || {
                entry.t.disk.close(); // wait out any write in flight so nothing re-creates a file
                entry.t.disk.storage().delete_part_file();
                delete_torrent_files(&entry.root, &entry.files)
            })
            .await
            .map_err(|_| io::Error::other("delete task failed"))??;
        } else if self.inner.cfg.fast_resume {
            let _ = tokio::task::spawn_blocking(move || save_resume(&entry)).await;
        }
        Ok(())
    }

    /// Stop accepting and drop every connection. Torrents stay loaded but idle.
    pub fn shutdown(&self) {
        self.inner.shutdown.send_replace(true);
        for d in self.inner.dhts() {
            d.shutdown();
        }
        for u in [&self.inner.utp, &self.inner.utp6].into_iter().flatten() {
            u.shutdown();
        }
        for e in self.inner.torrents.lock().unwrap().values() {
            e.stop.send_replace(true);
        }
    }

    /// [`shutdown`](Engine::shutdown), then wait (at most `grace`) until every tracker has been told we are
    /// leaving. `shutdown` alone returns at once, and a process that exits right after it never sends the
    /// farewell `stopped` announce, so trackers keep listing us until their timeout. Returns `true` if every
    /// announce finished (or none was owed) within `grace`. Each announce is itself limited to 3 seconds.
    pub async fn shutdown_graceful(&self, grace: Duration) -> bool {
        self.shutdown();
        let mut rx = self.inner.tracker_loops.subscribe();
        let all_told = tokio::time::timeout(grace, rx.wait_for(|n| *n == 0)).await.is_ok();
        if self.inner.cfg.fast_resume {
            let entries: Vec<_> = self.inner.torrents.lock().unwrap().values().cloned().collect();
            let _ = tokio::task::spawn_blocking(move || entries.iter().for_each(|e| save_resume(e))).await;
        }
        all_told
    }
}

impl TorrentHandle {
    pub fn info_hash(&self) -> [u8; 20] {
        self.entry.t.info_hash
    }
    pub fn name(&self) -> &str {
        &self.entry.name
    }

    pub fn stats(&self) -> TorrentStats {
        let e = &self.entry;
        let (have, total) = e.t.progress();
        let (bytes_done, wanted) = if have == total { (e.bytes_total, e.bytes_total) } else { wanted_bytes(e) };
        let (download_rate, upload_rate) = e.rates();
        TorrentStats {
            name: e.name.clone(),
            state: e.state(),
            pieces_have: have,
            pieces_total: total,
            bytes_done,
            bytes_total: wanted,
            torrent_size: e.bytes_total,
            downloaded: e.t.downloaded.load(Ordering::Relaxed),
            uploaded: e.t.uploaded.load(Ordering::Relaxed),
            peers: e.peers.load(Ordering::Relaxed),
            error: e.error.lock().unwrap().clone(),
            tracker: tracker_summary(&e.tracker_status.lock().unwrap()),
            dht_peers: e.dht_peers.load(Ordering::Relaxed),
            peers_unchoked: e.t.choker.unchoked_count(),
            peers_snubbed: e.t.choker.snubbed_count(),
            endgame: e.t.picker.lock().unwrap().all_requested(),
            wasted: e.t.wasted.load(Ordering::Relaxed),
            peers_from_pex: e.t.pex_found.load(Ordering::Relaxed),
            stop_reason: *e.stopped.lock().unwrap(),
            seeding_time: e.seed_clock.lock().unwrap().0,
            share_ratio: if wanted == 0 { 0.0 } else { e.t.uploaded.load(Ordering::Relaxed) as f64 / wanted as f64 },
            download_rate,
            upload_rate,
        }
    }

    /// Every file of the torrent, with its priority and how much of it is here.
    pub fn files(&self) -> Vec<FileInfo> {
        let e = &self.entry;
        let layout = e.t.disk.layout();
        let have = e.t.have_snapshot();
        let priorities = e.priorities.lock().unwrap().clone();
        layout
            .files
            .iter()
            .zip(priorities)
            .map(|(f, priority)| {
                let mut done = 0;
                if f.length > 0 {
                    let end = f.offset + f.length;
                    let first = (f.offset / layout.piece_length) as usize;
                    let last = ((end - 1) / layout.piece_length) as usize;
                    for i in (first..=last).filter(|&i| have.get(i)) {
                        let start = layout.piece_offset(i);
                        done += end.min(start + layout.piece_len(i)) - f.offset.max(start);
                    }
                }
                FileInfo { path: f.path.clone(), size: f.length, done, priority }
            })
            .collect()
    }

    /// Change which files are wanted, one priority per file. Takes effect at once: a torrent that
    /// was complete goes back to downloading if more is now wanted. At least one file must stay wanted.
    pub fn set_file_priorities(&self, priorities: &[Priority]) -> Result<(), EngineError> {
        let e = &self.entry;
        let layout = e.t.disk.layout();
        if priorities.len() != layout.files.len() {
            return Err(EngineError::Selection(format!(
                "{} priorities given for {} files",
                priorities.len(),
                layout.files.len()
            )));
        }
        check_selection(priorities)?;
        let mut current = e.priorities.lock().unwrap();
        let storage = e.t.disk.storage();
        for (i, (&new, &old)) in priorities.iter().zip(current.iter()).enumerate() {
            storage.set_skipped(i, new == Priority::Skip);
            // a file wanted only now was not preallocated (nor, if empty, created)
            if old == Priority::Skip && new != Priority::Skip {
                if *e.ready.borrow() {
                    storage.preallocate(i)?;
                }
                storage.restore(i)?;
            }
        }
        current.copy_from_slice(priorities);
        e.t.set_piece_priorities(&piece_priorities(layout, priorities));
        // with more wanted there may be seeds to go back to
        e.dial_wake.notify_one();
        Ok(())
    }

    /// Fetch pieces in index order (`true`) or rarest first (`false`).
    pub fn set_sequential(&self, on: bool) {
        self.entry.t.picker.lock().unwrap().set_sequential(on);
    }
    pub fn sequential(&self) -> bool {
        self.entry.t.picker.lock().unwrap().sequential()
    }

    /// Each piece as ours, being fetched, or missing (for a piece map).
    pub fn piece_states(&self) -> Vec<crate::picker::PieceState> {
        self.entry.t.picker.lock().unwrap().states()
    }
    /// How well the connected peers cover the torrent, including "distributed copies".
    pub fn availability(&self) -> crate::picker::Availability {
        self.entry.t.picker.lock().unwrap().swarm_availability()
    }

    /// Resolves once every wanted piece is verified (immediately if already complete).
    /// It never resolves if the torrent is in the `Error` state: check `stats()` and use a timeout.
    pub async fn wait_complete(&self) {
        // wait for initialisation first, so `stats()` is consistent (not `Checking`) when we return
        let _ = self.entry.ready.subscribe().wait_for(|r| *r).await;
        let mut rx = self.entry.t.subscribe_done();
        let _ = rx.wait_for(|d| *d).await;
    }

    /// Dial a peer. It goes ahead of addresses found some other way; while the torrent is paused or full it
    /// waits its turn. No-op if already connected or being dialed.
    pub fn add_peer(&self, addr: SocketAddr) {
        self.entry.pool.lock().unwrap().add_now(addr);
        self.entry.dial_wake.notify_one();
    }

    /// Cap on every single peer of this torrent, now and for peers that connect later (on top of the
    /// torrent's and the engine's limits; it replaces `PeerConfig::peer_download_limit` here).
    /// `None` = no per-peer cap. Limits set on one peer with [`TorrentHandle::set_peer_limits`] are overwritten.
    pub fn set_peer_download_limit(&self, bytes_per_sec: Option<u64>) {
        self.entry.t.set_all_peer_limits(Some(bytes_per_sec), None);
    }
    pub fn set_peer_upload_limit(&self, bytes_per_sec: Option<u64>) {
        self.entry.t.set_all_peer_limits(None, Some(bytes_per_sec));
    }
    /// The connected peers and the speed limit each one is under (its own, not the torrent's or the engine's).
    pub fn peer_limits(&self) -> Vec<PeerLimit> {
        let mut v: Vec<PeerLimit> = self
            .entry
            .t
            .peer_slots
            .lock()
            .unwrap()
            .iter()
            .map(|(id, s)| PeerLimit {
                id: *id,
                addr: s.addr,
                download_limit: s.limits.down.rate(),
                upload_limit: s.limits.up.rate(),
            })
            .collect();
        v.sort_by_key(|p| p.id);
        v
    }
    /// Everything known about each connected peer, oldest connection first.
    ///
    /// Rates are measured over the time since the previous call (at least a second apart; closer calls
    /// repeat the last figure), so poll it about once a second. The first call averages over the connection.
    pub fn peers(&self) -> Vec<PeerInfo> {
        let total = self.entry.t.disk.num_pieces();
        let mut v: Vec<PeerInfo> = self
            .entry
            .t
            .peer_slots
            .lock()
            .unwrap()
            .iter()
            .map(|(id, s)| {
                let l = &s.live;
                let f = l.flags.load(Ordering::Relaxed);
                let (down_rate, up_rate) = l.rates();
                let pieces = l.pieces.load(Ordering::Relaxed).min(total);
                PeerInfo {
                    id: *id,
                    addr: s.addr,
                    peer_id: l.peer_id,
                    client: client_name(&l.peer_id),
                    incoming: l.incoming,
                    utp: s.addr.is_some_and(|a| self.entry.utp_peers.lock().unwrap().contains(&a)),
                    encrypted: s.addr.is_some_and(|a| self.entry.encrypted_peers.lock().unwrap().contains(&a)),
                    connected_for: l.since.elapsed(),
                    downloaded: l.stats.down.load(Ordering::Relaxed),
                    uploaded: l.stats.up.load(Ordering::Relaxed),
                    download_rate: down_rate,
                    upload_rate: up_rate,
                    we_choke: f & flag::WE_CHOKE != 0,
                    they_choke: f & flag::THEY_CHOKE != 0,
                    we_interested: f & flag::WE_INTERESTED != 0,
                    they_interested: f & flag::THEY_INTERESTED != 0,
                    snubbed: f & flag::SNUBBED != 0,
                    pieces,
                    progress: if total == 0 { 0.0 } else { pieces as f64 / total as f64 },
                    requests_in_flight: l.inflight.load(Ordering::Relaxed),
                    requests_queued: l.queued.load(Ordering::Relaxed),
                    download_limit: s.limits.down.rate(),
                    upload_limit: s.limits.up.rate(),
                }
            })
            .collect();
        v.sort_by_key(|p| p.id);
        v
    }

    /// Limit a single connected peer (by the `id` from [`TorrentHandle::peer_limits`]); `None` = no cap.
    /// Returns `false` when that peer has disconnected.
    pub fn set_peer_limits(&self, id: u64, download: Option<u64>, upload: Option<u64>) -> bool {
        self.entry.t.set_peer_limits(id, download, upload)
    }

    /// Speed limit for this torrent alone (on top of the engine-wide limit). `None` = unlimited.
    pub fn set_download_limit(&self, bytes_per_sec: Option<u64>) {
        self.entry.t.limits.down.set_rate(bytes_per_sec);
    }
    pub fn set_upload_limit(&self, bytes_per_sec: Option<u64>) {
        self.entry.t.limits.up.set_rate(bytes_per_sec);
    }
    pub fn download_limit(&self) -> Option<u64> {
        self.entry.t.limits.down.rate()
    }
    pub fn upload_limit(&self) -> Option<u64> {
        self.entry.t.limits.up.rate()
    }

    /// Drop all connections and stop accepting peers until `resume`.
    /// When this torrent stops seeding by itself once complete (see [`SeedPolicy`]). Takes effect at the next check.
    pub fn set_seed_policy(&self, policy: SeedPolicy) {
        self.entry.policy.send_replace(policy);
    }
    pub fn seed_policy(&self) -> SeedPolicy {
        *self.entry.policy.borrow()
    }

    pub fn pause(&self) {
        self.entry.paused.store(true, Ordering::SeqCst);
        self.entry.stop.send_replace(true);
    }
    /// Resume, and dial every known address again, whatever happened to it before.
    ///
    /// A torrent the seeding policy stopped starts a fresh seeding period; if the policy still holds (the
    /// ratio is already reached, say) it stops again at the next check, so change the policy first.
    pub fn resume(&self) {
        *self.entry.stopped.lock().unwrap() = None;
        *self.entry.seed_clock.lock().unwrap() = (Duration::ZERO, Duration::ZERO);
        self.entry.paused.store(false, Ordering::SeqCst);
        self.entry.stop.send_replace(false);
        self.entry.pool.lock().unwrap().forgive();
        self.entry.dial_wake.notify_one();
    }
}

// ------------------------------------------------------------------ internals

/// (held, total) bytes of the pieces that are wanted.
fn wanted_bytes(e: &Entry) -> (u64, u64) {
    let layout = e.t.disk.layout();
    let picker = e.t.picker.lock().unwrap();
    let states = picker.states();
    let (mut done, mut total) = (0, 0);
    for (i, state) in states.iter().enumerate().filter(|(i, _)| picker.priority(*i) != Priority::Skip) {
        total += layout.piece_len(i);
        if *state == PieceState::Have {
            done += layout.piece_len(i);
        }
    }
    (done, total)
}

/// Bytes of the whole torrent we do not have (what a tracker is told).
fn bytes_left(e: &Entry) -> u64 {
    let (have, total) = e.t.progress();
    if have == total {
        return 0;
    }
    let layout = e.t.disk.layout();
    let done: u64 = e.t.have_snapshot().iter_ones().map(|i| layout.piece_len(i)).sum();
    e.bytes_total.saturating_sub(done)
}

/// Measures seeding and idle time of a complete torrent and applies its [`SeedPolicy`]: stopping is a
/// pause (sessions end, the tracker is told `stopped`) that also records why.
async fn seed_loop(inner: Arc<Inner>, e: Arc<Entry>) {
    let mut down = inner.shutdown.subscribe();
    let mut done = e.t.subscribe_done();
    let mut stop = e.stop.subscribe();
    let mut policy = e.policy.subscribe();
    // nothing to measure until the torrent is complete
    loop {
        if e.removed.load(Ordering::SeqCst) || *down.borrow() {
            return;
        }
        if *done.borrow() {
            break;
        }
        tokio::select! {
            _ = done.changed() => {}
            _ = stop.changed() => {}
            _ = down.changed() => {}
        }
    }
    let interval = inner.cfg.seed_check_interval.max(Duration::from_millis(10));
    let mut last = std::time::Instant::now();
    let mut last_up = e.t.uploaded.load(Ordering::Relaxed);
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = policy.changed() => {}
            _ = down.changed() => {}
        }
        if e.removed.load(Ordering::SeqCst) || *down.borrow() {
            return;
        }
        let now = std::time::Instant::now();
        // a long gap (the machine slept) must not count as seeding time
        let dt = now.duration_since(last).min(interval * 10);
        last = now;
        let up = e.t.uploaded.load(Ordering::Relaxed);
        let moved = up != last_up;
        last_up = up;
        if !e.accepting() || e.error.lock().unwrap().is_some() || !*done.borrow() {
            continue; // paused, stopped, failed or downloading again: the clocks stand still
        }
        let (seeded, idle) = {
            let mut c = e.seed_clock.lock().unwrap();
            c.0 += dt;
            c.1 = if moved { Duration::ZERO } else { c.1 + dt };
            *c
        };
        let rules = *policy.borrow();
        let progress = SeedProgress { uploaded: up, size: wanted_bytes(&e).1, seeded, idle };
        if let Some(why) = rules.check(&progress) {
            *e.stopped.lock().unwrap() = Some(why);
            e.paused.store(true, Ordering::SeqCst);
            e.stop.send_replace(true);
        }
    }
}

/// One announce to a tier: records how it went, offers the dialer the peers it returned and says when the next
/// one is due (`None` = it failed).
async fn announce_once(
    inner: &Inner,
    e: &Entry,
    tier: usize,
    list: &mut TrackerList,
    p: &AnnounceParams,
) -> Option<Duration> {
    let res = list.announce_with(p, inner.cfg.tracker_timeout, &inner.cfg.tracker_tls).await;
    let announces = e.announces.fetch_add(1, Ordering::Relaxed) + 1;
    match res {
        Ok((url, r)) => {
            e.tracker_status.lock().unwrap()[tier] = Some(TrackerStatus {
                url: Some(url),
                error: r.warning.clone(),
                seeders: r.seeders,
                leechers: r.leechers,
                peers_returned: r.peers.len(),
                announces,
            });
            if p.event != Event::Stopped {
                e.offer(r.peers);
            }
            let floor = inner.cfg.tracker_min_interval;
            Some(Duration::from_secs(u64::from(r.min_interval.unwrap_or(0).max(r.interval))).max(floor))
        }
        Err(err) => {
            e.tracker_status.lock().unwrap()[tier] = Some(TrackerStatus {
                url: None,
                error: Some(err.to_string()),
                seeders: None,
                leechers: None,
                peers_returned: 0,
                announces,
            });
            None
        }
    }
}

/// Announces for one torrent to one tier of its trackers for as long as it is active: `started`, then on the
/// tracker's interval, `completed` once the download finishes, and `stopped` when paused/removed/shut down.
async fn tracker_loop(inner: Arc<Inner>, e: Arc<Entry>, tier: usize, mut list: TrackerList) {
    let cfg = inner.cfg.clone();
    let port = cfg.announce_port.unwrap_or_else(|| inner.local_addr.map_or(0, |a| a.port()));
    let key = u32::from_le_bytes(inner.peer_id[16..20].try_into().unwrap()) ^ u32::from(e.t.info_hash[1]);
    let mut stop = e.stop.subscribe();
    let mut down = inner.shutdown.subscribe();
    let mut done = e.t.subscribe_done();

    let params = |event: Event| AnnounceParams {
        info_hash: e.t.info_hash,
        peer_id: inner.peer_id,
        port,
        uploaded: e.t.uploaded.load(Ordering::Relaxed),
        downloaded: e.t.downloaded.load(Ordering::Relaxed),
        left: bytes_left(&e),
        event,
        num_want: cfg.tracker_num_want,
        key,
    };

    loop {
        // idle while paused; leave for good once removed or shut down
        loop {
            if e.removed.load(Ordering::SeqCst) || *down.borrow() {
                return;
            }
            if !*stop.borrow() {
                break;
            }
            tokio::select! {
                _ = stop.changed() => {}
                _ = down.changed() => {}
            }
        }
        if !wait_ready(&e).await {
            if e.error.lock().unwrap().is_some() {
                return;
            }
            continue; // stopped while waiting: go back to idling
        }
        let mut was_complete = bytes_left(&e) == 0;
        let mut event = Event::Started;
        let mut failures = 0u32;
        let mut announced_ok = false;
        loop {
            let p = params(event);
            let wait = match announce_once(&inner, &e, tier, &mut list, &p).await {
                Some(next) => {
                    failures = 0;
                    announced_ok = true;
                    event = Event::None;
                    next
                }
                None => {
                    // a failed `started`/`completed` must be retried as such
                    failures += 1;
                    (cfg.tracker_retry * 2u32.pow((failures - 1).min(6))).min(cfg.tracker_max_retry)
                }
            };
            let sleep = tokio::time::sleep(wait);
            tokio::pin!(sleep);
            let mut sent_completed = false;
            loop {
                tokio::select! {
                    _ = &mut sleep => break,
                    _ = done.changed() => {
                        if *done.borrow() && !was_complete && bytes_left(&e) == 0 {
                            was_complete = true;
                            sent_completed = true;
                            break;
                        }
                    }
                    _ = stop.changed() => {
                        if *stop.borrow() { break; }
                    }
                    _ = down.changed() => { break; }
                }
            }
            if e.removed.load(Ordering::SeqCst) || *down.borrow() || *stop.borrow() {
                if announced_ok {
                    // best effort, short: tell the tracker we are leaving
                    let p = params(Event::Stopped);
                    let _ = timeout(Duration::from_secs(3), announce_once(&inner, &e, tier, &mut list, &p)).await;
                }
                break;
            }
            if sent_completed {
                event = Event::Completed;
            }
        }
    }
}

/// A connected peer, as seen from our side.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerInfo {
    /// Identifies the connection (the same id [`PeerLimit`] and [`TorrentHandle::set_peer_limits`] use); never reused.
    pub id: u64,
    /// Where the peer is, when known.
    pub addr: Option<SocketAddr>,
    /// The id the peer gave in its handshake.
    pub peer_id: [u8; 20],
    /// The client it names itself with, e.g. `qBittorrent 4.6.2`, when its id follows a known convention.
    pub client: Option<String>,
    /// The peer connected to us (otherwise we dialed it).
    pub incoming: bool,
    /// The connection is uTP (UDP) rather than TCP.
    pub utp: bool,
    /// The traffic is encrypted (RC4).
    pub encrypted: bool,
    pub connected_for: Duration,
    /// Payload bytes received from / sent to this peer.
    pub downloaded: u64,
    pub uploaded: u64,
    /// Bytes per second; see [`TorrentHandle::peers`] for how they are measured.
    pub download_rate: u64,
    pub upload_rate: u64,
    /// We are not sending it data (we choke it).
    pub we_choke: bool,
    /// It is not sending us data (it chokes us).
    pub they_choke: bool,
    pub we_interested: bool,
    pub they_interested: bool,
    /// It unchoked us but stopped delivering (see `PeerConfig::snub_timeout`).
    pub snubbed: bool,
    /// How many pieces it has, and that as a fraction of the torrent.
    pub pieces: usize,
    pub progress: f64,
    /// Block requests we sent it that are unanswered, and requests of its waiting to be served.
    pub requests_in_flight: usize,
    pub requests_queued: usize,
    /// Its own speed caps (not the torrent's or the engine's).
    pub download_limit: Option<u64>,
    pub upload_limit: Option<u64>,
}

/// Name and version from a peer id in the common `-XXvvvv-` convention (Azureus style).
pub fn client_name(peer_id: &[u8; 20]) -> Option<String> {
    if peer_id[0] != b'-'
        || peer_id[7] != b'-'
        || !peer_id[1].is_ascii_alphanumeric()
        || !peer_id[2].is_ascii_alphanumeric()
    {
        return None;
    }
    let digits = &peer_id[3..7];
    if !digits.iter().all(u8::is_ascii_alphanumeric) {
        return None;
    }
    let code = std::str::from_utf8(&peer_id[1..3]).ok()?;
    let name = match code {
        "qB" => "qBittorrent",
        "TR" => "Transmission",
        "UT" => "uTorrent",
        "UM" => "uTorrent Mac",
        "BT" => "BitTorrent",
        "lt" | "LT" => "libtorrent",
        "DE" => "Deluge",
        "AZ" => "Azureus",
        "KT" => "KTorrent",
        "FD" => "Free Download Manager",
        "WW" => "WebTorrent",
        "RO" => "rustorrent",
        "BI" => "BiglyBT",
        _ => return None,
    };
    // four characters: major, minor, patch, build (digits; a letter stands for 10 and up)
    let v: Vec<String> = digits
        .iter()
        .map(|&b| match b {
            b'0'..=b'9' => (b - b'0').to_string(),
            b'A'..=b'Z' => (b - b'A' + 10).to_string(),
            _ => (b - b'a' + 10).to_string(),
        })
        .collect();
    let mut parts = v.clone();
    if parts.len() == 4 && parts[3] == "0" {
        parts.pop(); // "4.6.2.0" reads better as "4.6.2"
    }
    Some(format!("{name} {}", parts.join(".")))
}

/// One connected peer and its own speed limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerLimit {
    /// Identifies the connection for [`TorrentHandle::set_peer_limits`]; not reused.
    pub id: u64,
    pub addr: Option<SocketAddr>,
    pub download_limit: Option<u64>,
    pub upload_limit: Option<u64>,
}

/// Peer settings plus the port we tell peers they can reach us on.
fn peer_cfg(inner: &Inner) -> PeerConfig {
    let mut c = inner.cfg.peer.clone();
    c.listen_port = inner.cfg.announce_port.unwrap_or_else(|| inner.local_addr.map_or(0, |a| a.port()));
    c
}

/// Dials the peers that connected peers told us about (PEX).
async fn pex_loop(inner: Arc<Inner>, e: Arc<Entry>) {
    let Some(mut rx) = e.t.take_pex_receiver() else { return };
    let mut stop = e.stop.subscribe();
    let mut down = inner.shutdown.subscribe();
    loop {
        tokio::select! {
            a = rx.recv() => {
                let Some(a) = a else { return };
                if !e.accepting() || e.t.pex.contains_addr(&a) {
                    continue;
                }
                e.offer([a]);
            }
            _ = stop.changed() => {
                if e.removed.load(Ordering::SeqCst) { return; }
            }
            _ = down.changed() => return,
        }
    }
}

/// Local peer discovery (BEP 14) for every torrent that may use it.
async fn lsd_loop(inner: Arc<Inner>, cfg: crate::lsd::LsdConfig, sock: tokio::net::UdpSocket) {
    let mut down = inner.shutdown.subscribe();
    let cookie: String = inner.peer_id[12..].iter().map(|b| format!("{b:02x}")).collect();
    let port = inner.cfg.announce_port.unwrap_or_else(|| inner.local_addr.map_or(0, |a| a.port()));
    let mut next = tokio::time::Instant::now() + cfg.interval;
    // who has been answered lately, so that two clients do not answer each other for ever
    let mut answered: HashMap<([u8; 20], SocketAddr), tokio::time::Instant> = HashMap::new();
    let mut buf = [0u8; 1500];
    loop {
        tokio::select! {
            // the only value it ever takes after the first is "shutting down"
            _ = down.changed() => return,
            () = tokio::time::sleep_until(next) => {
                next = tokio::time::Instant::now() + cfg.interval;
                let hashes: Vec<[u8; 20]> = inner
                    .torrents
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|e| !e.private && e.accepting())
                    .map(|e| e.t.info_hash)
                    .collect();
                if port != 0 {
                    for some in hashes.chunks(crate::lsd::MAX_HASHES) {
                        let m = crate::lsd::announcement(cfg.send_to, port, some, &cookie);
                        let _ = sock.send_to(&m, cfg.send_to).await;
                    }
                }
            }
            // a moment's grace, so that torrents added together go in one announcement
            () = inner.lsd_kick.notified() => {
                next = next.min(tokio::time::Instant::now() + Duration::from_millis(200));
            }
            r = sock.recv_from(&mut buf) => {
                let Ok((n, from)) = r else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                if !crate::lsd::is_local(from.ip()) {
                    continue;
                }
                let Some(a) = crate::lsd::parse(&buf[..n]) else { continue };
                if a.cookie.as_deref() == Some(cookie.as_str()) {
                    continue;
                }
                let peer = SocketAddr::new(from.ip(), a.port);
                for hash in a.hashes {
                    let found = inner.torrents.lock().unwrap().get(&hash).cloned();
                    let Some(e) = found.filter(|e| !e.private && e.accepting()) else { continue };
                    // a neighbour is the best peer there is
                    e.pool.lock().unwrap().add_now(peer);
                    e.dial_wake.notify_one();
                    // a newcomer should hear of us now, not at our next round
                    let now = tokio::time::Instant::now();
                    answered.retain(|_, t| now.duration_since(*t) < Duration::from_secs(60));
                    if port != 0 && answered.len() < 1000 && answered.insert((hash, peer), now).is_none() {
                        let m = crate::lsd::announcement(cfg.send_to, port, &[hash], &cookie);
                        let _ = sock.send_to(&m, cfg.send_to).await;
                    }
                }
            }
        }
    }
}

/// Downloads from one web seed whenever the torrent is running and wants pieces.
async fn web_seed_loop(inner: Arc<Inner>, e: Arc<Entry>, settings: webseed::Settings) {
    let mut stop = e.stop.subscribe();
    let mut down = inner.shutdown.subscribe();
    let mut done = e.t.subscribe_done();
    loop {
        if e.removed.load(Ordering::SeqCst) || *down.borrow() {
            return;
        }
        if *stop.borrow() || *done.borrow() {
            // paused, or nothing left to fetch: a changed selection or a resume wakes us
            tokio::select! {
                _ = stop.changed() => {}
                _ = done.changed() => {}
                _ = down.changed() => {}
            }
            continue;
        }
        if !wait_ready(&e).await {
            if e.error.lock().unwrap().is_some() {
                return;
            }
            tokio::select! {
                _ = stop.changed() => {}
                _ = down.changed() => {}
            }
            continue;
        }
        tokio::select! {
            outcome = webseed::fetch(e.t.clone(), settings.clone()) => {
                if matches!(outcome, webseed::Outcome::GaveUp(_)) {
                    return;
                }
            }
            _ = stop.wait_for(|s| *s) => {}
            _ = down.wait_for(|s| *s) => {}
        }
    }
}

/// Looks the torrent up on the DHT and announces to it, for as long as the torrent is active.
async fn dht_loop(inner: Arc<Inner>, e: Arc<Entry>, dht: Dht) {
    if e.private {
        return;
    }
    let port = inner.cfg.announce_port.unwrap_or_else(|| inner.local_addr.map_or(0, |a| a.port()));
    let mut stop = e.stop.subscribe();
    let mut down = inner.shutdown.subscribe();
    loop {
        loop {
            if e.removed.load(Ordering::SeqCst) || *down.borrow() {
                return;
            }
            if !*stop.borrow() {
                break;
            }
            tokio::select! {
                _ = stop.changed() => {}
                _ = down.changed() => {}
            }
        }
        if !wait_ready(&e).await {
            if e.error.lock().unwrap().is_some() {
                return;
            }
            continue;
        }
        loop {
            // peers are dialed as the nodes report them, not when the whole lookup is over
            let (tx, mut rx) = mpsc::unbounded_channel();
            let lookup = async {
                let run = async {
                    if port != 0 {
                        dht.announce_streaming(e.t.info_hash, port, &tx).await
                    } else {
                        Announced { peers: dht.get_peers_streaming(e.t.info_hash, &tx).await, announced_to: 0 }
                    }
                };
                tokio::pin!(run);
                loop {
                    tokio::select! {
                        biased;
                        Some(a) = rx.recv() => e.offer([a]),
                        r = &mut run => break r,
                    }
                }
            };
            let found = tokio::select! {
                r = lookup => Some(r),
                _ = stop.wait_for(|s| *s) => None,
                _ = down.wait_for(|s| *s) => None,
            };
            let Some(found) = found else { break };
            e.dht_peers.store(found.peers.len(), Ordering::Relaxed);
            let wait = if found.peers.is_empty() && found.announced_to == 0 {
                inner.cfg.dht_retry
            } else {
                inner.cfg.dht_interval
            };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = stop.wait_for(|s| *s) => break,
                _ = down.wait_for(|s| *s) => return,
            }
        }
    }
}

/// Gather candidate peers from every source and ask them for the metadata until one delivers.
/// Returns the verified info dictionary and every peer address seen.
async fn discover_metadata(inner: &Arc<Inner>, m: &Magnet) -> Result<(Fetched, Vec<SocketAddr>), EngineError> {
    let cfg = &inner.cfg;
    let (tx, mut rx) = mpsc::unbounded_channel::<SocketAddr>();
    for p in &m.peers {
        let _ = tx.send(*p);
    }
    // dropping the set (on any return path) aborts the discovery tasks
    let mut sources: JoinSet<()> = JoinSet::new();
    // every tracker at once: the first one listed may be the slowest
    for url in m.trackers.iter().take(MAX_TIERS) {
        let (tx, hash, peer_id) = (tx.clone(), m.info_hash, inner.peer_id);
        let list = TrackerList::new(None, &[vec![url.clone()]], u64::from(hash[0]));
        let tls = cfg.tracker_tls.clone();
        let (port, timeout, every, want) = (
            cfg.announce_port.unwrap_or_else(|| inner.local_addr.map_or(0, |a| a.port())),
            cfg.tracker_timeout,
            cfg.tracker_min_interval.max(Duration::from_millis(50)),
            cfg.tracker_num_want,
        );
        sources.spawn(async move {
            let mut list = list;
            loop {
                let p = AnnounceParams {
                    info_hash: hash,
                    peer_id,
                    port,
                    uploaded: 0,
                    downloaded: 0,
                    left: 1,
                    event: Event::Started,
                    num_want: want,
                    key: u32::from(hash[1]),
                };
                if let Ok((_, r)) = list.announce_with(&p, timeout, &tls).await {
                    for a in r.peers {
                        let _ = tx.send(a);
                    }
                }
                tokio::time::sleep(every).await;
            }
        });
    }
    for dht in inner.dhts() {
        let dht = dht.clone();
        let (tx, hash, every) = (tx.clone(), m.info_hash, cfg.dht_retry);
        sources.spawn(async move {
            loop {
                dht.get_peers_streaming(hash, &tx).await;
                tokio::time::sleep(every).await;
            }
        });
    }

    let mut seen: HashSet<SocketAddr> = HashSet::new();
    let mut queue: VecDeque<SocketAddr> = VecDeque::new();
    let mut fetches: JoinSet<(SocketAddr, Result<Fetched, crate::ext::MetadataError>)> = JoinSet::new();
    let deadline = tokio::time::sleep(cfg.metadata_timeout);
    tokio::pin!(deadline);
    let mut last_error = String::from("no peers found");
    // a peer that failed is tried again a little later: it may be the only one there is
    let mut failures: HashMap<SocketAddr, u32> = HashMap::new();
    let mut retries: JoinSet<SocketAddr> = JoinSet::new();
    loop {
        while fetches.len() < cfg.metadata_fetchers.max(1) {
            let Some(addr) = queue.pop_front() else { break };
            let (hash, full, id, inner2) = (m.info_hash, m.info_hash_v2, inner.peer_id, inner.clone());
            fetches.spawn(async move {
                use crate::ext::MetadataError;
                let policy = inner2.cfg.encryption;
                let mut last = MetadataError::Io(io::ErrorKind::ConnectionRefused.into());
                for &encrypt in policy.attempts() {
                    let Some(io) = connect_peer(&inner2, addr).await else { break };
                    let fetch = async {
                        let io = if encrypt {
                            mse::initiate(io, &hash, policy == Encryption::Require).await?
                        } else {
                            Secured::plain(io, Vec::new())
                        };
                        fetch_torrent_from(io, hash, full, id).await
                    };
                    match timeout(Duration::from_secs(60), fetch).await {
                        Ok(Ok(info)) => return (addr, Ok(info)),
                        Ok(Err(err)) => last = err,
                        Err(_) => last = MetadataError::Timeout,
                    }
                }
                (addr, Err(last))
            });
        }
        tokio::select! {
            Some(a) = rx.recv() => {
                if seen.len() < 1000 && seen.insert(a) {
                    queue.push_back(a);
                }
            }
            Some(r) = fetches.join_next(), if !fetches.is_empty() => {
                match r {
                    Ok((_, Ok(info))) => return Ok((info, seen.into_iter().collect())),
                    Ok((addr, Err(e))) => {
                        last_error = e.to_string();
                        let n = failures.entry(addr).or_insert(0);
                        *n += 1;
                        if *n < METADATA_TRIES {
                            let wait = METADATA_RETRY * *n;
                            retries.spawn(async move {
                                tokio::time::sleep(wait).await;
                                addr
                            });
                        }
                    }
                    Err(_) => {}
                }
            }
            Some(Ok(addr)) = retries.join_next(), if !retries.is_empty() => queue.push_back(addr),
            _ = &mut deadline => return Err(EngineError::Metadata(format!("timed out; last problem: {last_error}"))),
        }
    }
}

/// How often one peer is asked for a magnet link's metadata, and how long after a failure (growing each time).
const METADATA_TRIES: u32 = 4;
const METADATA_RETRY: Duration = Duration::from_secs(2);

/// The record of [`EngineConfig::fast_resume`] and the files it vouches for.
fn resume_paths(e: &Entry) -> (PathBuf, Vec<PathBuf>) {
    let hex: String = e.t.info_hash.iter().map(|b| format!("{b:02x}")).collect();
    let layout = e.t.disk.layout();
    let mut files: Vec<PathBuf> = layout.files.iter().filter(|f| !f.pad).map(|f| e.root.join(&f.path)).collect();
    files.push(e.root.join(format!(".{hex}.parts")));
    (e.root.join(format!(".{hex}.resume")), files)
}

/// Write the resume record, if this torrent got far enough to have one. Blocking; ends all writing to it.
fn save_resume(e: &Entry) {
    if !*e.ready.borrow() || e.error.lock().unwrap().is_some() {
        return;
    }
    e.t.disk.close(); // nothing may change the files once their times are noted
    let have = e.t.have_snapshot();
    if have.count_ones() == 0 || e.t.disk.storage().sync().is_err() {
        return;
    }
    let (record, files) = resume_paths(e);
    let _ = crate::resume::save(&record, &e.t.info_hash, &have, &files);
}

async fn initialise(e: Arc<Entry>, threads: usize, fast: bool) {
    let e2 = e.clone();
    let r = tokio::task::spawn_blocking(move || -> io::Result<()> {
        // a file wanted now may have been skipped last time
        let priorities = e2.priorities.lock().unwrap().clone();
        for (i, p) in priorities.into_iter().enumerate() {
            if p != Priority::Skip {
                e2.t.disk.storage().restore(i)?;
            }
        }
        // Nothing on disk yet? Skip the (otherwise pointless) check.
        if e2.t.disk.storage().has_part_data() || e2.files.iter().any(|f| e2.root.join(f).exists()) {
            let saved = fast.then(|| {
                let (record, files) = resume_paths(&e2);
                crate::resume::take(&record, &e2.t.info_hash, e2.t.disk.num_pieces(), &files)
            });
            let have = saved.flatten().unwrap_or_else(|| e2.t.disk.recheck(threads));
            e2.t.mark_have(&have);
        }
        e2.t.disk.storage().prepare()
    })
    .await;
    let failure = match r {
        Ok(Ok(())) => None,
        Ok(Err(err)) => Some(format!("preparing files failed: {err}")),
        Err(_) => Some("initialisation task failed".to_string()),
    };
    if let Some(msg) = failure {
        *e.error.lock().unwrap() = Some(msg);
    }
    e.ready.send_replace(true);
}

/// Wait until the torrent is initialised. `false` = it failed, or we were told to stop first.
async fn wait_ready(e: &Entry) -> bool {
    let mut ready = e.ready.subscribe();
    let mut stop = e.stop.subscribe();
    tokio::select! {
        r = ready.wait_for(|r| *r) => r.is_ok() && e.error.lock().unwrap().is_none(),
        _ = stop.wait_for(|s| *s) => false,
    }
}

fn configure(sock: &TcpSocket, cfg: &EngineConfig) {
    if cfg.socket_buffer > 0 {
        sock.set_send_buffer_size(cfg.socket_buffer).ok();
        sock.set_recv_buffer_size(cfg.socket_buffer).ok();
    }
}

/// Keeps a torrent supplied with connections: dials from its pool whenever there is room, and now and then
/// gives up the connections doing the least so that others get their turn.
async fn dial_loop(inner: Arc<Inner>, e: Arc<Entry>) {
    let mut stop = e.stop.subscribe();
    let mut ready = e.ready.subscribe();
    let mut down = inner.shutdown.subscribe();
    let mut moved = HashMap::new();
    let mut judge_at = Instant::now() + TURNOVER;
    loop {
        if e.removed.load(Ordering::SeqCst) || *down.borrow() {
            return;
        }
        if *ready.borrow() && e.error.lock().unwrap().is_some() {
            return;
        }
        if *ready.borrow() && e.accepting() {
            if Instant::now() >= judge_at {
                judge_at = Instant::now() + TURNOVER;
                turnover(&inner, &e, &mut moved);
            }
            fill(&inner, &e);
        }
        // woken by new addresses and freed places; the tick covers peers that have rested and global places
        tokio::select! {
            () = e.dial_wake.notified() => {}
            () = tokio::time::sleep(Duration::from_millis(500)) => {}
            _ = ready.changed() => {}
            _ = stop.changed() => {}
            _ = down.changed() => {}
        }
    }
}

/// Start dials while there is room for the connections they may become.
fn fill(inner: &Arc<Inner>, e: &Arc<Entry>) {
    let max = inner.cfg.max_peers_per_torrent;
    // leave a few places for peers that connect to us
    let target = if inner.cfg.listen.is_some() { max - max / 10 } else { max };
    let seeding = e.t.is_complete();
    loop {
        let dialing = e.dialing.load(Ordering::Relaxed);
        if dialing >= MAX_DIALING || dialing + e.peers.load(Ordering::Relaxed) >= target {
            return;
        }
        let Ok(permit) = inner.slots.clone().try_acquire_owned() else { return };
        let Some(addr) = e.pool.lock().unwrap().take(Instant::now(), seeding) else { return };
        if inner.blocked(addr.ip()) {
            e.pool.lock().unwrap().report(addr, End::Bad, Instant::now());
            continue;
        }
        spawn_dial(inner, e, addr, permit);
    }
}

fn spawn_dial(inner: &Arc<Inner>, e: &Arc<Entry>, addr: SocketAddr, permit: OwnedSemaphorePermit) {
    let slot = DialSlot::new(e, addr);
    let (inner, e) = (inner.clone(), e.clone());
    tokio::spawn(async move {
        let mut slot = slot;
        let mut stop = e.stop.subscribe();
        let mut down = inner.shutdown.subscribe();
        let opened = tokio::select! {
            r = open_peer(&inner, &e, addr) => r,
            _ = stop.wait_for(|s| *s) => return,
            _ = down.wait_for(|s| *s) => return,
        };
        let (stream, theirs) = match opened {
            Ok(opened) => opened,
            Err(why) => {
                slot.end = why;
                return;
            }
        };
        let live = Live::new(&e, Some(addr)).with_transport(&stream, Some(addr));
        slot.hand_over(); // the address is `Live`'s to report now
        drive(inner.clone(), e.clone(), permit, live, async {
            let ended = run_greeted(e.t.clone(), stream, theirs, peer_cfg(&inner), Some(addr)).await;
            how_it_went(&ended, e.t.is_complete())
        })
        .await;
    });
}

/// What a finished session says about dialing that peer again.
fn how_it_went(ended: &Ended, complete: bool) -> End {
    match ended.result {
        Err(PeerError::TooManyHashFailures | PeerError::SelfConnection | PeerError::InfoHashMismatch) => End::Bad,
        _ if ended.seed && complete => End::BothSeeds,
        _ if ended.traded && !ended.closed => End::Useful,
        _ => End::Useless,
    }
}

/// Ask the connections that are not worth their place to close (see [`pool::give_up`]). `moved` holds what each
/// had transferred at the last look.
fn turnover(inner: &Inner, e: &Entry, moved: &mut HashMap<u64, u64>) {
    let max = inner.cfg.max_peers_per_torrent;
    // room is only scarce when the torrent is about full and someone is waiting
    let waiting = e.peers.load(Ordering::Relaxed) + max / 10 >= max && e.pool.lock().unwrap().has_ready(Instant::now());
    let (seeding, pieces) = (e.t.is_complete(), e.t.disk.num_pieces());
    let slots = e.t.peer_slots.lock().unwrap();
    let mut ids = Vec::with_capacity(slots.len());
    let mut standings = Vec::with_capacity(slots.len());
    for (&id, slot) in slots.iter() {
        let l = &slot.live;
        let total = l.stats.down.load(Ordering::Relaxed) + l.stats.up.load(Ordering::Relaxed);
        ids.push(id);
        standings.push(Standing {
            age: l.since.elapsed(),
            idle: moved.insert(id, total) == Some(total),
            seed: l.pieces.load(Ordering::Relaxed) >= pieces,
            interested: l.flags.load(Ordering::Relaxed) & flag::THEY_INTERESTED != 0,
        });
    }
    moved.retain(|id, _| slots.contains_key(id));
    for i in pool::give_up(&standings, PROVE_WITHIN, seeding, waiting, (max / 20).max(1)) {
        slots[&ids[i]].live.close.store(true, Ordering::Relaxed);
    }
}

/// Run a peer session until it ends, or the torrent is paused/removed, or the engine shuts down.
async fn drive<F: std::future::Future<Output = End>>(
    inner: Arc<Inner>,
    e: Arc<Entry>,
    permit: OwnedSemaphorePermit,
    mut live: Live,
    session: F,
) {
    let mut stop = e.stop.subscribe();
    let mut down = inner.shutdown.subscribe();
    tokio::select! {
        end = session => live.end = end,
        _ = stop.wait_for(|s| *s) => {}
        _ = down.wait_for(|s| *s) => {}
    }
    // the global place first, so that the dialer woken by `live` finds it free
    drop(permit);
    drop(live);
}

async fn accept_loop(inner: Arc<Inner>, listener: TcpListener) {
    let mut down = inner.shutdown.subscribe();
    loop {
        let (sock, _remote) = tokio::select! {
            r = listener.accept() => match r { Ok(x) => x, Err(_) => continue },
            _ = down.wait_for(|s| *s) => return,
        };
        let inner = inner.clone();
        tokio::spawn(async move {
            sock.set_nodelay(true).ok();
            let remote = sock.peer_addr().ok();
            let _ = inbound(inner, PeerIo::Tcp(sock), remote).await;
        });
    }
}

async fn utp_accept_loop(inner: Arc<Inner>, v6: bool) {
    let Some(utp) = (if v6 { &inner.utp6 } else { &inner.utp }) else { return };
    while let Ok((stream, from)) = utp.accept().await {
        let inner = inner.clone();
        tokio::spawn(async move {
            let _ = inbound(inner, PeerIo::Utp(stream), Some(from)).await;
        });
    }
}

/// A connection to a peer over either transport.
enum PeerIo {
    Tcp(TcpStream),
    Utp(UtpStream),
}

impl AsyncRead for PeerIo {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            PeerIo::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            PeerIo::Utp(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}
impl AsyncWrite for PeerIo {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            PeerIo::Tcp(s) => Pin::new(s).poll_write(cx, data),
            PeerIo::Utp(s) => Pin::new(s).poll_write(cx, data),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            PeerIo::Tcp(s) => Pin::new(s).poll_flush(cx),
            PeerIo::Utp(s) => Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            PeerIo::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            PeerIo::Utp(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Open a connection to a peer: TCP and uTP side by side (see [`UtpMode`]); the first to connect wins and the
/// other attempt is dropped.
async fn connect_peer(inner: &Arc<Inner>, addr: SocketAddr) -> Option<PeerIo> {
    if inner.blocked(addr.ip()) {
        return None;
    }
    let ct = inner.cfg.connect_timeout;
    let tcp = async {
        if let Some(p) = &inner.cfg.proxy {
            let s = timeout(ct, p.connect(&addr.ip().to_string(), addr.port())).await.ok()?.ok()?;
            return Some(PeerIo::Tcp(s));
        }
        let sock = if addr.is_ipv4() { TcpSocket::new_v4() } else { TcpSocket::new_v6() }.ok()?;
        configure(&sock, &inner.cfg);
        let s = timeout(ct, sock.connect(addr)).await.ok()?.ok()?;
        s.set_nodelay(true).ok();
        Some(PeerIo::Tcp(s))
    };
    let Some(utp) = inner.utp_for(addr) else {
        return if inner.cfg.utp == UtpMode::Only { None } else { tcp.await };
    };
    if inner.cfg.utp == UtpMode::Only {
        return utp.connect(addr, ct).await.ok().map(PeerIo::Utp);
    }
    let tcp_failed = tokio::sync::Notify::new();
    let tcp = async {
        let r = tcp.await;
        if r.is_none() {
            tcp_failed.notify_one(); // refused or timed out: no reason to keep uTP waiting
        }
        r
    };
    let utp = async {
        tokio::select! {
            () = tokio::time::sleep(UTP_HEAD_START) => {}
            () = tcp_failed.notified() => {}
        }
        utp.connect(addr, ct).await.ok().map(PeerIo::Utp)
    };
    tokio::pin!(tcp, utp);
    let (mut tcp_done, mut utp_done) = (false, false);
    while !(tcp_done && utp_done) {
        tokio::select! {
            r = &mut tcp, if !tcp_done => {
                tcp_done = true;
                if r.is_some() { return r; }
            }
            r = &mut utp, if !utp_done => {
                utp_done = true;
                if r.is_some() { return r; }
            }
        }
    }
    None
}

/// Connect to a peer and shake hands, encrypted or not as the policy says. When the policy allows
/// both and one way fails, the other is tried on a new connection. The error says whether to try again later.
async fn open_peer(inner: &Arc<Inner>, e: &Arc<Entry>, addr: SocketAddr) -> Result<(Secured<PeerIo>, Handshake), End> {
    let policy = inner.cfg.encryption;
    for &encrypt in policy.attempts() {
        let io = connect_peer(inner, addr).await.ok_or(End::Unreachable)?;
        let shake = async {
            let mut io = if encrypt {
                mse::initiate(io, &e.t.info_hash, policy == Encryption::Require).await?
            } else {
                Secured::plain(io, Vec::new())
            };
            let theirs = greet(&e.t, &mut io).await?;
            Ok::<_, PeerError>((io, theirs))
        };
        match timeout(inner.cfg.peer.handshake_timeout, shake).await {
            Ok(Ok(opened)) => return Ok(opened),
            // the peer talks to us fine; it is just not one we want
            Ok(Err(PeerError::SelfConnection | PeerError::InfoHashMismatch)) => return Err(End::Bad),
            _ => {}
        }
    }
    Err(End::Unreachable)
}

/// The handshake of an incoming connection, which shows by its first bytes whether it is encrypted.
async fn greet_inbound(inner: &Arc<Inner>, mut sock: PeerIo) -> Option<(Secured<PeerIo>, Handshake)> {
    let policy = inner.cfg.encryption;
    // read until the bytes are a whole plaintext prefix, or cannot become one
    let mut head = Vec::new();
    while head.len() < mse::PLAIN_PREFIX.len() && mse::PLAIN_PREFIX.starts_with(&head) {
        if sock.read_buf(&mut head).await.ok()? == 0 {
            return None;
        }
    }
    let (mut io, asked) = if head.starts_with(mse::PLAIN_PREFIX) {
        if policy == Encryption::Require {
            return None;
        }
        (Secured::plain(sock, head), None)
    } else {
        if policy == Encryption::Off {
            return None;
        }
        let served: Vec<[u8; 20]> = inner.torrents.lock().unwrap().keys().copied().collect();
        let (io, asked) = mse::accept(sock, head, &served, policy == Encryption::Require).await.ok()?;
        (io, Some(asked))
    };
    let theirs = read_handshake(&mut io).await.ok()?;
    // an encrypted connection was keyed for one torrent and must stay with it
    if asked.is_some_and(|h| h != theirs.info_hash) {
        return None;
    }
    Some((io, theirs))
}

/// One address's share of the accepted connections, given back when dropped.
struct FromAddress(Arc<Inner>, IpAddr);
impl FromAddress {
    fn take(inner: &Arc<Inner>, ip: IpAddr) -> Option<Self> {
        // one IPv6 host usually has a whole /64 to draw addresses from
        let ip = match ip.to_canonical() {
            IpAddr::V6(v) if !v.is_loopback() => IpAddr::V6((u128::from(v) & (u128::MAX << 64)).into()),
            ip => ip,
        };
        let mut held = inner.inbound.lock().unwrap();
        let n = held.entry(ip).or_insert(0);
        if *n >= inner.cfg.max_inbound_per_ip {
            return None;
        }
        *n += 1;
        Some(FromAddress(inner.clone(), ip))
    }
}
impl Drop for FromAddress {
    fn drop(&mut self) {
        let mut held = self.0.inbound.lock().unwrap();
        if let Some(n) = held.get_mut(&self.1) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                held.remove(&self.1);
            }
        }
    }
}

async fn inbound(inner: Arc<Inner>, sock: PeerIo, remote: Option<SocketAddr>) -> Option<()> {
    if remote.is_some_and(|a| inner.blocked(a.ip())) {
        return None;
    }
    let _share = match remote {
        Some(a) => Some(FromAddress::take(&inner, a.ip())?),
        None => None,
    };
    let permit = inner.slots.clone().try_acquire_owned().ok()?;
    let (sock, theirs) = timeout(inner.cfg.peer.handshake_timeout, greet_inbound(&inner, sock)).await.ok()??;
    let e = inner.torrents.lock().unwrap().get(&theirs.info_hash)?.clone();
    if !e.accepting() || e.peers.load(Ordering::Relaxed) >= inner.cfg.max_peers_per_torrent {
        return None;
    }
    if !timeout(inner.cfg.peer.handshake_timeout, wait_ready(&e)).await.ok()? {
        return None;
    }
    let live = Live::new(&e, None).with_transport(&sock, remote);
    let cfg = peer_cfg(&inner);
    let t = e.t.clone();
    drive(inner, e, permit, live, async move {
        let _ = accept_peer_with(t, sock, theirs, cfg, remote).await;
        End::Dropped // nothing to dial back: we do not know where it listens
    })
    .await;
    Some(())
}

/// Delete exactly `files` under `root`, then remove directories that became empty.
/// Paths come from a validated torrent layout, so they cannot climb out of `root`.
fn delete_torrent_files(root: &Path, files: &[PathBuf]) -> io::Result<()> {
    for f in files {
        match std::fs::remove_file(root.join(f)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    for f in files {
        let mut dir = root.join(f);
        while dir.pop() && dir != root && dir.starts_with(root) {
            if std::fs::remove_dir(&dir).is_err() {
                break; // not empty (or in use): leave it alone
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod lifetime_tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_removed_torrent_is_freed() {
        let data = vec![5u8; 200_000];
        let mut pieces = Vec::new();
        for c in data.chunks(32768) {
            pieces.extend_from_slice(&<sha1::Sha1 as sha1::Digest>::digest(c));
        }
        let mut meta =
            format!("d4:infod6:lengthi200000e4:name1:p12:piece lengthi32768e6:pieces{}:", pieces.len()).into_bytes();
        meta.extend(pieces);
        meta.extend(b"ee");
        let root = std::env::temp_dir().join(format!("tc-probe-{}", std::process::id()));
        std::fs::create_dir_all(root.join("s")).unwrap();
        std::fs::write(root.join("s/p"), &data).unwrap();
        let cfg = || EngineConfig {
            listen: Some("127.0.0.1:0".parse().unwrap()),
            dht: Some(crate::dht::DhtConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                bootstrap: vec![],
                ..Default::default()
            }),
            ..Default::default()
        };
        let seeder = Engine::start(cfg()).await.unwrap();
        let s = seeder.add_torrent(&meta, root.join("s")).await.unwrap();
        s.wait_complete().await;
        let leecher = Engine::start(cfg()).await.unwrap();
        let h = leecher.add_torrent(&meta, root.join("l")).await.unwrap();
        h.add_peer(seeder.listen_addr().unwrap());
        h.wait_complete().await;
        let weak = Arc::downgrade(&h.entry);
        leecher.remove_torrent(&h.info_hash(), true).await.unwrap();
        drop(h);
        // anything still holding it keeps its files open and its buffers allocated
        for _ in 0..200 {
            if weak.strong_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(weak.strong_count(), 0, "a removed torrent is still referenced");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod port_tests {
    use super::*;

    #[tokio::test]
    async fn a_port_that_udp_cannot_have_is_passed_over() {
        let mut asked = Vec::new();
        let (l, u) = listen_pair("127.0.0.1:0".parse().unwrap(), 0, |at| {
            asked.push(at.port());
            if asked.len() < 4 {
                Err(io::ErrorKind::AddrInUse.into())
            } else {
                Ok(Some(at.port()))
            }
        })
        .unwrap();
        assert_eq!(u, Some(l.local_addr().unwrap().port()));
        assert_eq!(asked.len(), 4);
        assert!(!asked[..3].contains(&asked[3]));
        // never for ever
        let none: (_, Option<()>) =
            listen_pair("127.0.0.1:0".parse().unwrap(), 0, |_| Err(io::ErrorKind::AddrInUse.into())).unwrap();
        assert!(none.1.is_none());
    }
}
