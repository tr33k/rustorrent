//! Mainline DHT node (BEP 5): routing table, KRPC server, iterative lookups, announce.
//!
//! A node speaks one address family: the one its socket is bound to. For both (BEP 32), run two nodes, each with its
//! own routing table. Node ids are not bound to IP addresses (BEP 42 is not implemented), so the table can be
//! poisoned by a determined attacker.
use crate::bencode::{self, Value};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

pub type NodeId = [u8; 20];

/// Bucket size and number of closest nodes a lookup converges on.
const K: usize = 8;
/// Parallel queries in one lookup.
const ALPHA: usize = 3;
/// Upper bound on queries one lookup may send.
const MAX_LOOKUP_QUERIES: usize = 96;
/// A query unanswered for this long stops counting against [`ALPHA`], so dead nodes (which cost a whole
/// `query_timeout` each, and are common) do not hold up the lookup. Its answer is still used if it comes.
const SLOW_QUERY: Duration = Duration::from_millis(800);
/// How long a first lookup waits, after the first node answered, for the table to fill up.
const JOIN_GRACE: Duration = Duration::from_millis(2000);
/// Most queries one lookup has outstanding, slow ones included.
const MAX_INFLIGHT: usize = 4 * ALPHA;
const MAX_PEERS_PER_HASH: usize = 100;
const PEER_TTL: Duration = Duration::from_secs(30 * 60);
const TOKEN_ROTATE: Duration = Duration::from_secs(5 * 60);
/// Large enough for any UDP datagram, so an oversized one is just a bad packet, never a socket error.
const MAX_PACKET: usize = 65536;

#[derive(Debug)]
pub enum DhtError {
    Timeout,
    /// The remote node answered with a KRPC error.
    Remote(i64, String),
    Protocol(&'static str),
    Closed,
    Io(io::Error),
}
impl fmt::Display for DhtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DhtError::Timeout => write!(f, "dht query timed out"),
            DhtError::Remote(c, m) => write!(f, "dht error {c}: {m}"),
            DhtError::Protocol(m) => write!(f, "bad dht reply: {m}"),
            DhtError::Closed => write!(f, "dht node shut down"),
            DhtError::Io(e) => write!(f, "dht i/o error: {e}"),
        }
    }
}
impl std::error::Error for DhtError {}
impl From<io::Error> for DhtError {
    fn from(e: io::Error) -> Self {
        DhtError::Io(e)
    }
}

#[derive(Debug, Clone)]
pub struct DhtConfig {
    /// UDP address to bind. An IPv6 address makes this an IPv6 node (BEP 32), which never speaks IPv4.
    pub bind: SocketAddr,
    /// `host:port` entries used to join the network.
    pub bootstrap: Vec<String>,
    pub query_timeout: Duration,
    /// Fixed node id (e.g. restored from disk). Random when `None`.
    pub node_id: Option<NodeId>,
    /// Peers announced to us, across all info-hashes, are kept for at most this many hashes.
    pub max_stored_hashes: usize,
    /// How often the background task prunes, rotates token secrets and refreshes.
    pub maintenance_interval: Duration,
}
impl Default for DhtConfig {
    fn default() -> Self {
        DhtConfig {
            bind: "0.0.0.0:6881".parse().unwrap(),
            bootstrap: vec![
                "router.bittorrent.com:6881".into(),
                "dht.transmissionbt.com:6881".into(),
                "router.utorrent.com:6881".into(),
            ],
            query_timeout: Duration::from_secs(3),
            node_id: None,
            max_stored_hashes: 2000,
            maintenance_interval: Duration::from_secs(60),
        }
    }
}

// ------------------------------------------------------------------ helpers

/// 20 unpredictable bytes. `RandomState` is seeded by the operating system, and we mix in a counter and the clock.
pub fn random_20() -> [u8; 20] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    static CTR: AtomicU64 = AtomicU64::new(0);
    let mut seed = Vec::with_capacity(48);
    for _ in 0..4 {
        let mut s = RandomState::new().build_hasher();
        s.write_u64(CTR.fetch_add(1, Ordering::Relaxed));
        seed.extend_from_slice(&s.finish().to_le_bytes());
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    seed.extend_from_slice(&nanos.to_le_bytes());
    crate::sha1_of(&[&seed])
}

fn xor(a: &NodeId, b: &NodeId) -> NodeId {
    let mut d = [0u8; 20];
    for i in 0..20 {
        d[i] = a[i] ^ b[i];
    }
    d
}

fn leading_zeros(d: &NodeId) -> usize {
    let mut n = 0;
    for b in d {
        if *b == 0 {
            n += 8;
        } else {
            return n + b.leading_zeros() as usize;
        }
    }
    n
}

fn usable(a: &SocketAddr) -> bool {
    match a.ip() {
        IpAddr::V4(v) => a.port() != 0 && !(v.is_unspecified() || v.is_multicast() || v.is_broadcast()),
        IpAddr::V6(v) => a.port() != 0 && !(v.is_unspecified() || v.is_multicast() || v.to_ipv4_mapped().is_some()),
    }
}

/// Bytes of one compact node entry, address and `values` entry in each family.
const fn compact_len(v6: bool) -> usize {
    if v6 {
        18
    } else {
        6
    }
}

fn compact(a: &SocketAddr) -> Vec<u8> {
    let mut b = match a.ip() {
        IpAddr::V4(v) => v.octets().to_vec(),
        IpAddr::V6(v) => v.octets().to_vec(),
    };
    b.extend_from_slice(&a.port().to_be_bytes());
    b
}
/// `c` is [`compact_len`] bytes long.
fn from_compact(c: &[u8]) -> SocketAddr {
    let (ip, port) = c.split_at(c.len() - 2);
    let ip = match <[u8; 16]>::try_from(ip) {
        Ok(v6) => IpAddr::V6(Ipv6Addr::from(v6)),
        Err(_) => IpAddr::V4(Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3])),
    };
    SocketAddr::new(ip, u16::from_be_bytes([port[0], port[1]]))
}

fn dict<'a>(mut v: Vec<(&'a [u8], Value<'a>)>) -> Value<'a> {
    v.sort_by(|a, b| a.0.cmp(b.0));
    Value::Dict(v)
}

// ------------------------------------------------------------------ routing table

#[derive(Debug, Clone)]
struct Node {
    id: NodeId,
    addr: SocketAddr,
    fails: u8,
    #[allow(dead_code)]
    seen: Instant,
}

/// 160 buckets indexed by common-prefix length with our id (0 = farthest), `K` nodes each.
struct Table {
    me: NodeId,
    v6: bool,
    buckets: Vec<Vec<Node>>,
}

impl Table {
    fn new(me: NodeId, v6: bool) -> Self {
        Table { me, v6, buckets: vec![Vec::new(); 160] }
    }
    fn len(&self) -> usize {
        self.buckets.iter().map(Vec::len).sum()
    }
    /// Add or refresh a node. Never evicts a node that is still answering.
    fn insert(&mut self, id: NodeId, addr: SocketAddr) {
        if id == self.me || addr.is_ipv6() != self.v6 || !usable(&addr) {
            return;
        }
        let b = leading_zeros(&xor(&self.me, &id)).min(159);
        if self.buckets.iter().flatten().any(|n| n.addr == addr && n.id != id) {
            return; // one id per address
        }
        let bucket = &mut self.buckets[b];
        let now = Instant::now();
        if let Some(n) = bucket.iter_mut().find(|n| n.id == id) {
            n.addr = addr;
            n.fails = 0;
            n.seen = now;
        } else if bucket.len() < K {
            bucket.push(Node { id, addr, fails: 0, seen: now });
        } else if let Some(i) = bucket.iter().position(|n| n.fails >= 2) {
            bucket[i] = Node { id, addr, fails: 0, seen: now };
        }
    }
    fn failed(&mut self, addr: SocketAddr) {
        for bucket in &mut self.buckets {
            if let Some(i) = bucket.iter().position(|n| n.addr == addr) {
                bucket[i].fails += 1;
                if bucket[i].fails >= 3 {
                    bucket.remove(i);
                }
                return;
            }
        }
    }
    fn closest(&self, target: &NodeId, n: usize) -> Vec<(NodeId, SocketAddr)> {
        let mut all: Vec<_> =
            self.buckets.iter().flatten().filter(|x| x.fails < 3).map(|x| (xor(&x.id, target), x.id, x.addr)).collect();
        all.sort_by_key(|a| a.0);
        all.into_iter().take(n).map(|(_, id, a)| (id, a)).collect()
    }
}

// ------------------------------------------------------------------ KRPC

enum Query<'a> {
    Ping,
    FindNode(&'a NodeId),
    GetPeers(&'a NodeId),
    Announce { info_hash: &'a NodeId, port: u16, token: &'a [u8] },
}

fn encode_query(txn: &[u8; 2], me: &NodeId, q: &Query<'_>) -> Vec<u8> {
    let (name, args): (&[u8], Vec<(&[u8], Value)>) = match q {
        Query::Ping => (b"ping", vec![(b"id", Value::Bytes(me))]),
        Query::FindNode(t) => (b"find_node", vec![(b"id", Value::Bytes(me)), (b"target", Value::Bytes(*t))]),
        Query::GetPeers(h) => (b"get_peers", vec![(b"id", Value::Bytes(me)), (b"info_hash", Value::Bytes(*h))]),
        Query::Announce { info_hash, port, token } => (
            b"announce_peer",
            vec![
                (b"id", Value::Bytes(me)),
                (b"implied_port", Value::Int(0)),
                (b"info_hash", Value::Bytes(*info_hash)),
                (b"port", Value::Int(i64::from(*port))),
                (b"token", Value::Bytes(token)),
            ],
        ),
    };
    bencode::encode(&dict(vec![
        (b"a", dict(args)),
        (b"q", Value::Bytes(name)),
        (b"t", Value::Bytes(txn)),
        (b"y", Value::Bytes(b"q")),
    ]))
}

fn encode_reply(txn: &[u8], fields: Vec<(&[u8], Value)>) -> Vec<u8> {
    bencode::encode(&dict(vec![(b"r", dict(fields)), (b"t", Value::Bytes(txn)), (b"y", Value::Bytes(b"r"))]))
}

fn encode_error(txn: &[u8], code: i64, msg: &str) -> Vec<u8> {
    bencode::encode(&dict(vec![
        (b"e", Value::List(vec![Value::Int(code), Value::Bytes(msg.as_bytes())])),
        (b"t", Value::Bytes(txn)),
        (b"y", Value::Bytes(b"e")),
    ]))
}

#[derive(Debug, Clone, Default)]
struct Reply {
    id: NodeId,
    nodes: Vec<(NodeId, SocketAddr)>,
    values: Vec<SocketAddr>,
    token: Option<Vec<u8>>,
}

fn id_of(v: &Value<'_>) -> Option<NodeId> {
    v.get(b"id")?.as_bytes()?.try_into().ok()
}

fn parse_reply(r: &Value<'_>, v6: bool) -> Result<Reply, DhtError> {
    let id = id_of(r).ok_or(DhtError::Protocol("missing or short node id"))?;
    let mut nodes = Vec::new();
    let key: &[u8] = if v6 { b"nodes6" } else { b"nodes" };
    if let Some(b) = r.get(key).and_then(Value::as_bytes) {
        for c in b.chunks_exact(20 + compact_len(v6)).take(64) {
            let a = from_compact(&c[20..]);
            if usable(&a) {
                nodes.push((c[..20].try_into().unwrap(), a));
            }
        }
    }
    let mut values = Vec::new();
    if let Some(l) = r.get(b"values").and_then(Value::as_list) {
        for v in l.iter().take(400) {
            if let Some(b) = v.as_bytes().filter(|b| b.len() == compact_len(v6)) {
                let a = from_compact(b);
                if usable(&a) {
                    values.push(a);
                }
            }
        }
    }
    let token = r.get(b"token").and_then(Value::as_bytes).filter(|t| t.len() <= 64).map(<[u8]>::to_vec);
    Ok(Reply { id, nodes, values, token })
}

// ------------------------------------------------------------------ the node

struct Pending {
    addr: SocketAddr,
    tx: oneshot::Sender<Result<Reply, DhtError>>,
}

struct Secrets {
    cur: [u8; 20],
    prev: [u8; 20],
    rotated: Instant,
}

struct Inner {
    cfg: DhtConfig,
    sock: Arc<UdpSocket>,
    id: NodeId,
    local: SocketAddr,
    /// The family of `local`: the only one this node speaks.
    v6: bool,
    table: Mutex<Table>,
    pending: Mutex<HashMap<[u8; 2], Pending>>,
    txn: AtomicU16,
    store: Mutex<HashMap<NodeId, Vec<(SocketAddr, Instant)>>>,
    secrets: Mutex<Secrets>,
    shutdown: watch::Sender<bool>,
    /// Becomes true when the first node answers.
    has_nodes: watch::Sender<bool>,
    /// Becomes true when the table is worth searching from: [`K`] nodes, or a finished bootstrap.
    joined: watch::Sender<bool>,
}

/// A running DHT node. Cloning is cheap; all clones share one node.
#[derive(Clone)]
pub struct Dht {
    inner: Arc<Inner>,
}

#[derive(Debug, Clone, Default)]
pub struct Announced {
    /// Peers found for the info-hash.
    pub peers: Vec<SocketAddr>,
    /// Nodes that accepted our announce.
    pub announced_to: usize,
}

struct Lookup {
    peers: Vec<SocketAddr>,
    /// Closest responding nodes with the token each handed us.
    closest: Vec<(SocketAddr, Option<Vec<u8>>)>,
}

fn token_for(secret: &[u8; 20], ip: &IpAddr) -> [u8; 8] {
    let hash = match ip {
        IpAddr::V4(v) => crate::sha1_of(&[secret, &v.octets()]),
        IpAddr::V6(v) => crate::sha1_of(&[secret, &v.octets()]),
    };
    hash[..8].try_into().unwrap()
}

impl Dht {
    /// Bind the socket and start serving. Bootstrapping runs in the background.
    pub async fn start(cfg: DhtConfig) -> Result<Dht, DhtError> {
        // `[::]` must not take IPv4 too: that is the other node's port
        let sock = crate::utp::bind_udp_one_family(cfg.bind, 0)?;
        Dht::spawn(cfg, Arc::new(sock), None)
    }

    /// Run the node on a socket someone else reads from (the uTP socket, which shares its UDP port with the
    /// DHT, as every client does): that reader hands over the datagrams that are DHT traffic through `packets`,
    /// and `sock` is used for everything we send. `cfg.bind` is ignored.
    pub fn start_shared(
        cfg: DhtConfig,
        sock: Arc<UdpSocket>,
        packets: mpsc::Receiver<(Vec<u8>, SocketAddr)>,
    ) -> Result<Dht, DhtError> {
        Dht::spawn(cfg, sock, Some(packets))
    }

    fn spawn(
        cfg: DhtConfig,
        sock: Arc<UdpSocket>,
        packets: Option<mpsc::Receiver<(Vec<u8>, SocketAddr)>>,
    ) -> Result<Dht, DhtError> {
        let local = sock.local_addr()?;
        let id = cfg.node_id.unwrap_or_else(random_20);
        let v6 = local.is_ipv6();
        let inner = Arc::new(Inner {
            sock,
            id,
            local,
            v6,
            table: Mutex::new(Table::new(id, v6)),
            pending: Mutex::new(HashMap::new()),
            txn: AtomicU16::new(u16::from_le_bytes([random_20()[0], random_20()[1]])),
            store: Mutex::new(HashMap::new()),
            secrets: Mutex::new(Secrets { cur: random_20(), prev: random_20(), rotated: Instant::now() }),
            shutdown: watch::channel(false).0,
            has_nodes: watch::channel(false).0,
            joined: watch::channel(false).0,
            cfg,
        });
        tokio::spawn(recv_loop(inner.clone(), packets));
        tokio::spawn(maintenance(inner.clone()));
        let dht = Dht { inner };
        if !dht.inner.cfg.bootstrap.is_empty() {
            let d = dht.clone();
            tokio::spawn(async move {
                d.bootstrap().await;
            });
        }
        Ok(dht)
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.inner.local
    }
    pub fn node_id(&self) -> NodeId {
        self.inner.id
    }
    /// Number of nodes in the routing table.
    pub fn node_count(&self) -> usize {
        self.inner.table.lock().unwrap().len()
    }
    /// Addresses of known nodes, e.g. to save and use as `bootstrap` next time.
    pub fn nodes(&self) -> Vec<SocketAddr> {
        let t = self.inner.table.lock().unwrap();
        t.buckets.iter().flatten().map(|n| n.addr).collect()
    }
    /// Peers other nodes announced to us for `info_hash`.
    pub fn stored_peers(&self, info_hash: &NodeId) -> Vec<SocketAddr> {
        self.inner.stored(info_hash)
    }
    pub fn shutdown(&self) {
        self.inner.shutdown.send_replace(true);
        self.inner.pending.lock().unwrap().clear(); // wakes waiters with `Closed`
    }

    /// Join the network via the configured bootstrap hosts. Returns the routing table size.
    pub async fn bootstrap(&self) -> usize {
        let mut addrs = Vec::new();
        for h in &self.inner.cfg.bootstrap {
            if let Ok(it) = tokio::net::lookup_host(h.as_str()).await {
                addrs.extend(it.filter(|a| self.inner.speaks(a)));
            }
        }
        let mut set = JoinSet::new();
        for a in addrs {
            let inner = self.inner.clone();
            set.spawn(async move {
                let _ = inner.request(a, Query::FindNode(&inner.id.clone())).await;
            });
        }
        while set.join_next().await.is_some() {}
        self.inner.lookup(self.inner.id, false, None).await;
        self.inner.joined.send_replace(true);
        self.node_count()
    }

    /// Ping a node so it enters the routing table if it answers.
    pub async fn add_node(&self, addr: SocketAddr) -> bool {
        self.inner.request(addr, Query::Ping).await.is_ok()
    }

    /// Find peers for an info-hash (also includes peers announced directly to us).
    pub async fn get_peers(&self, info_hash: NodeId) -> Vec<SocketAddr> {
        self.inner.lookup(info_hash, true, None).await.peers
    }

    /// [`Dht::get_peers`], also sending each peer to `found` as soon as a node reports it: a whole lookup
    /// takes seconds, and the first peers are worth dialing long before it ends.
    pub async fn get_peers_streaming(
        &self,
        info_hash: NodeId,
        found: &mpsc::UnboundedSender<SocketAddr>,
    ) -> Vec<SocketAddr> {
        self.inner.lookup(info_hash, true, Some(found)).await.peers
    }

    /// Look the info-hash up, then announce that we serve it on `port` to the closest nodes.
    pub async fn announce(&self, info_hash: NodeId, port: u16) -> Announced {
        self.announce_inner(info_hash, port, None).await
    }

    /// [`Dht::announce`], sending peers to `found` while the lookup is still running.
    pub async fn announce_streaming(
        &self,
        info_hash: NodeId,
        port: u16,
        found: &mpsc::UnboundedSender<SocketAddr>,
    ) -> Announced {
        self.announce_inner(info_hash, port, Some(found)).await
    }

    async fn announce_inner(
        &self,
        info_hash: NodeId,
        port: u16,
        found: Option<&mpsc::UnboundedSender<SocketAddr>>,
    ) -> Announced {
        let l = self.inner.lookup(info_hash, true, found).await;
        let mut set = JoinSet::new();
        for (addr, token) in l.closest {
            let Some(token) = token else { continue };
            let inner = self.inner.clone();
            set.spawn(async move {
                inner.request(addr, Query::Announce { info_hash: &info_hash, port, token: &token }).await.is_ok()
            });
        }
        let mut announced_to = 0;
        while let Some(r) = set.join_next().await {
            if matches!(r, Ok(true)) {
                announced_to += 1;
            }
        }
        Announced { peers: l.peers, announced_to }
    }
}

impl Inner {
    fn speaks(&self, a: &SocketAddr) -> bool {
        a.is_ipv6() == self.v6 && usable(a)
    }

    fn stored(&self, h: &NodeId) -> Vec<SocketAddr> {
        let now = Instant::now();
        let s = self.store.lock().unwrap();
        s.get(h)
            .map(|v| v.iter().filter(|(_, t)| now.duration_since(*t) < PEER_TTL).map(|(a, _)| *a).collect())
            .unwrap_or_default()
    }

    fn next_txn(&self) -> [u8; 2] {
        self.txn.fetch_add(1, Ordering::Relaxed).to_be_bytes()
    }

    /// Send one query and wait for its reply. Updates the routing table either way.
    async fn request(&self, addr: SocketAddr, q: Query<'_>) -> Result<Reply, DhtError> {
        if !self.speaks(&addr) {
            return Err(DhtError::Protocol("unusable address"));
        }
        let (tx, rx) = oneshot::channel();
        let txn = {
            let mut p = self.pending.lock().unwrap();
            let mut t = self.next_txn();
            for _ in 0..8 {
                if !p.contains_key(&t) {
                    break;
                }
                t = self.next_txn();
            }
            if p.contains_key(&t) {
                return Err(DhtError::Protocol("too many queries in flight"));
            }
            p.insert(t, Pending { addr, tx });
            t
        };
        let pkt = encode_query(&txn, &self.id, &q);
        if let Err(e) = self.sock.send_to(&pkt, addr).await {
            self.pending.lock().unwrap().remove(&txn);
            return Err(e.into());
        }
        match tokio::time::timeout(self.cfg.query_timeout, rx).await {
            Ok(Ok(Ok(reply))) => {
                let known = {
                    let mut t = self.table.lock().unwrap();
                    t.insert(reply.id, addr);
                    t.len()
                };
                self.has_nodes.send_replace(true);
                if known >= K {
                    self.joined.send_replace(true);
                }
                Ok(reply)
            }
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(_)) => Err(DhtError::Closed),
            Err(_) => {
                self.pending.lock().unwrap().remove(&txn);
                self.table.lock().unwrap().failed(addr);
                Err(DhtError::Timeout)
            }
        }
    }

    /// Iterative Kademlia lookup converging on the `K` nodes closest to `target`.
    async fn lookup(
        self: &Arc<Self>,
        target: NodeId,
        want_peers: bool,
        found: Option<&mpsc::UnboundedSender<SocketAddr>>,
    ) -> Lookup {
        #[derive(PartialEq, Clone, Copy)]
        enum St {
            New,
            Inflight,
            Done,
            Failed,
        }
        struct Cand {
            id: NodeId,
            addr: SocketAddr,
            st: St,
            token: Option<Vec<u8>>,
        }
        // A lookup made while we are still joining would find nothing and give up at once. Wait for a first node,
        // then briefly for more: the first to answer is a bootstrap router, and those do not answer `get_peers`.
        // (`bootstrap` itself only does `find_node`, so it never waits here.)
        if want_peers && !self.cfg.bootstrap.is_empty() && !*self.joined.borrow() {
            let (mut first, mut joined) = (self.has_nodes.subscribe(), self.joined.subscribe());
            let mut down = self.shutdown.subscribe();
            let wait = async {
                let _ = tokio::time::timeout(2 * self.cfg.query_timeout, first.wait_for(|x| *x)).await;
                let _ = tokio::time::timeout(JOIN_GRACE, joined.wait_for(|x| *x)).await;
            };
            tokio::select! {
                _ = wait => {}
                _ = down.wait_for(|x| *x) => {}
            }
        }
        let mut cands: Vec<Cand> = self
            .table
            .lock()
            .unwrap()
            .closest(&target, 16)
            .into_iter()
            .map(|(id, addr)| Cand { id, addr, st: St::New, token: None })
            .collect();
        let mut peers: Vec<SocketAddr> = if want_peers { self.stored(&target) } else { Vec::new() };
        if let Some(tx) = found {
            peers.iter().for_each(|&p| {
                let _ = tx.send(p);
            });
        }
        let mut set: JoinSet<(SocketAddr, Result<Reply, DhtError>)> = JoinSet::new();
        let mut sent = 0;
        // when each outstanding query was sent
        let mut asked: HashMap<SocketAddr, tokio::time::Instant> = HashMap::new();
        loop {
            cands.sort_by_key(|c| xor(&c.id, &target));
            // only the K closest candidates that have not failed are worth asking
            let mut window = 0;
            let mut to_ask = Vec::new();
            let mut waiting = false; // one of the closest has not answered yet
            for (i, c) in cands.iter().enumerate() {
                if c.st == St::Failed {
                    continue;
                }
                window += 1;
                if window > K {
                    break;
                }
                if c.st == St::New {
                    to_ask.push(i);
                }
                waiting |= c.st != St::Done;
            }
            // the K closest have all answered: stragglers further out cannot change the result
            if window >= K && !waiting {
                break;
            }
            let now = tokio::time::Instant::now();
            let fresh = asked.values().filter(|&&t| now < t + SLOW_QUERY).count();
            for i in to_ask.into_iter().take(ALPHA.saturating_sub(fresh)) {
                if set.len() >= MAX_INFLIGHT || sent >= MAX_LOOKUP_QUERIES {
                    break;
                }
                asked.insert(cands[i].addr, now);
                cands[i].st = St::Inflight;
                sent += 1;
                let (inner, addr) = (self.clone(), cands[i].addr);
                set.spawn(async move {
                    let r = if want_peers {
                        inner.request(addr, Query::GetPeers(&target)).await
                    } else {
                        inner.request(addr, Query::FindNode(&target)).await
                    };
                    (addr, r)
                });
            }
            // wake for an answer, or when a query turns slow and frees a slot
            let turns_slow = asked.values().map(|&t| t + SLOW_QUERY).filter(|&t| t > now).min();
            let joined = tokio::select! {
                j = set.join_next() => j,
                _ = tokio::time::sleep_until(turns_slow.unwrap_or(now)), if turns_slow.is_some() => continue,
            };
            let Some(joined) = joined else { break };
            let Ok((addr, res)) = joined else { continue };
            asked.remove(&addr);
            let Some(c) = cands.iter_mut().find(|c| c.addr == addr) else { continue };
            match res {
                Ok(r) => {
                    c.st = St::Done;
                    c.token = r.token;
                    for v in r.values {
                        if peers.len() < 500 && !peers.contains(&v) {
                            peers.push(v);
                            if let Some(tx) = found {
                                let _ = tx.send(v);
                            }
                        }
                    }
                    for (id, a) in r.nodes {
                        if id != self.id && a != self.local && !cands.iter().any(|c| c.addr == a) && cands.len() < 256 {
                            cands.push(Cand { id, addr: a, st: St::New, token: None });
                        }
                    }
                }
                Err(_) => c.st = St::Failed,
            }
        }
        set.detach_all(); // let stragglers finish on their own: they clean up after themselves
        cands.sort_by_key(|c| xor(&c.id, &target));
        let closest = cands.into_iter().filter(|c| c.st == St::Done).take(K).map(|c| (c.addr, c.token)).collect();
        Lookup { peers, closest }
    }

    fn token_ok(&self, token: &[u8], ip: &IpAddr) -> bool {
        let s = self.secrets.lock().unwrap();
        token == token_for(&s.cur, ip) || token == token_for(&s.prev, ip)
    }

    /// Answer one incoming query; `None` = drop silently.
    fn answer(&self, from: SocketAddr, txn: &[u8], q: &[u8], a: &Value<'_>) -> Option<Vec<u8>> {
        let Some(their_id) = id_of(a) else { return Some(encode_error(txn, 203, "invalid node id")) };
        if their_id == self.id {
            return None;
        }
        if self.speaks(&from) {
            self.table.lock().unwrap().insert(their_id, from);
        }
        let me = &self.id;
        let nodes_for = |target: &NodeId| -> Vec<u8> {
            let mut b = Vec::with_capacity(K * (20 + compact_len(self.v6)));
            for (id, addr) in self.table.lock().unwrap().closest(target, K) {
                if id != their_id {
                    b.extend_from_slice(&id);
                    b.extend_from_slice(&compact(&addr));
                }
            }
            b
        };
        let nodes_key: &[u8] = if self.v6 { b"nodes6" } else { b"nodes" };
        match q {
            b"ping" => Some(encode_reply(txn, vec![(b"id", Value::Bytes(me))])),
            b"find_node" => {
                let Some(target) = a.get(b"target").and_then(Value::as_bytes).and_then(|t| <&NodeId>::try_from(t).ok())
                else {
                    return Some(encode_error(txn, 203, "bad target"));
                };
                let nodes = nodes_for(target);
                Some(encode_reply(txn, vec![(b"id", Value::Bytes(me)), (nodes_key, Value::Bytes(&nodes))]))
            }
            b"get_peers" => {
                let Some(hash) =
                    a.get(b"info_hash").and_then(Value::as_bytes).and_then(|t| <&NodeId>::try_from(t).ok())
                else {
                    return Some(encode_error(txn, 203, "bad info_hash"));
                };
                let token = token_for(&self.secrets.lock().unwrap().cur, &from.ip());
                let nodes = nodes_for(hash);
                // fewer of the longer ones, to keep the reply in one datagram
                let most = if self.v6 { 30 } else { 50 };
                let vals: Vec<Vec<u8>> = self.stored(hash).iter().take(most).map(compact).collect();
                let mut fields = vec![
                    (&b"id"[..], Value::Bytes(me)),
                    (nodes_key, Value::Bytes(&nodes)),
                    (b"token", Value::Bytes(&token)),
                ];
                if !vals.is_empty() {
                    fields.push((b"values", Value::List(vals.iter().map(|v| Value::Bytes(v)).collect())));
                }
                Some(encode_reply(txn, fields))
            }
            b"announce_peer" => {
                let hash = a.get(b"info_hash").and_then(Value::as_bytes).and_then(|t| <NodeId>::try_from(t).ok());
                let token = a.get(b"token").and_then(Value::as_bytes);
                let (Some(hash), Some(token)) = (hash, token) else {
                    return Some(encode_error(txn, 203, "missing info_hash or token"));
                };
                if !self.token_ok(token, &from.ip()) {
                    return Some(encode_error(txn, 203, "bad token"));
                }
                let implied = a.get(b"implied_port").and_then(Value::as_int) == Some(1);
                let port = if implied {
                    Some(from.port())
                } else {
                    a.get(b"port").and_then(Value::as_int).and_then(|p| u16::try_from(p).ok())
                };
                let Some(port) = port.filter(|p| *p != 0) else { return Some(encode_error(txn, 203, "bad port")) };
                let peer = SocketAddr::new(from.ip(), port);
                let mut s = self.store.lock().unwrap();
                if !s.contains_key(&hash) && s.len() >= self.cfg.max_stored_hashes {
                    return Some(encode_error(txn, 202, "server busy"));
                }
                let list = s.entry(hash).or_default();
                let now = Instant::now();
                if let Some(e) = list.iter_mut().find(|(p, _)| *p == peer) {
                    e.1 = now;
                } else {
                    if list.len() >= MAX_PEERS_PER_HASH {
                        let oldest = list.iter().enumerate().min_by_key(|(_, (_, t))| *t).map(|(i, _)| i).unwrap();
                        list.swap_remove(oldest);
                    }
                    list.push((peer, now));
                }
                Some(encode_reply(txn, vec![(b"id", Value::Bytes(me))]))
            }
            _ => Some(encode_error(txn, 204, "method unknown")),
        }
    }

    async fn handle_packet(&self, data: &[u8], from: SocketAddr) {
        let Ok(v) = bencode::decode(data) else { return };
        let (Some(y), Some(t)) = (v.get(b"y").and_then(Value::as_bytes), v.get(b"t").and_then(Value::as_bytes)) else {
            return;
        };
        if t.len() > 16 {
            return;
        }
        match y {
            b"q" => {
                let (Some(q), Some(a)) = (v.get(b"q").and_then(Value::as_bytes), v.get(b"a")) else { return };
                if a.as_dict().is_none() {
                    return;
                }
                if let Some(reply) = self.answer(from, t, q, a) {
                    let _ = self.sock.send_to(&reply, from).await;
                }
            }
            b"r" | b"e" => {
                let Ok(key) = <[u8; 2]>::try_from(t) else { return };
                let mut p = self.pending.lock().unwrap();
                // only the node we asked may answer
                if p.get(&key).is_none_or(|x| x.addr != from) {
                    return;
                }
                let waiter = p.remove(&key).unwrap();
                drop(p);
                let result = if y == b"r" {
                    match v.get(b"r") {
                        Some(r) => parse_reply(r, self.v6).and_then(|r| {
                            if r.id == self.id {
                                Err(DhtError::Protocol("reply claims our own id"))
                            } else {
                                Ok(r)
                            }
                        }),
                        None => Err(DhtError::Protocol("reply without body")),
                    }
                } else {
                    let (code, msg) = v
                        .get(b"e")
                        .and_then(Value::as_list)
                        .map(|l| {
                            (
                                l.first().and_then(Value::as_int).unwrap_or(0),
                                l.get(1)
                                    .and_then(Value::as_bytes)
                                    .map(|b| {
                                        String::from_utf8_lossy(b)
                                            .chars()
                                            .filter(|&c| crate::printable(c))
                                            .take(100)
                                            .collect()
                                    })
                                    .unwrap_or_default(),
                            )
                        })
                        .unwrap_or((0, String::new()));
                    Err(DhtError::Remote(code, msg))
                };
                let _ = waiter.tx.send(result);
            }
            _ => {}
        }
    }
}

async fn recv_loop(inner: Arc<Inner>, mut shared: Option<mpsc::Receiver<(Vec<u8>, SocketAddr)>>) {
    if let Some(rx) = shared.as_mut() {
        // somebody else owns the socket and forwards our share of it
        let mut down = inner.shutdown.subscribe();
        loop {
            let (data, from) = tokio::select! {
                p = rx.recv() => match p { Some(p) => p, None => return },
                _ = down.wait_for(|s| *s) => return,
            };
            if data.len() <= 8192 {
                inner.handle_packet(&data, from).await;
            }
        }
    }
    let mut buf = vec![0u8; MAX_PACKET];
    let mut down = inner.shutdown.subscribe();
    let mut errors = 0u32;
    loop {
        let r = tokio::select! {
            r = inner.sock.recv_from(&mut buf) => r,
            _ = down.wait_for(|s| *s) => return,
        };
        match r {
            Ok((n, from)) => {
                errors = 0;
                // a packet that is not a query/reply fits in far less than this; skip the parse for absurd sizes
                if n <= 8192 {
                    inner.handle_packet(&buf[..n], from).await;
                }
            }
            // Windows reports an earlier ICMP "port unreachable" as a read error on the shared socket: ignore it
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
            Err(_) => {
                // a persistent failure must not become a busy loop, but isolated errors cost nothing
                errors += 1;
                if errors > 8 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    }
}

async fn maintenance(inner: Arc<Inner>) {
    let mut down = inner.shutdown.subscribe();
    let mut round = 0u32;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(inner.cfg.maintenance_interval) => {}
            _ = down.wait_for(|s| *s) => return,
        }
        round += 1;
        {
            let mut s = inner.secrets.lock().unwrap();
            if s.rotated.elapsed() >= TOKEN_ROTATE {
                s.prev = s.cur;
                s.cur = random_20();
                s.rotated = Instant::now();
            }
        }
        {
            let now = Instant::now();
            let mut st = inner.store.lock().unwrap();
            st.retain(|_, v| {
                v.retain(|(_, t)| now.duration_since(*t) < PEER_TTL);
                !v.is_empty()
            });
        }
        if inner.table.lock().unwrap().len() < K && !inner.cfg.bootstrap.is_empty() {
            let d = Dht { inner: inner.clone() };
            d.bootstrap().await;
        } else if round.is_multiple_of(15) {
            inner.lookup(random_20(), false, None).await; // keep far buckets alive
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> NodeId {
        let mut i = [0u8; 20];
        i[19] = n;
        i
    }
    fn addr(n: u8) -> SocketAddr {
        format!("10.0.0.{n}:6881").parse().unwrap()
    }

    #[test]
    fn distance_and_prefix() {
        assert_eq!(leading_zeros(&[0; 20]), 160);
        let mut d = [0u8; 20];
        d[0] = 0x80;
        assert_eq!(leading_zeros(&d), 0);
        d[0] = 0;
        d[2] = 0x10;
        assert_eq!(leading_zeros(&d), 19);
        assert_eq!(xor(&id(5), &id(3)), id(6));
    }

    #[test]
    fn table_orders_by_distance_and_caps_buckets() {
        let mut t = Table::new([0; 20], false);
        for n in 1..=30u8 {
            t.insert(id(n), addr(n));
        }
        let c = t.closest(&id(1), 5);
        assert_eq!(c[0].0, id(1));
        assert_eq!(c.len(), 5);
        let d: Vec<_> = c.iter().map(|(i, _)| xor(i, &id(1))).collect();
        assert!(d.windows(2).all(|w| w[0] <= w[1]));
        // ids 16..=30 share a bucket (prefix 155): at most K of those are kept, the first ones win
        assert_eq!((16..=30).filter(|n| t.buckets.iter().flatten().any(|x| x.id == id(*n))).count(), K);
        t.insert([0; 20], addr(99)); // our own id is never stored
        assert!(!t.buckets.iter().flatten().any(|x| x.id == [0; 20]));
    }

    #[test]
    fn table_rejects_address_reuse_and_evicts_only_dead_nodes() {
        let mut t = Table::new([0; 20], false);
        t.insert(id(200), addr(1));
        t.insert(id(201), addr(1)); // same address, different id
        assert_eq!(t.len(), 1);
        t.insert(id(202), "0.0.0.0:5".parse().unwrap());
        t.insert(id(203), "1.2.3.4:0".parse().unwrap());
        assert_eq!(t.len(), 1);
        // fill a bucket, then a newcomer only gets in once somebody has failed twice
        let mut t = Table::new([0; 20], false);
        for n in 128..128 + K as u8 {
            t.insert(id(n), addr(n));
        }
        t.insert(id(250), addr(250));
        assert!(!t.buckets.iter().flatten().any(|x| x.id == id(250)));
        t.failed(addr(128));
        t.failed(addr(128));
        t.insert(id(250), addr(250));
        assert!(t.buckets.iter().flatten().any(|x| x.id == id(250)));
        t.failed(addr(250));
        t.failed(addr(250));
        t.failed(addr(250));
        assert!(!t.buckets.iter().flatten().any(|x| x.id == id(250)), "three strikes removes a node");
    }

    #[test]
    fn query_encoding_is_canonical_bencode() {
        let me = [7u8; 20];
        let q = encode_query(b"aa", &me, &Query::Ping);
        let mut want = b"d1:ad2:id20:".to_vec();
        want.extend_from_slice(&me);
        want.extend_from_slice(b"e1:q4:ping1:t2:aa1:y1:qe");
        assert_eq!(q, want);
        let h = [9u8; 20];
        let a = encode_query(b"zz", &me, &Query::Announce { info_hash: &h, port: 6881, token: b"tok" });
        let v = bencode::decode(&a).unwrap();
        assert_eq!(v.get(b"q").unwrap().as_bytes(), Some(&b"announce_peer"[..]));
        let args = v.get(b"a").unwrap();
        assert_eq!(args.get(b"port").unwrap().as_int(), Some(6881));
        assert_eq!(args.get(b"implied_port").unwrap().as_int(), Some(0));
        assert_eq!(args.get(b"token").unwrap().as_bytes(), Some(&b"tok"[..]));
        assert_eq!(bencode::encode(&v), a, "keys are sorted, so re-encoding is identical");
    }

    #[test]
    fn reply_parsing_is_defensive() {
        let mut nodes = Vec::new();
        for n in 1..=3u8 {
            nodes.extend_from_slice(&id(n));
            nodes.extend_from_slice(&[1, 2, 3, n, 0x1a, 0xe1]);
        }
        nodes.extend_from_slice(&[0; 10]); // trailing partial entry
        let mut raw = b"d2:id20:".to_vec();
        raw.extend_from_slice(&[5; 20]);
        raw.extend_from_slice(b"5:nodes");
        raw.extend_from_slice(format!("{}:", nodes.len()).as_bytes());
        raw.extend_from_slice(&nodes);
        raw.extend_from_slice(b"6:valuesl6:");
        raw.extend_from_slice(&[9, 9, 9, 9, 0, 80]);
        raw.extend_from_slice(b"3:abc6:");
        raw.extend_from_slice(&[0, 0, 0, 0, 0, 80]);
        raw.extend_from_slice(b"e5:token2:hie");
        let v = bencode::decode(&raw).unwrap();
        let r = parse_reply(&v, false).unwrap();
        assert_eq!(r.nodes.len(), 3);
        assert_eq!(r.values, vec!["9.9.9.9:80".parse::<SocketAddr>().unwrap()]);
        assert_eq!(r.token.as_deref(), Some(&b"hi"[..]));
        assert!(parse_reply(&bencode::decode(b"d2:id3:abce").unwrap(), false).is_err());
        assert!(parse_reply(&bencode::decode(b"de").unwrap(), false).is_err());
    }

    #[test]
    fn tokens_are_bound_to_ip_and_secret() {
        let (a, b) = ([1u8; 20], [2u8; 20]);
        let ip1: IpAddr = "1.2.3.4".parse().unwrap();
        let ip2: IpAddr = "1.2.3.5".parse().unwrap();
        assert_eq!(token_for(&a, &ip1), token_for(&a, &ip1));
        assert_ne!(token_for(&a, &ip1), token_for(&a, &ip2));
        assert_ne!(token_for(&a, &ip1), token_for(&b, &ip1));
    }

    #[test]
    fn random_ids_differ() {
        let ids: std::collections::HashSet<_> = (0..64).map(|_| random_20()).collect();
        assert_eq!(ids.len(), 64);
    }
}
