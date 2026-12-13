//! Dependency-free micro-benchmarks. Run: cargo run --release --example bench
use rustorrent::{
    bencode,
    disk::{Disk, BLOCK},
    metainfo::Metainfo,
    picker::{Bitfield, Picker},
    storage::{FileStorage, Layout, MemStorage},
    wire::Message,
};
use sha1::{Digest, Sha1};
use std::hint::black_box;
use std::time::Instant;

fn big_torrent(pieces: usize) -> Vec<u8> {
    let mut hashes = Vec::with_capacity(pieces * 20);
    for i in 0..pieces {
        hashes.extend_from_slice(&[(i % 251) as u8; 20]);
    }
    let len = pieces as u64 * 262144;
    let mut info = format!("d6:lengthi{len}e4:name4:test12:piece lengthi262144e6:pieces{}:", hashes.len()).into_bytes();
    info.extend_from_slice(&hashes);
    info.push(b'e');
    let mut t = b"d8:announce23:http://tracker.test/ann4:info".to_vec();
    t.extend_from_slice(&info);
    t.push(b'e');
    t
}

/// Run `f` repeatedly for ~0.5 s after a warm-up and report the best per-iteration time.
fn bench<R>(name: &str, bytes: Option<usize>, units: Option<(usize, &str)>, mut f: impl FnMut() -> R) {
    for _ in 0..3 {
        black_box(f());
    }
    let mut best = f64::MAX;
    let start = Instant::now();
    let mut iters = 0;
    while start.elapsed().as_secs_f64() < 0.5 || iters < 5 {
        let t = Instant::now();
        black_box(f());
        best = best.min(t.elapsed().as_secs_f64());
        iters += 1;
    }
    let mut line = format!("{name:<42} {:>10.1} us", best * 1e6);
    if let Some(b) = bytes {
        line += &format!("  {:>8.0} MB/s", b as f64 / best / 1e6);
    }
    if let Some((n, u)) = units {
        line += &format!("  {:>8.1} M{u}/s", n as f64 / best / 1e6);
    }
    println!("{line}");
}

fn main() {
    let t = big_torrent(100_000);
    println!("torrent file: {} bytes, 100000 pieces\n", t.len());
    bench("bencode decode (skips pieces blob by length)", None, None, || bencode::decode(&t).unwrap());
    bench("metainfo parse (incl. SHA-1 infohash)", Some(t.len()), None, || Metainfo::parse(&t).unwrap());

    let mut wire = Vec::new();
    for i in 0..1000u32 {
        Message::Request { index: i, begin: 0, length: 16384 }.encode_into(&mut wire);
    }
    bench("wire decode 1000 requests", Some(wire.len()), Some((1000, "msg")), || {
        let mut buf = &wire[..];
        let mut n = 0;
        while let Some((_, used)) = Message::decode(buf).unwrap() {
            buf = &buf[used..];
            n += 1;
        }
        n
    });

    let n = 100_000;
    let peer = Bitfield::full(n);
    bench("picker: pick all 100k pieces (1 peer)", None, Some((n, "pick")), || {
        let mut p = Picker::new(n);
        p.peer_joined(&peer);
        let mut c = 0;
        while p.pick(&peer).is_some() {
            c += 1;
        }
        c
    });

    // ---- disk layer ----
    let size: usize = 64 << 20;
    let piece = 256 * 1024;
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
        hashes.extend_from_slice(&Sha1::digest(c));
    }
    let mut info =
        format!("d6:lengthi{size}e4:name4:blob12:piece lengthi{piece}e6:pieces{}:", hashes.len()).into_bytes();
    info.extend_from_slice(&hashes);
    info.push(b'e');
    let mut torrent = b"d4:info".to_vec();
    torrent.extend_from_slice(&info);
    torrent.push(b'e');
    let meta = Metainfo::parse(&torrent).unwrap();
    println!("\ndisk layer: {} MiB payload, {} KiB pieces", size >> 20, piece >> 10);

    bench("add_block -> verified pieces (RAM storage)", Some(size), None, || {
        let d = Disk::new(&meta, MemStorage::new(size as u64));
        for p in 0..d.num_pieces() {
            let base = p * piece;
            let mut off = 0;
            while off < piece {
                d.add_block(p as u32, off as u32, &data[base + off..base + off + BLOCK as usize]).unwrap();
                off += BLOCK as usize;
            }
        }
    });

    let root = std::env::temp_dir().join(format!("tc-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let st = FileStorage::new(&root, Layout::from_metainfo(&meta));
    st.prepare().unwrap();
    let disk = Disk::new(&meta, st);
    let t = Instant::now();
    for p in 0..disk.num_pieces() {
        let base = p * piece;
        for off in (0..piece).step_by(BLOCK as usize) {
            disk.add_block(p as u32, off as u32, &data[base + off..base + off + BLOCK as usize]).unwrap();
        }
    }
    let secs = t.elapsed().as_secs_f64();
    println!(
        "{:<42} {:>10.1} ms  {:>8.0} MB/s",
        "add_block -> verified -> file (cold write)",
        secs * 1e3,
        size as f64 / secs / 1e6
    );
    for threads in [1usize, 2, 4] {
        bench(&format!("recheck from files, {threads} thread(s)"), Some(size), None, || {
            disk.recheck(threads).count_ones()
        });
    }
    drop(disk);
    let _ = std::fs::remove_dir_all(&root);
    println!("\n(recheck reads hit the OS page cache; cold-disk numbers will be lower)");
}
