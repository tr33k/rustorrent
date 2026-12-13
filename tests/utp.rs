//! uTP over real UDP sockets on loopback, through a proxy that can make the network as bad as we like.

use rustorrent::utp::{UtpConfig, UtpSocket, UtpStream};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;

// ------------------------------------------------------------------ a bad network

#[derive(Clone, Copy, Debug, Default)]
struct Net {
    /// Percent of datagrams dropped, in each direction.
    loss: u32,
    /// Percent delivered twice.
    dup: u32,
    /// Fixed one-way delay, milliseconds.
    delay: u64,
    /// Random extra delay up to this many milliseconds (this is what reorders packets).
    jitter: u64,
    seed: u64,
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pct(&mut self, p: u32) -> bool {
        p > 0 && (self.next() % 100) < u64::from(p)
    }
}

/// Two UDP sockets back to back. Anything sent to `front` is forwarded to `server` (from `back`); anything the
/// server sends to `back` is forwarded to whoever last sent to `front`.
struct Proxy {
    front: SocketAddr,
    counters: Arc<Mutex<(u64, u64)>>, // (forwarded, dropped)
    loss: Arc<AtomicU32>,
}

impl Proxy {
    async fn start(server: SocketAddr, net: Net) -> Proxy {
        // big buffers: the default (64 KB on Windows) overflows on a burst and would add losses nobody asked for
        let front = Arc::new(rustorrent::utp::bind_udp("127.0.0.1:0".parse().unwrap(), 8 << 20).unwrap());
        let back = Arc::new(rustorrent::utp::bind_udp("127.0.0.1:0".parse().unwrap(), 8 << 20).unwrap());
        let client: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
        let rng = Arc::new(Mutex::new(Rng(net.seed | 1)));
        let counters = Arc::new(Mutex::new((0u64, 0u64)));
        let loss = Arc::new(AtomicU32::new(net.loss));
        let front_addr = front.local_addr().unwrap();
        for forward in [true, false] {
            let (from, to) = if forward { (front.clone(), back.clone()) } else { (back.clone(), front.clone()) };
            let (client, rng, counters, loss) = (client.clone(), rng.clone(), counters.clone(), loss.clone());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                loop {
                    let Ok((n, src)) = from.recv_from(&mut buf).await else { continue };
                    let dest = if forward {
                        *client.lock().unwrap() = Some(src);
                        server
                    } else {
                        let Some(c) = *client.lock().unwrap() else { continue };
                        c
                    };
                    let (drop, copies, delays) = {
                        let mut r = rng.lock().unwrap();
                        let drop = r.pct(loss.load(Ordering::Relaxed));
                        let copies = if r.pct(net.dup) { 2 } else { 1 };
                        let delays: Vec<u64> = (0..copies)
                            .map(|_| net.delay + if net.jitter > 0 { r.next() % (net.jitter + 1) } else { 0 })
                            .collect();
                        (drop, copies, delays)
                    };
                    if drop {
                        counters.lock().unwrap().1 += 1;
                        continue;
                    }
                    counters.lock().unwrap().0 += copies;
                    for d in delays {
                        let (to, data) = (to.clone(), buf[..n].to_vec());
                        if d == 0 {
                            let _ = to.send_to(&data, dest).await;
                        } else {
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(d)).await;
                                let _ = to.send_to(&data, dest).await;
                            });
                        }
                    }
                }
            });
        }
        Proxy { front: front_addr, counters, loss }
    }
    /// Change the loss rate while connections are open.
    fn set_loss(&self, pct: u32) {
        self.loss.store(pct, Ordering::Relaxed);
    }
    fn dropped(&self) -> u64 {
        self.counters.lock().unwrap().1
    }
}

fn fast_cfg() -> UtpConfig {
    UtpConfig {
        min_rto: Duration::from_millis(60),
        initial_rto: Duration::from_millis(200),
        linger: Duration::from_millis(200),
        ..UtpConfig::default()
    }
}

async fn sockets(cfg: UtpConfig) -> (UtpSocket, UtpSocket) {
    let a = UtpSocket::bind("127.0.0.1:0".parse().unwrap(), cfg.clone(), 4 << 20).await.unwrap();
    let b = UtpSocket::bind("127.0.0.1:0".parse().unwrap(), cfg, 4 << 20).await.unwrap();
    (a, b)
}

/// Connect `client` to `server` (through `net` if it is not perfect); returns (client side, server side, proxy).
async fn connected(client: &UtpSocket, server: &UtpSocket, net: Option<Net>) -> (UtpStream, UtpStream, Option<Proxy>) {
    let saddr = server.local_addr().unwrap();
    let proxy = match net {
        Some(n) => Some(Proxy::start(saddr, n).await),
        None => None,
    };
    let target = proxy.as_ref().map_or(saddr, |p| p.front);
    let (c, s) = tokio::join!(client.connect(target, Duration::from_secs(10)), async {
        tokio::time::timeout(Duration::from_secs(12), server.accept()).await.expect("accept timed out")
    });
    (c.expect("connect"), s.expect("accept").0, proxy)
}

// ------------------------------------------------------------------ test data

/// Byte `i` of stream `seed`: cheap, reproducible, and not periodic at the packet size.
fn byte(seed: u64, i: u64) -> u8 {
    let x = (i ^ seed).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (x >> 56) as u8
}

async fn send_pattern(mut s: UtpStream, total: u64, seed: u64) -> UtpStream {
    let mut at = 0u64;
    let mut chunk = vec![0u8; 37_000];
    while at < total {
        let n = chunk.len().min((total - at) as usize);
        for (i, b) in chunk[..n].iter_mut().enumerate() {
            *b = byte(seed, at + i as u64);
        }
        s.write_all(&chunk[..n]).await.expect("write");
        at += n as u64;
    }
    s.shutdown().await.expect("shutdown");
    s
}

/// Read to EOF, checking every byte. Returns the count.
async fn recv_pattern(s: &mut UtpStream, seed: u64) -> u64 {
    let mut at = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = s.read(&mut buf).await.expect("read");
        if n == 0 {
            return at;
        }
        for (i, b) in buf[..n].iter().enumerate() {
            assert_eq!(*b, byte(seed, at + i as u64), "corrupt byte at offset {}", at + i as u64);
        }
        at += n as u64;
    }
}

async fn within<F: std::future::Future>(secs: u64, what: &str, f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(secs), f).await.unwrap_or_else(|_| panic!("timed out: {what}"))
}

// ------------------------------------------------------------------ tests

#[tokio::test]
async fn two_sockets_connect_and_talk_both_ways() {
    let (a, b) = sockets(UtpConfig::default()).await;
    let t0 = Instant::now();
    let (mut c, mut s, _) = connected(&a, &b, None).await;
    // the server answers the SYN at once; waiting for the client's retransmission would take the 1 s initial timeout
    assert!(t0.elapsed() < Duration::from_millis(400), "handshake took {:?}", t0.elapsed());
    assert_eq!(c.peer_addr(), b.local_addr().unwrap());
    c.write_all(b"hello server").await.unwrap();
    let mut buf = [0u8; 12];
    within(5, "server read", s.read_exact(&mut buf)).await.unwrap();
    assert_eq!(&buf, b"hello server");
    s.write_all(b"hello client").await.unwrap();
    within(5, "client read", c.read_exact(&mut buf)).await.unwrap();
    assert_eq!(&buf, b"hello client");
}

#[tokio::test]
async fn a_transfer_over_a_clean_network_arrives_intact_and_fast() {
    let (a, b) = sockets(UtpConfig::default()).await;
    let (c, mut s, _) = connected(&a, &b, None).await;
    let total = 24 << 20;
    let t0 = Instant::now();
    let send = tokio::spawn(send_pattern(c, total, 1));
    let got = within(60, "transfer", recv_pattern(&mut s, 1)).await;
    let secs = t0.elapsed().as_secs_f64();
    let _ = send.await.unwrap();
    assert_eq!(got, total);
    eprintln!("clean loopback: {:.1} MB/s", total as f64 / secs / 1e6);
    assert!(secs < 30.0, "{secs:.1}s for 24 MiB");
}

#[tokio::test]
async fn it_survives_random_loss() {
    for (loss, seed) in [(2, 11), (8, 12)] {
        let (a, b) = sockets(fast_cfg()).await;
        let net = Net { loss, seed, ..Net::default() };
        let (c, mut s, proxy) = connected(&a, &b, Some(net)).await;
        let total = 3 << 20;
        let send = tokio::spawn(send_pattern(c, total, 5));
        let got = within(90, &format!("{loss}% loss"), recv_pattern(&mut s, 5)).await;
        let _ = send.await.unwrap();
        assert_eq!(got, total);
        assert!(proxy.unwrap().dropped() > 0, "the proxy should really have dropped packets");
    }
}

#[tokio::test]
async fn it_survives_heavy_loss() {
    // 15% of datagrams lost in each direction: a window shrunk to a couple of packets must still find its losses
    // (early retransmit) instead of waiting for the timer every time
    let (a, b) = sockets(fast_cfg()).await;
    let (c, mut s, proxy) = connected(&a, &b, Some(Net { loss: 15, seed: 77, ..Net::default() })).await;
    let total = 1 << 20;
    let t0 = Instant::now();
    let send = tokio::spawn(send_pattern(c, total, 6));
    let got = within(60, "15% loss", recv_pattern(&mut s, 6)).await;
    let _ = send.await.unwrap();
    assert_eq!(got, total);
    assert!(proxy.unwrap().dropped() > 100);
    let secs = t0.elapsed().as_secs_f64();
    eprintln!("15% loss: {secs:.2}s");
    // without early retransmit this takes ~9 s: a window of two packets could only recover by timer
    assert!(secs < 8.0, "{secs:.1}s");
}

#[tokio::test]
async fn it_reorders_and_duplicates_without_corrupting() {
    let (a, b) = sockets(fast_cfg()).await;
    let net = Net { loss: 3, dup: 10, delay: 5, jitter: 40, seed: 99 };
    let (c, mut s, _) = connected(&a, &b, Some(net)).await;
    let total = 4 << 20;
    let send = tokio::spawn(send_pattern(c, total, 7));
    let got = within(90, "reordered", recv_pattern(&mut s, 7)).await;
    let _ = send.await.unwrap();
    assert_eq!(got, total);
}

#[tokio::test]
async fn it_works_over_a_slow_long_link() {
    // a realistic retransmission floor: 60 ms would be below this link's round trip
    let (a, b) = sockets(UtpConfig { min_rto: Duration::from_millis(500), ..fast_cfg() }).await;
    let net = Net { delay: 60, jitter: 5, seed: 5, ..Net::default() }; // ~120 ms round trip
    let (c, mut s, _) = connected(&a, &b, Some(net)).await;
    let total = 4 << 20;
    let t0 = Instant::now();
    let send = tokio::spawn(send_pattern(c, total, 8));
    let got = within(60, "long link", recv_pattern(&mut s, 8)).await;
    let _ = send.await.unwrap();
    assert_eq!(got, total);
    let secs = t0.elapsed().as_secs_f64();
    eprintln!("120 ms RTT: {:.2} MB/s", total as f64 / secs / 1e6);
    // slow start must open the window: stop-and-wait at this latency would take 4 MiB / 1380 B * 0.12 s ~ 6 minutes
    assert!(secs < 30.0, "{secs:.1}s");
}

async fn write_pattern<W: tokio::io::AsyncWrite + Unpin>(w: &mut W, total: usize, seed: u64) {
    let data: Vec<u8> = (0..total).map(|i| byte(seed, i as u64)).collect();
    w.write_all(&data).await.unwrap();
    w.shutdown().await.unwrap();
}

async fn read_checked<R: tokio::io::AsyncRead + Unpin>(r: &mut R, total: usize, seed: u64) {
    let mut got = Vec::new();
    r.read_to_end(&mut got).await.unwrap();
    assert_eq!(got.len(), total);
    for (i, b) in got.iter().enumerate() {
        assert_eq!(*b, byte(seed, i as u64), "offset {i}");
    }
}

#[tokio::test]
async fn both_directions_carry_a_transfer_at_once() {
    let (a, b) = sockets(fast_cfg()).await;
    let (mut c, mut s, _) = connected(&a, &b, Some(Net { loss: 3, jitter: 10, seed: 3, ..Net::default() })).await;
    let total = 2 << 20;
    // each side writes while the other reads: the two halves of one connection are independent
    let (mut cr, mut cw) = tokio::io::split(&mut c);
    let (mut sr, mut sw) = tokio::io::split(&mut s);
    within(90, "duplex", async {
        tokio::join!(
            write_pattern(&mut cw, total, 20),
            read_checked(&mut sr, total, 20),
            write_pattern(&mut sw, total, 21),
            read_checked(&mut cr, total, 21)
        );
    })
    .await;
}

#[tokio::test]
async fn shutting_down_delivers_everything_then_eof_and_the_other_side_can_still_answer() {
    let (a, b) = sockets(fast_cfg()).await;
    let (mut c, mut s, _) = connected(&a, &b, Some(Net { loss: 5, seed: 41, ..Net::default() })).await;
    c.write_all(&vec![7u8; 100_000]).await.unwrap();
    c.shutdown().await.unwrap();
    let mut got = Vec::new();
    within(30, "read to eof", s.read_to_end(&mut got)).await.unwrap();
    assert_eq!(got, vec![7u8; 100_000]);
    // the server's side is still open for writing: half-close
    s.write_all(b"thanks").await.unwrap();
    let mut reply = [0u8; 6];
    within(30, "reply", c.read_exact(&mut reply)).await.unwrap();
    assert_eq!(&reply, b"thanks");
    s.shutdown().await.unwrap();
    let mut rest = Vec::new();
    within(30, "second eof", c.read_to_end(&mut rest)).await.unwrap();
    assert!(rest.is_empty());
}

#[tokio::test]
async fn dropping_a_stream_still_delivers_what_was_written() {
    let (a, b) = sockets(fast_cfg()).await;
    let (mut c, mut s, _) = connected(&a, &b, Some(Net { loss: 5, seed: 8, ..Net::default() })).await;
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    c.write_all(&data[..200_000]).await.unwrap();
    c.write_all(&data[200_000..]).await.unwrap();
    drop(c); // no shutdown call: closing happens on its own, after the data is through
    let mut got = Vec::new();
    within(60, "read after drop", s.read_to_end(&mut got)).await.unwrap();
    assert_eq!(got, data);
}

#[tokio::test]
async fn many_connections_share_two_sockets() {
    let (a, b) = sockets(fast_cfg()).await;
    let saddr = b.local_addr().unwrap();
    let b = Arc::new(b);
    let b2 = b.clone();
    let server = tokio::spawn(async move {
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let (mut s, _) = b2.accept().await.unwrap();
            tasks.push(tokio::spawn(async move {
                let mut got = Vec::new();
                s.read_to_end(&mut got).await.unwrap();
                s.write_all(&got).await.unwrap(); // echo
                s.shutdown().await.unwrap();
                got.len()
            }));
        }
        let mut sum = 0;
        for t in tasks {
            sum += t.await.unwrap();
        }
        sum
    });
    let a = Arc::new(a);
    let mut clients = Vec::new();
    for i in 0..16u8 {
        let a = a.clone();
        clients.push(tokio::spawn(async move {
            let mut c = a.connect(saddr, Duration::from_secs(10)).await.unwrap();
            let msg = vec![i; 30_000 + usize::from(i) * 1000];
            c.write_all(&msg).await.unwrap();
            c.shutdown().await.unwrap();
            let mut echo = Vec::new();
            c.read_to_end(&mut echo).await.unwrap();
            assert_eq!(echo, msg, "connection {i} got someone else's bytes");
        }));
    }
    within(60, "16 connections", async {
        for c in clients {
            c.await.unwrap();
        }
    })
    .await;
    let total = within(10, "server", server).await.unwrap();
    assert_eq!(total, (0..16usize).map(|i| 30_000 + i * 1000).sum::<usize>());
}

#[tokio::test]
async fn connecting_to_nobody_times_out() {
    let (a, _b) = sockets(fast_cfg()).await;
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap(); // swallows everything
    let t0 = Instant::now();
    let e = a.connect(silent.local_addr().unwrap(), Duration::from_millis(700)).await.err().expect("must fail");
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    assert!(t0.elapsed() < Duration::from_secs(3));
    // the attempt's task notices it was abandoned and removes itself a moment later
    let end = Instant::now() + Duration::from_secs(3);
    while a.connections() != 0 {
        assert!(Instant::now() < end, "the abandoned attempt must clean up after itself");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn the_syn_is_retransmitted_when_it_is_lost() {
    let (a, b) = sockets(fast_cfg()).await;
    // heavy loss early on: the handshake needs several tries but must get through
    let (mut c, mut s, proxy) = connected(&a, &b, Some(Net { loss: 40, seed: 123, ..Net::default() })).await;
    c.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    within(60, "ping", s.read_exact(&mut buf)).await.unwrap();
    assert_eq!(&buf, b"ping");
    assert!(proxy.unwrap().dropped() > 0);
}

#[tokio::test]
async fn data_for_an_unknown_connection_gets_a_reset() {
    let (a, b) = sockets(fast_cfg()).await;
    let (mut c, s, _) = connected(&a, &b, None).await;
    // the server forgets the connection entirely (as after a restart)
    b.shutdown();
    drop(s);
    drop(b);
    // a fresh server on the same address knows nothing about us
    let addr = c.peer_addr();
    let b2 = UtpSocket::bind(addr, fast_cfg(), 0).await;
    let Ok(_b2) = b2 else {
        return; // the port was not free again; nothing to test
    };
    let r = within(30, "reset", async {
        loop {
            if c.write_all(&[1u8; 2000]).await.is_err() {
                return true;
            }
            let mut b = [0u8; 1];
            if let Err(_) | Ok(0) = c.read(&mut b).await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(r, "the client must learn the connection is gone");
}

#[tokio::test]
async fn a_peer_that_vanishes_ends_the_connection_with_an_error_not_a_hang() {
    let (a, b) = sockets(fast_cfg()).await;
    let (mut c, s, proxy) = connected(&a, &b, Some(Net { seed: 1, ..Net::default() })).await;
    // the network goes dark for the connection that is already open
    proxy.as_ref().unwrap().set_loss(100);
    let _keep = s;
    let t0 = Instant::now();
    let res = within(120, "dead link", async {
        loop {
            if let Err(e) = c.write_all(&vec![0u8; 50_000]).await {
                return e.kind();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(matches!(res, std::io::ErrorKind::TimedOut | std::io::ErrorKind::ConnectionAborted), "{res:?}");
    assert!(t0.elapsed() < Duration::from_secs(100));
}

#[tokio::test]
async fn the_sequence_numbers_wrap_around_cleanly() {
    // the initiator starts at 1 and sends ~1380-byte packets: 65536 of them is ~90 MB
    let (a, b) = sockets(UtpConfig::default()).await;
    let (c, mut s, _) = connected(&a, &b, None).await;
    let total = 96 << 20;
    let send = tokio::spawn(send_pattern(c, total, 9));
    let got = within(180, "wrap", recv_pattern(&mut s, 9)).await;
    let _ = send.await.unwrap();
    assert_eq!(got, total);
}

#[tokio::test]
async fn a_slow_reader_stalls_the_writer_instead_of_growing_memory() {
    let (a, b) = sockets(UtpConfig { recv_buffer: 64 * 1024, send_buffer: 64 * 1024, ..fast_cfg() }).await;
    let (mut c, mut s, _) = connected(&a, &b, None).await;
    // write far more than both buffers hold while nobody reads: the writes must stop, not pile up
    let writer = tokio::spawn(async move {
        let chunk = vec![3u8; 16 * 1024];
        for _ in 0..200 {
            c.write_all(&chunk).await.unwrap();
        }
        c.shutdown().await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!writer.is_finished(), "3.2 MB cannot fit into two 64 KiB buffers");
    // now read it all: the window reopens and the transfer completes
    let mut total = 0usize;
    let mut buf = vec![0u8; 8192];
    within(60, "drain", async {
        loop {
            let n = s.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            assert!(buf[..n].iter().all(|b| *b == 3));
            total += n;
        }
    })
    .await;
    assert_eq!(total, 200 * 16 * 1024);
    writer.await.unwrap();
}

/// Not a test: `NET_LOSS=5 NET_DELAY=60 NET_JITTER=5 NET_MB=4 cargo test --release --test utp explore -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn explore() {
    let var = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let net = Net {
        loss: var("NET_LOSS", 0) as u32,
        dup: var("NET_DUP", 0) as u32,
        delay: var("NET_DELAY", 0),
        jitter: var("NET_JITTER", 0),
        seed: var("NET_SEED", 1),
    };
    let mb = var("NET_MB", 4);
    let (a, b) = sockets(UtpConfig { min_rto: Duration::from_millis(var("NET_RTO", 60)), ..fast_cfg() }).await;
    let (c, mut s, proxy) = connected(&a, &b, Some(net)).await;
    let total = mb << 20;
    let t0 = Instant::now();
    let send = tokio::spawn(send_pattern(c, total, 1));
    let got = within(var("NET_TIMEOUT", 120), "explore", recv_pattern(&mut s, 1)).await;
    let _ = send.await.unwrap();
    let secs = t0.elapsed().as_secs_f64();
    let p = proxy.unwrap();
    let (fwd, dropped) = *p.counters.lock().unwrap();
    eprintln!(
        "{net:?}: {got} bytes in {secs:.2}s = {:.2} MB/s; datagrams forwarded {fwd}, dropped {dropped}",
        got as f64 / secs / 1e6
    );
}

#[tokio::test]
async fn shutting_down_a_socket_tells_an_idle_peer() {
    let any = || "127.0.0.1:0".parse().unwrap();
    let a = UtpSocket::bind(any(), UtpConfig::default(), 0).await.unwrap();
    let b = Arc::new(UtpSocket::bind(any(), UtpConfig::default(), 0).await.unwrap());
    let to = b.local_addr().unwrap();
    let accept = tokio::spawn({
        let b = b.clone();
        async move { b.accept().await.unwrap().0 }
    });
    let mut out = a.connect(to, Duration::from_secs(5)).await.unwrap();
    out.write_all(b"hello").await.unwrap();
    let mut held = accept.await.unwrap();
    let mut got = [0u8; 5];
    held.read_exact(&mut got).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await; // let the acks settle: from here nothing is in flight
    a.shutdown();
    // the other side sends nothing, so only a goodbye from us can tell it
    let r = tokio::time::timeout(Duration::from_secs(3), held.read(&mut got)).await;
    assert!(matches!(r, Ok(Err(_) | Ok(0))), "the peer was never told: {r:?}");
}
