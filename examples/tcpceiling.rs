//! How fast can plain TCP loopback move bytes on this machine? (no torrent code)
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Instant;

fn main() {
    let total: usize = 256 << 20;
    for (label, wchunk, rchunk) in [
        ("std blocking, 256KiB writes / 128KiB reads", 256 << 10, 128 << 10),
        ("std blocking, 1MiB writes / 1MiB reads", 1 << 20, 1 << 20),
        ("std blocking, 16KiB writes / 16KiB reads", 16 << 10, 16 << 10),
    ] {
        let mut best = f64::MAX;
        for _ in 0..5 {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = l.local_addr().unwrap();
            let tx = std::thread::spawn(move || {
                let mut s = TcpStream::connect(addr).unwrap();
                s.set_nodelay(true).ok();
                let buf = vec![0xA5u8; wchunk];
                let mut sent = 0;
                while sent < total {
                    s.write_all(&buf).unwrap();
                    sent += buf.len();
                }
            });
            let (mut r, _) = l.accept().unwrap();
            let mut buf = vec![0u8; rchunk];
            let t = Instant::now();
            let mut got = 0;
            while got < total {
                let n = r.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                got += n;
            }
            best = best.min(t.elapsed().as_secs_f64());
            tx.join().unwrap();
        }
        println!("{label:<48} {:>6.0} MB/s (best of 5)", total as f64 / best / 1e6);
    }
}
