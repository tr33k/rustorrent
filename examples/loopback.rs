//! Seeder -> leecher over real TCP sockets on loopback.
//! Run: cargo run --release --example loopback [MiB] [piece_KiB] [leechers]
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::mpsc;

/// Forward bytes, delivering each chunk `delay` after it was read (a simple fixed-latency link).
async fn forward(mut r: OwnedReadHalf, mut w: OwnedWriteHalf, delay: Duration) {
    let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = r.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            if tx.send((Instant::now() + delay, buf[..n].to_vec())).is_err() {
                break;
            }
        }
    });
    while let Some((at, data)) = rx.recv().await {
        tokio::time::sleep_until(at.into()).await;
        if w.write_all(&data).await.is_err() {
            break;
        }
    }
}
async fn delay_proxy(target: std::net::SocketAddr, delay: Duration) -> std::net::SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((c, _)) = l.accept().await else { break };
            let Ok(s) = TcpStream::connect(target).await else { continue };
            c.set_nodelay(true).ok();
            s.set_nodelay(true).ok();
            let ((cr, cw), (sr, sw)) = (c.into_split(), s.into_split());
            tokio::spawn(forward(cr, sw, delay));
            tokio::spawn(forward(sr, cw, delay));
        }
    });
    addr
}
use rustorrent::metainfo::Metainfo;
use rustorrent::peer::{run_peer, PeerConfig};
use rustorrent::picker::Bitfield;
use rustorrent::storage::{MemStorage, Storage};
use rustorrent::torrent::{generate_peer_id, Torrent};

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let a: Vec<usize> = std::env::args().skip(1).filter_map(|s| s.parse().ok()).collect();
    let mib = a.first().copied().unwrap_or(128);
    let piece = a.get(1).copied().unwrap_or(256) * 1024;
    let leechers = a.get(2).copied().unwrap_or(1);
    let pipeline = a.get(3).copied().unwrap_or(PeerConfig::default().pipeline);
    let active = a.get(4).copied().unwrap_or(PeerConfig::default().active_pieces);
    let fixed = std::env::var("FIXED").is_ok();
    let cfg = PeerConfig {
        pipeline,
        pipeline_max: if fixed { pipeline } else { 512 },
        active_pieces: active,
        ..PeerConfig::default()
    };
    let quiet = std::env::var("QUIET").is_ok();
    let size = mib << 20;

    let mut x = 0x2545F4914F6CDD1Du64;
    let data: Vec<u8> = (0..size)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect();
    let mut hashes = Vec::new();
    for c in data.chunks(piece) {
        hashes.extend_from_slice(&rustorrent::sha1_of(&[c]));
    }
    let mut info =
        format!("d6:lengthi{size}e4:name4:blob12:piece lengthi{piece}e6:pieces{}:", hashes.len()).into_bytes();
    info.extend_from_slice(&hashes);
    info.push(b'e');
    let mut tb = b"d4:info".to_vec();
    tb.extend_from_slice(&info);
    tb.push(b'e');
    let tb: &'static [u8] = Box::leak(tb.into_boxed_slice());
    let meta = Metainfo::parse(tb).unwrap();

    let st = MemStorage::new(size as u64);
    st.write_at(0, &data).unwrap();
    let seed = Torrent::new(&meta, st, generate_peer_id());
    seed.mark_have(&Bitfield::full(meta.num_pieces()));

    let buf_kb: u32 = std::env::var("BUF_KB").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let prefault = std::env::var("PREFAULT").is_ok();
    let listener = {
        let sock = TcpSocket::new_v4().unwrap();
        if buf_kb > 0 {
            sock.set_send_buffer_size(buf_kb * 1024).unwrap();
            sock.set_recv_buffer_size(buf_kb * 1024).unwrap();
        }
        sock.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        sock.listen(128).unwrap()
    };
    let addr = listener.local_addr().unwrap();
    let s2 = seed.clone();
    let cfg2 = cfg.clone();
    tokio::spawn(async move {
        loop {
            let (sock, _) = listener.accept().await.unwrap();
            sock.set_nodelay(true).ok();
            tokio::spawn(run_peer(s2.clone(), sock, false, cfg2.clone()));
        }
    });

    let delay_ms: u64 = std::env::var("DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let addr = if delay_ms > 0 { delay_proxy(addr, Duration::from_millis(delay_ms)).await } else { addr };
    let ls: Vec<_> =
        (0..leechers).map(|_| Torrent::new(&meta, MemStorage::new(size as u64), generate_peer_id())).collect();
    if prefault {
        for l in &ls {
            l.disk.storage().write_at(0, &vec![0u8; size]).unwrap();
        }
    }
    if !quiet {
        println!("{mib} MiB, {} KiB pieces, {leechers} leecher(s), pipeline {pipeline}{}, active pieces {active}, one-way delay {delay_ms} ms", piece >> 10, if fixed { " (fixed)" } else { " (adaptive)" });
    }
    let t0 = Instant::now();
    let mut waits = Vec::new();
    for l in &ls {
        let sock = {
            let s = TcpSocket::new_v4().unwrap();
            if buf_kb > 0 {
                s.set_send_buffer_size(buf_kb * 1024).unwrap();
                s.set_recv_buffer_size(buf_kb * 1024).unwrap();
            }
            s.connect(addr).await.unwrap()
        };
        sock.set_nodelay(true).ok();
        tokio::spawn(run_peer(l.clone(), sock, true, cfg.clone()));
        let mut rx = l.subscribe_done();
        waits.push(tokio::spawn(async move {
            while !*rx.borrow_and_update() {
                rx.changed().await.unwrap();
            }
            Instant::now()
        }));
    }
    let mut last = t0;
    for w in waits {
        last = last.max(w.await.unwrap());
    }
    let secs = (last - t0).as_secs_f64();
    if quiet {
        println!("{:.0}", (size * leechers) as f64 / secs / 1e6);
    } else {
        println!(
            "done in {:.2} s  ->  {:.0} MB/s per leecher, {:.0} MB/s aggregate",
            secs,
            size as f64 / secs / 1e6,
            (size * leechers) as f64 / secs / 1e6
        );
    }
    for (i, l) in ls.iter().enumerate() {
        let mut got = vec![0u8; size];
        l.disk.storage().read_at(0, &mut got).unwrap();
        assert!(got == data, "leecher {i} data mismatch");
    }
    #[cfg(feature = "stats")]
    if !quiet {
        use rustorrent::stats::{
            get, PIECES_FINISHED, SERVE_CALLS, SERVE_REQS, SOCK_READS, SOCK_READ_BYTES, SOCK_WRITES, SOCK_WRITE_BYTES,
        };
        let (sc, sr) = (get(&SERVE_CALLS), get(&SERVE_REQS));
        let (rd, rb) = (get(&SOCK_READS), get(&SOCK_READ_BYTES));
        let (wr, wb) = (get(&SOCK_WRITES), get(&SOCK_WRITE_BYTES));
        println!("stats: seeder serve batches {sc}, avg {:.1} requests/batch | socket reads {rd}, avg {:.0} KiB | socket writes {wr}, avg {:.0} KiB | pieces hashed {}",
            sr as f64 / sc.max(1) as f64, rb as f64 / rd.max(1) as f64 / 1024.0, wb as f64 / wr.max(1) as f64 / 1024.0, get(&PIECES_FINISHED));
    }
    if !quiet {
        println!("all {leechers} leecher(s) verified byte-for-byte");
    }
    let _: Arc<_> = seed;
}
