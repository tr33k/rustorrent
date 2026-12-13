//! uTP, the Micro Transport Protocol ([BEP 29](https://www.bittorrent.org/beps/bep_0029.html)): a reliable,
//! ordered byte stream over UDP with delay-based congestion control (LEDBAT).
//!
//! Why it exists: most peers sit behind NAT, and UDP traverses NAT far better than TCP; many peers (and ISPs
//! that shape TCP) only reach each other this way. LEDBAT also yields to other traffic, so a download does not
//! fill the router's queue and ruin the rest of the household's connection.
//!
//! The pieces:
//!
//! * [`parse`] / [`encode`]: the 20-byte header, the selective-ack extension, and the payload.
//! * [`UtpSocket`]: owns one UDP socket, routes datagrams to connections by `(peer, connection id)`, accepts
//!   incoming connections and opens outgoing ones. It can share the socket with the DHT (a DHT packet is bencode
//!   and starts with `d`, a uTP packet starts with `0x01`..`0x41`).
//! * [`UtpStream`]: one connection, usable anywhere an `AsyncRead + AsyncWrite` is.
//! * Each connection runs as its own task that owns all protocol state: sequence numbers, the retransmission
//!   queue, the reordering buffer, round-trip estimation, and the congestion window.
//!
//! Congestion control. The window grows while our packets' one-way delay (measured against the lowest delay seen
//! in the last two minutes) stays under a target (100 ms), shrinks when it exceeds it, halves on loss, and
//! collapses to one packet on a timeout. A fresh connection starts in slow start. Loss is detected by three
//! duplicate acks, by selective acks showing three later packets arrived, and by a retransmission timeout.
//!
//! Not done: path-MTU discovery (packets are a fixed [`UtpConfig::mtu`]), pacing, and uTP over IPv6 has only
//! been type-checked, not exercised.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::time::Instant;

use crate::dht::random_20;

/// Bytes in the fixed header.
pub const HEADER_LEN: usize = 20;
const VERSION: u8 = 1;
/// How many unacknowledged packets may be outstanding, whatever the window says.
const MAX_INFLIGHT: usize = 2048;
/// A packet retransmitted this many times (with a doubling timeout) ends the connection.
const MAX_TRANSMISSIONS: u32 = 7;
/// Out-of-order packets further ahead than this are dropped.
const REORDER_WINDOW: u16 = 512;
/// The selective-ack bitmask covers at most this many bytes (8 packets each).
const MAX_SACK_BYTES: usize = 32;

// ------------------------------------------------------------------ packets

/// The packet type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Payload.
    Data,
    /// The sender is done sending; consumes a sequence number.
    Fin,
    /// An acknowledgement without payload.
    State,
    /// Abort the connection.
    Reset,
    /// Open a connection.
    Syn,
}

impl Kind {
    fn num(self) -> u8 {
        match self {
            Kind::Data => 0,
            Kind::Fin => 1,
            Kind::State => 2,
            Kind::Reset => 3,
            Kind::Syn => 4,
        }
    }
    fn from_num(n: u8) -> Option<Kind> {
        Some(match n {
            0 => Kind::Data,
            1 => Kind::Fin,
            2 => Kind::State,
            3 => Kind::Reset,
            4 => Kind::Syn,
            _ => return None,
        })
    }
}

/// The fixed header of every packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    /// Identifies the connection to the receiver (see [`UtpSocket`] for who uses which id).
    pub conn_id: u16,
    /// Sender's clock, microseconds (wraps; only differences mean anything).
    pub timestamp: u32,
    /// How long the last packet we received from the other side took to arrive, by our clock minus theirs.
    pub timestamp_diff: u32,
    /// Bytes the sender can still accept.
    pub wnd_size: u32,
    pub seq_nr: u16,
    /// The last in-order packet the sender has received.
    pub ack_nr: u16,
}

/// A packet taken apart; the slices borrow from the datagram.
#[derive(Debug, PartialEq, Eq)]
pub struct Parsed<'a> {
    pub header: Header,
    /// The selective-ack bitmask (empty when absent). Bit `i` (least significant first) says the packet
    /// `ack_nr + 2 + i` has arrived.
    pub sack: &'a [u8],
    pub payload: &'a [u8],
}

/// Decode a datagram. `None` for anything that is not a well-formed uTP packet.
pub fn parse(buf: &[u8]) -> Option<Parsed<'_>> {
    if buf.len() < HEADER_LEN || buf[0] & 0x0f != VERSION {
        return None;
    }
    let kind = Kind::from_num(buf[0] >> 4)?;
    let mut ext = buf[1];
    let mut at = HEADER_LEN;
    let mut sack: &[u8] = &[];
    while ext != 0 {
        if at + 2 > buf.len() {
            return None;
        }
        let next = buf[at];
        let len = buf[at + 1] as usize;
        if len == 0 || at + 2 + len > buf.len() {
            return None;
        }
        if ext == 1 {
            sack = &buf[at + 2..at + 2 + len];
        }
        ext = next;
        at += 2 + len;
    }
    let be16 = |i: usize| u16::from_be_bytes([buf[i], buf[i + 1]]);
    let be32 = |i: usize| u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
    Some(Parsed {
        header: Header {
            kind,
            conn_id: be16(2),
            timestamp: be32(4),
            timestamp_diff: be32(8),
            wnd_size: be32(12),
            seq_nr: be16(16),
            ack_nr: be16(18),
        },
        sack,
        payload: &buf[at..],
    })
}

/// Write a packet into `out` (cleared first). `sack` is the bitmask, empty for none; its length must be a
/// multiple of 4 and at most 255.
pub fn encode(h: &Header, sack: &[u8], payload: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.push((h.kind.num() << 4) | VERSION);
    out.push(u8::from(!sack.is_empty()));
    out.extend_from_slice(&h.conn_id.to_be_bytes());
    out.extend_from_slice(&h.timestamp.to_be_bytes());
    out.extend_from_slice(&h.timestamp_diff.to_be_bytes());
    out.extend_from_slice(&h.wnd_size.to_be_bytes());
    out.extend_from_slice(&h.seq_nr.to_be_bytes());
    out.extend_from_slice(&h.ack_nr.to_be_bytes());
    if !sack.is_empty() {
        out.push(0);
        out.push(sack.len() as u8);
        out.extend_from_slice(sack);
    }
    out.extend_from_slice(payload);
}

/// `a` comes before `b` on the 16-bit sequence circle.
fn seq_lt(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) < 0
}
fn seq_le(a: u16, b: u16) -> bool {
    a == b || seq_lt(a, b)
}

/// Smaller of two wrapping 32-bit delay readings (clocks of the two sides are unrelated, so values wrap).
fn wrap_min(a: u32, b: u32) -> u32 {
    if (a.wrapping_sub(b) as i32) < 0 {
        a
    } else {
        b
    }
}

/// Resolves once shutdown was signalled (a helper because the guard `wait_for` returns must not live across awaits).
async fn stopped(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|d| *d).await;
}

fn clock_us() -> u32 {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_micros() as u32
}

fn random_u16() -> u16 {
    let r = random_20();
    u16::from_le_bytes([r[0], r[1]])
}

// ------------------------------------------------------------------ configuration

/// Tunables. The defaults are right for the internet.
#[derive(Debug, Clone)]
pub struct UtpConfig {
    /// Largest datagram sent, header included. Default 1400, which fits an IPv4 path MTU of 1500 with room for
    /// tunnels.
    pub mtu: usize,
    /// Floor for the retransmission timeout. Default 500 ms.
    pub min_rto: Duration,
    /// Retransmission timeout before the first round-trip sample. Default 1 s.
    pub initial_rto: Duration,
    /// Queuing delay the congestion controller aims for. Default 100 ms.
    pub target_delay: Duration,
    /// Receive buffer per connection (also the advertised window), bytes. Default 1 MiB.
    pub recv_buffer: usize,
    /// Send buffer per connection, bytes. Default 1 MiB.
    pub send_buffer: usize,
    /// Connections beyond this are answered with a reset. Default 2048.
    pub max_connections: usize,
    /// Connections accepted but not yet picked up by [`UtpSocket::accept`]. Default 64.
    pub accept_backlog: usize,
    /// How long a finished connection keeps answering retransmitted packets. Default 1 s.
    pub linger: Duration,
}

impl Default for UtpConfig {
    fn default() -> Self {
        UtpConfig {
            mtu: 1400,
            min_rto: Duration::from_millis(500),
            initial_rto: Duration::from_secs(1),
            target_delay: Duration::from_millis(100),
            recv_buffer: 1 << 20,
            send_buffer: 1 << 20,
            max_connections: 2048,
            accept_backlog: 64,
            linger: Duration::from_secs(1),
        }
    }
}

// ------------------------------------------------------------------ the stream handed to the application

/// State shared between the application's [`UtpStream`] and the connection's task.
struct Shared {
    rx: VecDeque<u8>,
    /// The peer sent FIN and everything before it was delivered.
    rx_eof: bool,
    tx: VecDeque<u8>,
    /// The application finished writing (shutdown or drop): send the rest, then FIN.
    tx_shutdown: bool,
    /// The application dropped its stream: discard what arrives, finish up, go away.
    abandoned: bool,
    /// The application stopped waiting for the connection to open.
    aborted: bool,
    err: Option<io::ErrorKind>,
    /// The task has ended.
    finished: bool,
    reader: Option<Waker>,
    writer: Option<Waker>,
}

struct Link {
    shared: Mutex<Shared>,
    /// Application to task: data written, data read (window opened), shutdown, abort.
    wake: Notify,
    tx_cap: usize,
}

impl Link {
    fn new(tx_cap: usize) -> Arc<Link> {
        Arc::new(Link {
            shared: Mutex::new(Shared {
                rx: VecDeque::new(),
                rx_eof: false,
                tx: VecDeque::new(),
                tx_shutdown: false,
                abandoned: false,
                aborted: false,
                err: None,
                finished: false,
                reader: None,
                writer: None,
            }),
            wake: Notify::new(),
            tx_cap,
        })
    }
}

/// One uTP connection. Reads and writes like a TCP stream; dropping it closes the connection after the data
/// already written has been delivered.
pub struct UtpStream {
    link: Arc<Link>,
    peer: SocketAddr,
}

impl UtpStream {
    /// The other end.
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer
    }
}

impl Drop for UtpStream {
    fn drop(&mut self) {
        {
            let mut s = self.link.shared.lock().unwrap();
            s.abandoned = true;
            s.tx_shutdown = true;
        }
        self.link.wake.notify_one();
    }
}

impl AsyncRead for UtpStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let mut s = self.link.shared.lock().unwrap();
        if !s.rx.is_empty() {
            let n = s.rx.len().min(buf.remaining());
            let (a, b) = s.rx.as_slices();
            let first = a.len().min(n);
            buf.put_slice(&a[..first]);
            if n > first {
                buf.put_slice(&b[..n - first]);
            }
            s.rx.drain(..n);
            drop(s);
            self.link.wake.notify_one(); // the window may have opened
            return Poll::Ready(Ok(()));
        }
        if let Some(k) = s.err {
            return Poll::Ready(Err(k.into()));
        }
        if s.rx_eof {
            return Poll::Ready(Ok(()));
        }
        s.reader = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl AsyncWrite for UtpStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        let mut s = self.link.shared.lock().unwrap();
        if let Some(k) = s.err {
            return Poll::Ready(Err(k.into()));
        }
        if s.tx_shutdown {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let room = self.link.tx_cap.saturating_sub(s.tx.len());
        if room == 0 {
            s.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = room.min(data.len());
        s.tx.extend(&data[..n]);
        drop(s);
        self.link.wake.notify_one();
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.link.shared.lock().unwrap().tx_shutdown = true;
        self.link.wake.notify_one();
        Poll::Ready(Ok(()))
    }
}

// ------------------------------------------------------------------ the socket

/// A datagram routed to a connection.
struct Inbound {
    header: Header,
    sack: Vec<u8>,
    payload: Vec<u8>,
}

type Key = (SocketAddr, u16);

struct Mux {
    sock: Arc<UdpSocket>,
    cfg: Arc<UtpConfig>,
    conns: Mutex<HashMap<Key, mpsc::Sender<Inbound>>>,
    accept: mpsc::Sender<(UtpStream, SocketAddr)>,
    shutdown: watch::Sender<bool>,
}

/// A UDP socket speaking uTP. Cheap to share (it is an `Arc` inside).
pub struct UtpSocket {
    mux: Arc<Mux>,
    accept: tokio::sync::Mutex<mpsc::Receiver<(UtpStream, SocketAddr)>>,
}

impl UtpSocket {
    /// Bind a new UDP socket. `buffer` is the OS socket buffer size (0 leaves the default); uTP bursts need more
    /// than the few tens of KiB some systems give by default.
    pub async fn bind(addr: SocketAddr, cfg: UtpConfig, buffer: usize) -> io::Result<UtpSocket> {
        let sock = bind_udp(addr, buffer)?;
        Ok(UtpSocket::new(Arc::new(sock), cfg, None))
    }

    /// Run uTP over an existing socket. Datagrams that are not uTP and look like DHT traffic (bencode, first
    /// byte `d`) go to `dht`, which lets the two share one UDP port.
    pub fn new(sock: Arc<UdpSocket>, cfg: UtpConfig, dht: Option<mpsc::Sender<(Vec<u8>, SocketAddr)>>) -> UtpSocket {
        let (accept, accepted) = mpsc::channel(cfg.accept_backlog.max(1));
        let mux = Arc::new(Mux {
            sock,
            cfg: Arc::new(cfg),
            conns: Mutex::new(HashMap::new()),
            accept,
            shutdown: watch::channel(false).0,
        });
        tokio::spawn(recv_loop(mux.clone(), dht));
        UtpSocket { mux, accept: tokio::sync::Mutex::new(accepted) }
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.mux.sock.local_addr()
    }

    /// Number of connections currently open (or lingering).
    pub fn connections(&self) -> usize {
        self.mux.conns.lock().unwrap().len()
    }

    /// Wait for the next incoming connection.
    pub async fn accept(&self) -> io::Result<(UtpStream, SocketAddr)> {
        let mut rx = self.accept.lock().await;
        let mut down = self.mux.shutdown.subscribe();
        tokio::select! {
            r = rx.recv() => r.ok_or_else(|| io::ErrorKind::ConnectionAborted.into()),
            () = stopped(&mut down) => Err(io::ErrorKind::ConnectionAborted.into()),
        }
    }

    /// Open a connection. Fails with `TimedOut` if the peer does not answer within `timeout`.
    pub async fn connect(&self, addr: SocketAddr, timeout: Duration) -> io::Result<UtpStream> {
        let (tx, rx) = oneshot::channel();
        let mut recv_id = random_u16();
        {
            let conns = self.mux.conns.lock().unwrap();
            while conns.contains_key(&(addr, recv_id)) {
                recv_id = recv_id.wrapping_add(1);
            }
        }
        let link = self.mux.start(addr, Role::Initiator { recv_id }, Some(tx));
        let mut guard = AbortOnDrop(Some(link.clone()));
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(()))) => {
                guard.0 = None;
                Ok(UtpStream { link, peer: addr })
            }
            Ok(Ok(Err(kind))) => Err(kind.into()),
            Ok(Err(_)) => Err(io::ErrorKind::ConnectionAborted.into()),
            Err(_) => Err(io::ErrorKind::TimedOut.into()),
        }
    }

    /// Stop the receive loop and end every connection.
    pub fn shutdown(&self) {
        self.mux.shutdown.send_replace(true);
    }
}

impl Drop for UtpSocket {
    fn drop(&mut self) {
        self.mux.shutdown.send_replace(true);
    }
}

/// Cancels a connection attempt whose future was dropped before it finished.
struct AbortOnDrop(Option<Arc<Link>>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(l) = self.0.take() {
            l.shared.lock().unwrap().aborted = true;
            l.wake.notify_one();
        }
    }
}

/// A non-blocking UDP socket with big buffers.
pub fn bind_udp(addr: SocketAddr, buffer: usize) -> io::Result<UdpSocket> {
    bind(addr, buffer, false)
}

/// [`bind_udp`] where an IPv6 address takes IPv6 only, leaving the same port free for an IPv4 socket.
pub fn bind_udp_one_family(addr: SocketAddr, buffer: usize) -> io::Result<UdpSocket> {
    bind(addr, buffer, true)
}

fn bind(addr: SocketAddr, buffer: usize, one_family: bool) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if one_family && addr.is_ipv6() {
        s.set_only_v6(true)?;
    }
    if buffer > 0 {
        s.set_recv_buffer_size(buffer).ok();
        s.set_send_buffer_size(buffer).ok();
    }
    s.bind(&addr.into())?;
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s.into())
}

enum Role {
    Initiator { recv_id: u16 },
    Responder { syn: Header },
}

impl Mux {
    /// Create a connection and its task; returns the application's side.
    fn start(
        self: &Arc<Mux>,
        peer: SocketAddr,
        role: Role,
        connected: Option<oneshot::Sender<Result<(), io::ErrorKind>>>,
    ) -> Arc<Link> {
        let link = Link::new(self.cfg.send_buffer);
        let (tx, rx) = mpsc::channel(2048);
        let (recv_id, send_id, seq_nr, ack_nr, state) = match role {
            Role::Initiator { recv_id } => (recv_id, recv_id.wrapping_add(1), 1, 0, St::SynSent),
            Role::Responder { syn } => (syn.conn_id.wrapping_add(1), syn.conn_id, random_u16(), syn.seq_nr, St::Open),
        };
        self.conns.lock().unwrap().insert((peer, recv_id), tx);
        let mss = self.cfg.mtu.saturating_sub(HEADER_LEN).max(64);
        let conn = Conn {
            sock: self.sock.clone(),
            peer,
            cfg: self.cfg.clone(),
            link: link.clone(),
            inbox: rx,
            mux: self.clone(),
            recv_id,
            send_id,
            seq_nr,
            ack_nr,
            state,
            connected,
            mss,
            inflight: VecDeque::new(),
            cur_window: 0,
            max_window: (10 * mss) as f64,
            ssthresh: f64::MAX,
            peer_wnd: self.cfg.recv_buffer as u32,
            srtt: None,
            rttvar: 0.0,
            rto: self.cfg.initial_rto,
            reply_micro: 0,
            base: DelayBase::new(),
            our_delay: 0,
            reorder: HashMap::new(),
            unacked_rx: 0,
            ack_deadline: None,
            last_ack: ack_nr,
            dup_acks: 0,
            last_loss: None,
            fin_sent: false,
            lingering: None,
            probe_at: None,
            last_adv: 0,
            syn_tries: 0,
            buf: Vec::with_capacity(self.cfg.mtu + 40),
        };
        let down = self.shutdown.subscribe();
        tokio::spawn(conn.run(down, (peer, recv_id)));
        link
    }
}

async fn recv_loop(mux: Arc<Mux>, dht: Option<mpsc::Sender<(Vec<u8>, SocketAddr)>>) {
    let mut buf = vec![0u8; 65536];
    let mut down = mux.shutdown.subscribe();
    let mut errors = 0u32;
    loop {
        let r = tokio::select! {
            r = mux.sock.recv_from(&mut buf) => r,
            () = stopped(&mut down) => return,
        };
        let (n, from) = match r {
            Ok(x) => {
                errors = 0;
                x
            }
            // Windows reports an earlier ICMP "port unreachable" as a read error on the socket: ignore it
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => continue,
            Err(_) => {
                errors += 1;
                if errors > 8 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                continue;
            }
        };
        let data = &buf[..n];
        if data.first() == Some(&b'd') {
            if let Some(d) = &dht {
                let _ = d.try_send((data.to_vec(), from));
            }
            continue;
        }
        let Some(p) = parse(data) else { continue };
        let h = p.header;
        let target = mux.conns.lock().unwrap().get(&(from, h.conn_id)).cloned();
        if let Some(tx) = target {
            // a full queue is dropped like any lost datagram
            let _ = tx.try_send(Inbound { header: h, sack: p.sack.to_vec(), payload: p.payload.to_vec() });
            continue;
        }
        match h.kind {
            Kind::Syn => {
                // a retransmitted SYN for a connection we already have: the connection answers it
                let dup = mux.conns.lock().unwrap().get(&(from, h.conn_id.wrapping_add(1))).cloned();
                if let Some(tx) = dup {
                    let _ = tx.try_send(Inbound { header: h, sack: Vec::new(), payload: Vec::new() });
                    continue;
                }
                let full = mux.conns.lock().unwrap().len() >= mux.cfg.max_connections || mux.accept.capacity() == 0;
                if full {
                    send_reset(&mux.sock, from, h.conn_id, h.seq_nr).await;
                    continue;
                }
                let link = mux.start(from, Role::Responder { syn: h }, None);
                if mux.accept.try_send((UtpStream { link, peer: from }, from)).is_err() {
                    // nobody is accepting: the dropped stream makes the connection close itself
                }
            }
            // data for a connection we no longer know: tell the sender to stop
            Kind::Data => send_reset(&mux.sock, from, h.conn_id, h.seq_nr).await,
            _ => {}
        }
    }
}

async fn send_reset(sock: &UdpSocket, to: SocketAddr, conn_id: u16, ack: u16) {
    let h = Header {
        kind: Kind::Reset,
        conn_id,
        timestamp: clock_us(),
        timestamp_diff: 0,
        wnd_size: 0,
        seq_nr: random_u16(),
        ack_nr: ack,
    };
    let mut out = Vec::new();
    encode(&h, &[], &[], &mut out);
    let _ = sock.send_to(&out, to).await;
}

// ------------------------------------------------------------------ delay bookkeeping

/// The lowest one-way delay seen over the last two minutes: the baseline that queuing delay is measured from.
struct DelayBase {
    buckets: [Option<u32>; 12],
    idx: usize,
    rotated: Instant,
}

impl DelayBase {
    fn new() -> Self {
        DelayBase { buckets: [None; 12], idx: 0, rotated: Instant::now() }
    }
    fn update(&mut self, sample: u32, now: Instant) {
        while now.duration_since(self.rotated) >= Duration::from_secs(10) {
            self.rotated += Duration::from_secs(10);
            self.idx = (self.idx + 1) % self.buckets.len();
            self.buckets[self.idx] = None;
        }
        let b = &mut self.buckets[self.idx];
        *b = Some(b.map_or(sample, |m| wrap_min(m, sample)));
    }
    fn min(&self) -> Option<u32> {
        self.buckets.iter().flatten().copied().reduce(wrap_min)
    }
}

// ------------------------------------------------------------------ one connection

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum St {
    SynSent,
    Open,
}

/// A packet sent and not yet acknowledged.
struct Out {
    seq: u16,
    kind: Kind,
    data: Vec<u8>,
    sent: Instant,
    transmissions: u32,
    /// The peer has it (by selective ack) though earlier packets are still missing.
    sacked: bool,
    /// Believed lost; waiting for window space to be sent again.
    lost: bool,
}

impl Out {
    /// Counts against the congestion window: in the network, as far as we know.
    fn in_network(&self) -> bool {
        !self.sacked && !self.lost
    }
}

struct Conn {
    sock: Arc<UdpSocket>,
    peer: SocketAddr,
    cfg: Arc<UtpConfig>,
    link: Arc<Link>,
    inbox: mpsc::Receiver<Inbound>,
    mux: Arc<Mux>,
    /// Packets addressed to us carry this id.
    recv_id: u16,
    /// Packets we send carry this id.
    send_id: u16,
    /// The sequence number the next new packet gets.
    seq_nr: u16,
    /// The last in-order packet received.
    ack_nr: u16,
    state: St,
    connected: Option<oneshot::Sender<Result<(), io::ErrorKind>>>,
    mss: usize,

    inflight: VecDeque<Out>,
    /// Payload bytes in the network.
    cur_window: usize,
    max_window: f64,
    ssthresh: f64,
    peer_wnd: u32,

    srtt: Option<f64>,
    rttvar: f64,
    rto: Duration,
    /// Echoed to the peer: how late its last packet arrived (our clock minus its clock).
    reply_micro: u32,
    base: DelayBase,
    /// Latest estimate of the delay our packets suffer, microseconds above the baseline.
    our_delay: u32,

    reorder: HashMap<u16, (Kind, Vec<u8>)>,
    /// Data packets received since we last sent anything that acknowledges them.
    unacked_rx: u32,
    ack_deadline: Option<Instant>,
    last_ack: u16,
    dup_acks: u32,
    last_loss: Option<Instant>,
    fin_sent: bool,
    lingering: Option<Instant>,
    probe_at: Option<Instant>,
    last_adv: u32,
    syn_tries: u32,
    buf: Vec<u8>,
}

type Fail = io::ErrorKind;

impl Conn {
    async fn run(mut self, mut down: watch::Receiver<bool>, key: Key) {
        let r = self.drive(&mut down).await;
        {
            let mut s = self.link.shared.lock().unwrap();
            s.finished = true;
            match r {
                Ok(()) => s.rx_eof = true,
                Err(k) => s.err = Some(k),
            }
            if let Some(w) = s.reader.take() {
                w.wake();
            }
            if let Some(w) = s.writer.take() {
                w.wake();
            }
        }
        if let Some(c) = self.connected.take() {
            let _ = c.send(Err(r.err().unwrap_or(io::ErrorKind::ConnectionAborted)));
        }
        self.mux.conns.lock().unwrap().remove(&key);
    }

    async fn drive(&mut self, down: &mut watch::Receiver<bool>) -> Result<(), Fail> {
        if self.state == St::SynSent {
            self.send_syn().await;
        } else {
            self.send_state().await; // we are the side that was connected to: answer the SYN
        }
        loop {
            if self.link.shared.lock().unwrap().aborted {
                return Err(io::ErrorKind::ConnectionAborted);
            }
            if self.state == St::Open {
                self.pump().await?;
            }
            if self.finished_exchange() {
                let until = *self.lingering.get_or_insert_with(|| Instant::now() + self.cfg.linger);
                if Instant::now() >= until {
                    return Ok(());
                }
            }
            let wake_at = self.next_deadline();
            tokio::select! {
                p = self.inbox.recv() => {
                    let Some(p) = p else { return Err(io::ErrorKind::ConnectionAborted) };
                    self.on_packet(p).await?;
                    while let Ok(p) = self.inbox.try_recv() {
                        self.on_packet(p).await?;
                    }
                }
                () = self.link.wake.notified() => {}
                () = tokio::time::sleep_until(wake_at) => self.on_timer().await?,
                () = stopped(down) => {
                    // the socket is closing: say so, or an idle peer only finds out when it times out
                    if self.state == St::Open {
                        self.transmit(Kind::Reset, self.seq_nr, &[]).await;
                    }
                    return Err(io::ErrorKind::ConnectionAborted);
                }
            }
        }
    }

    /// Both directions are done: we sent FIN and it is acknowledged, and either the peer's FIN arrived or
    /// nobody is reading any more.
    fn finished_exchange(&self) -> bool {
        if !(self.fin_sent && self.inflight.is_empty()) {
            return false;
        }
        let s = self.link.shared.lock().unwrap();
        s.abandoned || s.rx_eof
    }

    fn adv_window(&self) -> u32 {
        let buffered = self.link.shared.lock().unwrap().rx.len();
        self.cfg.recv_buffer.saturating_sub(buffered) as u32
    }

    fn header(&mut self, kind: Kind, seq: u16) -> Header {
        let wnd = self.adv_window();
        self.last_adv = wnd;
        Header {
            kind,
            conn_id: if kind == Kind::Syn { self.recv_id } else { self.send_id },
            timestamp: clock_us(),
            timestamp_diff: self.reply_micro,
            wnd_size: wnd,
            seq_nr: seq,
            ack_nr: self.ack_nr,
        }
    }

    /// The selective-ack bitmask for what sits in the reordering buffer.
    fn sack(&self) -> Vec<u8> {
        let Some(far) = self.reorder.keys().map(|s| s.wrapping_sub(self.ack_nr)).filter(|d| *d >= 2).max() else {
            return Vec::new();
        };
        let bits = (far as usize - 1).min(MAX_SACK_BYTES * 8);
        let len = bits.div_ceil(32) * 4;
        let mut mask = vec![0u8; len];
        for d in 2..(bits as u16 + 2) {
            if self.reorder.contains_key(&self.ack_nr.wrapping_add(d)) {
                let i = (d - 2) as usize;
                mask[i / 8] |= 1 << (i % 8);
            }
        }
        mask
    }

    async fn transmit(&mut self, kind: Kind, seq: u16, payload: &[u8]) {
        let h = self.header(kind, seq);
        let sack = if kind == Kind::State { self.sack() } else { Vec::new() };
        let mut out = std::mem::take(&mut self.buf);
        encode(&h, &sack, payload, &mut out);
        let _ = self.sock.send_to(&out, self.peer).await;
        self.buf = out;
        if kind != Kind::Syn {
            // everything but a SYN carries our ack
            self.unacked_rx = 0;
            self.ack_deadline = None;
        }
    }

    async fn send_syn(&mut self) {
        self.syn_tries += 1;
        let seq = 1;
        let first = self.syn_tries == 1;
        if first {
            self.inflight.push_back(Out {
                seq,
                kind: Kind::Syn,
                data: Vec::new(),
                sent: Instant::now(),
                transmissions: 1,
                sacked: false,
                lost: false,
            });
            self.seq_nr = 2;
        } else if let Some(o) = self.inflight.front_mut() {
            o.sent = Instant::now();
            o.transmissions += 1;
        }
        self.transmit(Kind::Syn, seq, &[]).await;
    }

    async fn send_state(&mut self) {
        let seq = self.seq_nr;
        self.transmit(Kind::State, seq, &[]).await;
    }

    // ---- sending data

    /// Retransmit what was lost and send new data, within the congestion and receive windows.
    async fn pump(&mut self) -> Result<(), Fail> {
        let now = Instant::now();
        // 1. packets believed lost, oldest first
        let mut i = 0;
        while i < self.inflight.len() {
            if self.inflight[i].lost {
                let len = self.inflight[i].data.len();
                if self.cur_window > 0 && (self.cur_window + len) as f64 > self.max_window {
                    break;
                }
                let o = &mut self.inflight[i];
                if o.transmissions >= MAX_TRANSMISSIONS {
                    return Err(io::ErrorKind::TimedOut);
                }
                o.lost = false;
                o.transmissions += 1;
                o.sent = now;
                self.cur_window += len;
                let (kind, seq, data) = (o.kind, o.seq, std::mem::take(&mut o.data));
                self.transmit(kind, seq, &data).await;
                self.inflight[i].data = data;
            }
            i += 1;
        }
        // 2. new data
        loop {
            if self.inflight.len() >= MAX_INFLIGHT || self.fin_sent {
                break;
            }
            let wnd = self.max_window.min(f64::from(self.peer_wnd)) as usize;
            let (chunk, shutdown) = {
                let mut s = self.link.shared.lock().unwrap();
                let want = s.tx.len().min(self.mss);
                let fits = self.cur_window + want <= wnd;
                // wait for a full packet unless nothing is in flight (Nagle), or the application is done
                let hold = want < self.mss && self.cur_window > 0 && !s.tx_shutdown;
                if want == 0 || !fits || hold {
                    (Vec::new(), s.tx_shutdown && s.tx.is_empty())
                } else {
                    let c: Vec<u8> = s.tx.drain(..want).collect();
                    if let Some(w) = s.writer.take() {
                        w.wake();
                    }
                    (c, false)
                }
            };
            if !chunk.is_empty() {
                let seq = self.seq_nr;
                self.seq_nr = self.seq_nr.wrapping_add(1);
                self.cur_window += chunk.len();
                self.transmit(Kind::Data, seq, &chunk).await;
                self.inflight.push_back(Out {
                    seq,
                    kind: Kind::Data,
                    data: chunk,
                    sent: Instant::now(),
                    transmissions: 1,
                    sacked: false,
                    lost: false,
                });
                continue;
            }
            if shutdown && self.cur_window as f64 + 1.0 <= self.max_window.max(1.0) {
                let seq = self.seq_nr;
                self.seq_nr = self.seq_nr.wrapping_add(1);
                self.fin_sent = true;
                self.transmit(Kind::Fin, seq, &[]).await;
                self.inflight.push_back(Out {
                    seq,
                    kind: Kind::Fin,
                    data: Vec::new(),
                    sent: Instant::now(),
                    transmissions: 1,
                    sacked: false,
                    lost: false,
                });
            }
            break;
        }
        // 3. a window update the peer may be waiting for
        let wnd = self.adv_window();
        if self.last_adv < (2 * self.mss) as u32 && wnd >= (2 * self.mss) as u32 {
            self.send_state().await;
        }
        // 4. zero-window probe: the peer says it has no room and nothing is in flight to make it talk
        let blocked = {
            let s = self.link.shared.lock().unwrap();
            !s.tx.is_empty() && self.cur_window == 0 && (self.peer_wnd as usize) < s.tx.len().min(self.mss)
        };
        self.probe_at = if blocked { Some(self.probe_at.unwrap_or(now + Duration::from_secs(1))) } else { None };
        Ok(())
    }

    fn next_deadline(&self) -> Instant {
        let far = Instant::now() + Duration::from_secs(3600);
        let mut d = far;
        let mut min = |t: Instant| {
            if t < d {
                d = t;
            }
        };
        if let Some(o) = self.inflight.iter().find(|o| o.in_network()) {
            min(o.sent + self.rto);
        }
        if let Some(t) = self.ack_deadline {
            min(t);
        }
        if let Some(t) = self.probe_at {
            min(t);
        }
        if let Some(t) = self.lingering {
            min(t);
        }
        d
    }

    async fn on_timer(&mut self) -> Result<(), Fail> {
        let now = Instant::now();
        if self.ack_deadline.is_some_and(|t| now >= t) {
            self.send_state().await;
        }
        if self.state == St::SynSent {
            if self.inflight.front().is_some_and(|o| now >= o.sent + self.rto) {
                if self.syn_tries >= 6 {
                    return Err(io::ErrorKind::TimedOut);
                }
                self.rto = (self.rto * 2).min(Duration::from_secs(30));
                self.send_syn().await;
            }
            return Ok(());
        }
        if self.probe_at.is_some_and(|t| now >= t) {
            self.probe_at = Some(now + Duration::from_secs(1));
            let chunk: Vec<u8> = {
                let s = self.link.shared.lock().unwrap();
                s.tx.iter().take(self.mss).copied().collect()
            };
            if !chunk.is_empty() {
                // sent as a new packet that may exceed the window: the peer drops or buffers it, and either way answers
                let n = chunk.len();
                self.link.shared.lock().unwrap().tx.drain(..n);
                let seq = self.seq_nr;
                self.seq_nr = self.seq_nr.wrapping_add(1);
                self.cur_window += n;
                self.transmit(Kind::Data, seq, &chunk).await;
                self.inflight.push_back(Out {
                    seq,
                    kind: Kind::Data,
                    data: chunk,
                    sent: now,
                    transmissions: 1,
                    sacked: false,
                    lost: false,
                });
            }
        }
        let expired = self.inflight.iter().any(|o| o.in_network() && now >= o.sent + self.rto);
        if expired {
            // retransmission timeout: the network is in trouble. Everything in flight is presumed lost, the
            // window collapses to one packet, and the timer backs off.
            self.ssthresh = (self.max_window / 2.0).max((2 * self.mss) as f64);
            self.max_window = self.mss as f64;
            self.rto = (self.rto * 2).min(Duration::from_secs(60));
            self.dup_acks = 0;
            for o in self.inflight.iter_mut() {
                if o.in_network() {
                    o.lost = true;
                    self.cur_window = self.cur_window.saturating_sub(o.data.len());
                }
            }
        }
        Ok(())
    }

    // ---- receiving

    async fn on_packet(&mut self, p: Inbound) -> Result<(), Fail> {
        let h = p.header;
        if h.kind == Kind::Reset {
            return Err(if self.state == St::SynSent {
                io::ErrorKind::ConnectionRefused
            } else {
                io::ErrorKind::ConnectionReset
            });
        }
        // clock bookkeeping: what the peer measured of us, and what we owe it
        let now = Instant::now();
        self.reply_micro = clock_us().wrapping_sub(h.timestamp);
        if h.timestamp_diff != 0 {
            self.base.update(h.timestamp_diff, now);
            let base = self.base.min().unwrap_or(h.timestamp_diff);
            self.our_delay = (h.timestamp_diff.wrapping_sub(base) as i32).max(0) as u32;
        }
        self.peer_wnd = h.wnd_size;

        if self.state == St::SynSent {
            if h.kind != Kind::State || h.ack_nr != 1 {
                return Ok(()); // not the answer to our SYN
            }
            self.ack_nr = h.seq_nr.wrapping_sub(1);
            self.last_ack = self.ack_nr;
            self.state = St::Open;
            if let Some(o) = self.inflight.pop_front() {
                if o.transmissions == 1 {
                    self.rtt_sample(now.duration_since(o.sent));
                }
            }
            self.rto = self.computed_rto();
            if let Some(c) = self.connected.take() {
                let _ = c.send(Ok(()));
            }
            return Ok(());
        }
        if h.kind == Kind::Syn {
            // our answer to the SYN was lost: say it again
            self.send_state().await;
            return Ok(());
        }

        self.process_acks(&h, &p.sack, now);

        if matches!(h.kind, Kind::Data | Kind::Fin) {
            self.on_data(h.kind, h.seq_nr, p.payload).await;
        }
        Ok(())
    }

    fn rtt_sample(&mut self, rtt: Duration) {
        let r = rtt.as_secs_f64() * 1000.0;
        match self.srtt {
            None => {
                self.srtt = Some(r);
                self.rttvar = r / 2.0;
            }
            Some(s) => {
                self.rttvar = 0.75 * self.rttvar + 0.25 * (s - r).abs();
                self.srtt = Some(0.875 * s + 0.125 * r);
            }
        }
    }

    fn computed_rto(&self) -> Duration {
        match self.srtt {
            // srtt + max(4 * variance, G): the granularity term G keeps the timeout from sitting right on top of
            // the average when the variance is tiny (delayed acks and coarse OS timers add tens of milliseconds)
            Some(s) => Duration::from_secs_f64((s + (4.0 * self.rttvar).max(50.0)) / 1000.0).max(self.cfg.min_rto),
            None => self.cfg.initial_rto,
        }
    }

    fn process_acks(&mut self, h: &Header, sack: &[u8], now: Instant) {
        // an ack for something we never sent is garbage
        if seq_lt(self.seq_nr.wrapping_sub(1), h.ack_nr) {
            return;
        }
        let window_before = self.cur_window;
        let mut acked = 0usize;
        let mut progressed = false;
        // cumulative
        while let Some(front) = self.inflight.front() {
            if !seq_le(front.seq, h.ack_nr) {
                break;
            }
            let o = self.inflight.pop_front().unwrap();
            progressed = true;
            if o.in_network() {
                acked += o.data.len();
                self.cur_window = self.cur_window.saturating_sub(o.data.len());
            }
            if o.transmissions == 1 && !o.sacked {
                self.rtt_sample(now.duration_since(o.sent));
            }
        }
        // selective
        if !sack.is_empty() {
            let first = h.ack_nr.wrapping_add(2);
            for idx in 0..self.inflight.len() {
                let d = self.inflight[idx].seq.wrapping_sub(first) as usize;
                if d >= sack.len() * 8 || sack[d / 8] & (1 << (d % 8)) == 0 || self.inflight[idx].sacked {
                    continue;
                }
                let o = &mut self.inflight[idx];
                let sample = (o.transmissions == 1).then(|| now.duration_since(o.sent));
                if o.in_network() {
                    acked += o.data.len();
                    self.cur_window = self.cur_window.saturating_sub(o.data.len());
                }
                o.sacked = true;
                o.lost = false;
                if let Some(r) = sample {
                    self.rtt_sample(r);
                }
            }
            // A packet with three sacked packets behind it (fewer when few are in flight) is lost, provided it is also older than a round trip
            // plus a quarter: packets that merely arrived out of order are still on their way, and treating
            // them as lost would shrink the window for nothing.
            let patience = self.reorder_patience();
            let threshold = self.loss_threshold();
            let mut sacked_after = 0usize;
            let mut lost = Vec::new();
            for (idx, o) in self.inflight.iter().enumerate().rev() {
                if o.sacked {
                    sacked_after += 1;
                } else if sacked_after >= threshold && o.in_network() && now.duration_since(o.sent) > patience {
                    lost.push(idx);
                }
            }
            for idx in lost {
                self.mark_lost(idx, now);
            }
        }
        // duplicate acks
        if progressed {
            self.last_ack = h.ack_nr;
            self.dup_acks = 0;
            self.rto = self.computed_rto();
        } else if h.kind == Kind::State && h.ack_nr == self.last_ack && !self.inflight.is_empty() {
            self.dup_acks += 1;
            if self.dup_acks as usize == self.loss_threshold() {
                let patience = self.reorder_patience();
                if let Some(idx) = self
                    .inflight
                    .iter()
                    .position(|o| !o.sacked && o.in_network() && now.duration_since(o.sent) > patience)
                {
                    self.mark_lost(idx, now);
                }
            }
        }
        if acked > 0 {
            self.on_acked(acked, window_before);
        }
    }

    /// How many packets must be acknowledged past a gap before the gap counts as a loss: three, or fewer when
    /// there are too few packets in flight for three ever to arrive (early retransmit, RFC 5827). Without this a
    /// window shrunk to two packets can only recover through the retransmission timer.
    fn loss_threshold(&self) -> usize {
        self.inflight.len().saturating_sub(1).clamp(1, 3)
    }

    /// How old an unacknowledged packet must be before later arrivals count as proof that it was lost.
    fn reorder_patience(&self) -> Duration {
        match self.srtt {
            Some(ms) => Duration::from_secs_f64(ms * 1.25 / 1000.0),
            None => self.cfg.initial_rto,
        }
    }

    fn mark_lost(&mut self, idx: usize, now: Instant) {
        let o = &mut self.inflight[idx];
        if o.in_network() {
            o.lost = true;
            self.cur_window = self.cur_window.saturating_sub(o.data.len());
            self.loss_event(now);
        }
    }

    fn loss_event(&mut self, now: Instant) {
        // one reduction per round trip, however many packets that round trip lost
        let rtt = Duration::from_secs_f64(self.srtt.unwrap_or(100.0) / 1000.0);
        if self.last_loss.is_some_and(|t| now.duration_since(t) < rtt) {
            return;
        }
        self.last_loss = Some(now);
        self.max_window = (self.max_window / 2.0).max((2 * self.mss) as f64);
        self.ssthresh = self.max_window;
    }

    /// LEDBAT: move the window towards the delay target.
    fn on_acked(&mut self, acked: usize, window_before: usize) {
        let mss = self.mss as f64;
        // only grow when the window is what limits us; an idle connection must not inflate its window
        if (window_before as f64) + mss < self.max_window * 0.75 {
            return;
        }
        let target = self.cfg.target_delay.as_micros() as f64;
        let delay = f64::from(self.our_delay);
        if self.max_window < self.ssthresh && delay < target {
            self.max_window += acked as f64; // slow start
        } else {
            if self.max_window < self.ssthresh {
                self.ssthresh = self.max_window; // the queue is building: stop doubling
            }
            let delay_factor = (target - delay) / target;
            let window_factor = acked as f64 / (window_before.max(self.mss)) as f64;
            self.max_window += 3000.0 * delay_factor * window_factor;
        }
        self.max_window = self.max_window.clamp((2 * self.mss) as f64, (16 << 20) as f64);
    }

    async fn on_data(&mut self, kind: Kind, seq: u16, payload: Vec<u8>) {
        let dist = seq.wrapping_sub(self.ack_nr);
        let abandoned = self.link.shared.lock().unwrap().abandoned;
        if dist == 0 || dist >= 0x8000 {
            // something we already have: the peer missed our ack
            self.send_state().await;
            return;
        }
        if dist > REORDER_WINDOW {
            return;
        }
        {
            // a peer that ignores our window must not make us buffer without bound
            let s = self.link.shared.lock().unwrap();
            if s.rx.len() > self.cfg.recv_buffer * 2 {
                return;
            }
        }
        if dist == 1 {
            self.deliver(kind, seq, payload, abandoned);
            while let Some((k, d)) = self.reorder.remove(&self.ack_nr.wrapping_add(1)) {
                let s = self.ack_nr.wrapping_add(1);
                self.deliver(k, s, d, abandoned);
            }
            if self.reorder.is_empty() && self.unacked_rx + 1 < 2 {
                self.unacked_rx += 1;
                self.ack_deadline.get_or_insert(Instant::now() + Duration::from_millis(10));
            } else {
                self.send_state().await;
            }
        } else {
            self.reorder.entry(seq).or_insert((kind, payload));
            // out of order: ack at once, with the selective-ack bitmask, so the sender can see the gap
            self.send_state().await;
        }
    }

    fn deliver(&mut self, kind: Kind, seq: u16, payload: Vec<u8>, abandoned: bool) {
        self.ack_nr = seq;
        let mut s = self.link.shared.lock().unwrap();
        match kind {
            Kind::Data => {
                if !abandoned {
                    s.rx.extend(payload);
                }
            }
            Kind::Fin => {
                s.rx_eof = true;
            }
            _ => {}
        }
        if let Some(w) = s.reader.take() {
            w.wake();
        }
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(kind: Kind) -> Header {
        Header {
            kind,
            conn_id: 0x1234,
            timestamp: 0xdead_beef,
            timestamp_diff: 7,
            wnd_size: 65536,
            seq_nr: 65535,
            ack_nr: 9,
        }
    }

    #[test]
    fn a_packet_survives_encoding_and_parsing() {
        for kind in [Kind::Data, Kind::Fin, Kind::State, Kind::Reset, Kind::Syn] {
            let mut out = Vec::new();
            encode(&hdr(kind), &[], b"payload", &mut out);
            assert_eq!(out.len(), HEADER_LEN + 7);
            let p = parse(&out).unwrap();
            assert_eq!(p.header, hdr(kind));
            assert_eq!(p.payload, b"payload");
            assert!(p.sack.is_empty());
        }
    }

    #[test]
    fn the_header_is_laid_out_as_the_specification_says() {
        let mut out = Vec::new();
        encode(&hdr(Kind::Syn), &[], &[], &mut out);
        // type 4 << 4 | version 1, no extension, then big-endian fields
        assert_eq!(out[..4], [0x41, 0x00, 0x12, 0x34]);
        assert_eq!(out[4..8], [0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(out[8..12], [0, 0, 0, 7]);
        assert_eq!(out[12..16], [0, 1, 0, 0]);
        assert_eq!(out[16..20], [0xff, 0xff, 0, 9]);
    }

    #[test]
    fn the_selective_ack_extension_round_trips_before_the_payload() {
        let mut out = Vec::new();
        encode(&hdr(Kind::State), &[0b0000_0101, 0, 0, 0x80], b"x", &mut out);
        assert_eq!(out[1], 1);
        assert_eq!(out[20..22], [0, 4]);
        let p = parse(&out).unwrap();
        assert_eq!(p.sack, [0b0000_0101, 0, 0, 0x80]);
        assert_eq!(p.payload, b"x");
    }

    #[test]
    fn unknown_extensions_are_skipped_and_known_ones_still_found() {
        // extension 9 (unknown, 4 bytes) chained to extension 1 (selective ack, 4 bytes)
        let mut out = Vec::new();
        encode(&hdr(Kind::State), &[], &[], &mut out);
        out[1] = 9;
        out.extend_from_slice(&[1, 4, 9, 9, 9, 9]); // next ext = 1
        out.extend_from_slice(&[0, 4, 1, 2, 3, 4]); // the sack, last in the chain
        let p = parse(&out).unwrap();
        assert_eq!(p.sack, [1, 2, 3, 4]);
        assert!(p.payload.is_empty());
    }

    #[test]
    fn malformed_packets_are_rejected_not_misread() {
        let mut ok = Vec::new();
        encode(&hdr(Kind::Data), &[], b"abc", &mut ok);
        assert!(parse(&ok[..19]).is_none(), "shorter than the header");
        let mut v = ok.clone();
        v[0] = (v[0] & 0xf0) | 2;
        assert!(parse(&v).is_none(), "version 2");
        let mut v = ok.clone();
        v[0] = (7 << 4) | VERSION;
        assert!(parse(&v).is_none(), "unknown type");
        let mut v = ok.clone();
        v[1] = 1; // claims an extension that is not there
        assert!(parse(&v[..20]).is_none());
        let mut v = ok.clone();
        v[1] = 1;
        v.truncate(20);
        v.extend_from_slice(&[0, 200]); // length runs past the end
        assert!(parse(&v).is_none());
        let mut v = ok;
        v[1] = 1;
        v.truncate(20);
        v.extend_from_slice(&[0, 0]); // zero-length extension
        assert!(parse(&v).is_none());
        assert!(parse(&[]).is_none());
    }

    #[test]
    fn sequence_numbers_compare_around_the_wrap() {
        assert!(seq_lt(1, 2));
        assert!(!seq_lt(2, 1));
        assert!(seq_lt(65535, 0), "0 follows 65535");
        assert!(seq_lt(65530, 5));
        assert!(!seq_lt(5, 65530));
        assert!(seq_le(7, 7));
        assert!(!seq_lt(7, 7));
    }

    #[test]
    fn delay_readings_compare_around_the_wrap() {
        assert_eq!(wrap_min(5, 9), 5);
        assert_eq!(wrap_min(u32::MAX - 2, 3), u32::MAX - 2, "a reading just before the wrap is the smaller one");
    }

    #[test]
    fn the_delay_baseline_forgets_after_two_minutes() {
        let t0 = Instant::now();
        let mut b = DelayBase::new();
        b.update(500, t0);
        b.update(900, t0);
        assert_eq!(b.min(), Some(500));
        // a higher floor later: the old low reading is still within the window
        b.update(2000, t0 + Duration::from_secs(60));
        assert_eq!(b.min(), Some(500));
        // after the window passes it is forgotten
        b.update(2000, t0 + Duration::from_secs(200));
        assert_eq!(b.min(), Some(2000));
    }
}
