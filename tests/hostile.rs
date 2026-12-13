//! A running engine under attack over loopback: junk connections, junk packets, lying trackers. It must
//! stay up, still serve an honest peer, and let go of everything the attackers held.
use rustorrent::dht::DhtConfig;
use rustorrent::engine::{Engine, EngineConfig};
use rustorrent::metainfo::Metainfo;
use rustorrent::peer::PeerConfig;
use sha1::{Digest, Sha1};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
    fn bytes(&mut self, max: usize) -> Vec<u8> {
        (0..self.below(max)).map(|_| self.below(256) as u8).collect()
    }
    fn damage(&mut self, mut v: Vec<u8>) -> Vec<u8> {
        for _ in 0..self.below(4) {
            let at = self.below(v.len());
            v[at] ^= self.below(256) as u8;
        }
        if self.below(5) == 0 {
            v.truncate(self.below(v.len()));
        }
        v
    }
}

fn torrent(content: &[u8], announce: &[String]) -> Vec<u8> {
    let mut pieces = Vec::new();
    for c in content.chunks(32768) {
        pieces.extend_from_slice(&Sha1::digest(c));
    }
    let mut t = b"d".to_vec();
    if !announce.is_empty() {
        t.extend(b"13:announce-listl");
        for a in announce {
            t.extend(format!("l{}:{a}e", a.len()).bytes());
        }
        t.extend(b"e");
    }
    t.extend(
        format!("4:infod6:lengthi{}e4:name4:blob12:piece lengthi32768e6:pieces{}:", content.len(), pieces.len())
            .bytes(),
    );
    t.extend(pieces);
    t.extend(b"ee");
    t
}

fn frame(id: u8, body: &[u8]) -> Vec<u8> {
    let mut f = (body.len() as u32 + 1).to_be_bytes().to_vec();
    f.push(id);
    f.extend_from_slice(body);
    f
}

/// Messages a hostile but connected peer might send, with wild numbers.
fn nonsense(rng: &mut Rng) -> Vec<u8> {
    let wild = |rng: &mut Rng| [0u32, 1, 15, 16, 16384, 1 << 17, 1 << 23, u32::MAX, 7][rng.below(9)].to_be_bytes();
    let mut out = Vec::new();
    for _ in 0..rng.below(40) {
        let m = match rng.below(8) {
            0 => frame(rng.below(22) as u8, &rng.bytes(24)),
            1 => frame(6, &[wild(rng), wild(rng), wild(rng)].concat()),
            2 => frame(7, &[&wild(rng)[..], &wild(rng), &rng.bytes(100)].concat()),
            3 => frame(4, &wild(rng)),
            4 => frame(5, &rng.bytes(40)),
            5 => {
                let body = rng.damage(b"\0d1:md11:ut_metadatai2e6:ut_pexi1ee13:metadata_sizei500e1:pi1ee".to_vec());
                frame(20, &body)
            }
            6 => {
                let body = rng.damage(b"\x01d8:msg_typei0e5:piecei4294967295ee".to_vec());
                frame(20, &body)
            }
            _ => {
                let mut f = (u32::from_be_bytes(wild(rng))).to_be_bytes().to_vec();
                f.extend(rng.bytes(30));
                f
            }
        };
        out.extend(m);
    }
    out
}

async fn attack_tcp(to: SocketAddr, hash: [u8; 20], seed: u64) {
    let mut rng = Rng(seed);
    let Ok(mut s) = TcpStream::connect(to).await else { return };
    let mut hello = b"\x13BitTorrent protocol\0\0\0\0\0\x10\0\x05".to_vec();
    hello.extend(hash);
    hello.extend([b'x'; 20]);
    let out = match rng.below(5) {
        0 => rng.bytes(1500),
        1 => rng.damage(hello),
        _ => [hello, nonsense(&mut rng)].concat(),
    };
    let _ = s.write_all(&out).await;
    let mut sink = [0u8; 4096];
    let _ = tokio::time::timeout(Duration::from_millis(30), s.read(&mut sink)).await;
}

async fn attack_udp(to: SocketAddr, seed: u64) {
    let mut rng = Rng(seed);
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let id = [9u8; 20];
    let query = |q: &str, extra: &str| {
        let mut m = b"d1:ad2:id20:".to_vec();
        m.extend(id);
        m.extend(extra.bytes());
        m.extend(format!("e1:q{}:{q}1:t2:aa1:y1:qe", q.len()).bytes());
        m
    };
    for i in 0..400 {
        let packet = match rng.below(5) {
            0 => rng.bytes(1400),
            1 => rng.damage(query("get_peers", "9:info_hash20:aaaaaaaaaaaaaaaaaaaa")),
            2 => rng.damage(query("announce_peer", "9:info_hash20:aaaaaaaaaaaaaaaaaaaa4:porti70000e5:token3:abc")),
            3 => rng.damage(
                b"d1:rd2:id20:aaaaaaaaaaaaaaaaaaaa5:nodes26:aaaaaaaaaaaaaaaaaaaaaaaaaae1:t2:aa1:y1:re".to_vec(),
            ),
            // a uTP SYN or data packet
            _ => {
                let mut p = vec![if rng.below(2) == 0 { 0x41 } else { 0x01 }, 0];
                p.extend(rng.bytes(40));
                p
            }
        };
        let _ = s.send_to(&packet, to).await;
        if i % 50 == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// Answers HTTP and UDP announces with damaged replies.
async fn lying_trackers() -> Vec<String> {
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let urls =
        vec![format!("http://{}/announce", http.local_addr().unwrap()), format!("udp://{}", udp.local_addr().unwrap())];
    tokio::spawn(async move {
        let mut rng = Rng(77);
        while let Ok((mut s, _)) = http.accept().await {
            let mut req = [0u8; 2048];
            let _ = s.read(&mut req).await;
            let body = rng.damage(b"d8:intervali1e5:peers6:\x7f\0\0\x01\0\x01e".to_vec());
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
            let reply = rng.damage([head, body].concat());
            let _ = s.write_all(&reply).await;
        }
    });
    tokio::spawn(async move {
        let mut rng = Rng(88);
        let mut req = [0u8; 2048];
        while let Ok((n, from)) = udp.recv_from(&mut req).await {
            if n < 16 {
                continue;
            }
            // connect replies are 16 bytes: action 0, the transaction id, a connection id
            let mut r = req[8..16].to_vec();
            r.extend([1u8; 12]);
            r.extend(rng.bytes(20));
            let r = if rng.below(3) == 0 { rng.damage(r) } else { r };
            let _ = udp.send_to(&r, from).await;
        }
    });
    urls
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attacked_engine_stays_up_and_serves_honest_peers() {
    let root = std::env::temp_dir().join(format!("tc-hostile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("seed")).unwrap();
    let data: Vec<u8> = (0..700_000).map(|i| ((i * 31) ^ (i >> 7)) as u8).collect();
    std::fs::write(root.join("seed").join("blob"), &data).unwrap();
    let meta = torrent(&data, &lying_trackers().await);
    let hash = Metainfo::parse(&meta).unwrap().info_hash;

    let config = || EngineConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        dht: Some(DhtConfig { bind: "127.0.0.1:0".parse().unwrap(), bootstrap: vec![], ..Default::default() }),
        peer: PeerConfig { handshake_timeout: Duration::from_secs(1), ..Default::default() },
        ..Default::default()
    };
    let seeder = Engine::start(config()).await.unwrap();
    let handle = seeder.add_torrent(&meta, root.join("seed")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), handle.wait_complete()).await.unwrap();
    let tcp = seeder.listen_addr().unwrap();
    let udp = seeder.utp_addr().unwrap();

    let waves: usize = std::env::var("RUSTORRENT_HOSTILE_WAVES").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
    for wave in 0..waves {
        let attacks: Vec<_> =
            (0..60).map(|i| tokio::spawn(attack_tcp(tcp, hash, (wave * 100 + i + 1) as u64))).collect();
        let packets = tokio::spawn(attack_udp(udp, wave as u64 + 1));
        for a in attacks {
            a.await.unwrap();
        }
        packets.await.unwrap();
    }

    let leecher = Engine::start(config()).await.unwrap();
    let got = leecher.add_torrent(&meta, root.join("leech")).await.unwrap();
    // The attackers share our address here, so until their half-open connections lapse their per-address share is
    // full and we may be turned away. Dialing again must then work: a share that is never given back would not.
    let served = async {
        loop {
            got.add_peer(tcp);
            if tokio::time::timeout(Duration::from_millis(500), got.wait_complete()).await.is_ok() {
                break;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), served).await.expect("an honest peer is still served");
    assert!(std::fs::read(root.join("leech").join("blob")).unwrap() == data, "content differs");
    assert!(std::fs::read(root.join("seed").join("blob")).unwrap() == data, "the attack changed our files");

    assert!(leecher.shutdown_graceful(Duration::from_secs(5)).await);
    for _ in 0..200 {
        if handle.peers().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(handle.peers().is_empty(), "attackers still hold {} slots", handle.peers().len());
    assert!(seeder.shutdown_graceful(Duration::from_secs(10)).await, "did not shut down cleanly");
    let _ = std::fs::remove_dir_all(&root);
}
