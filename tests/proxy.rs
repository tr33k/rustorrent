//! Downloading through a SOCKS5 proxy, against a small one on loopback that notes what it is asked for.
use rustorrent::engine::{Engine, EngineConfig, UtpMode};
use rustorrent::proxy::Proxy;
use sha1::{Digest, Sha1};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PLEN: usize = 32 * 1024;
/// A name that resolves nowhere: only the proxy can reach it.
const TRACKER: &str = "tracker.invalid";

/// Serve one client; `tracker` is where the name above really lives.
async fn serve(mut c: TcpStream, password: bool, tracker: SocketAddr, log: Arc<Mutex<Vec<String>>>) -> Option<()> {
    let mut hello = [0; 3];
    c.read_exact(&mut hello).await.ok()?;
    c.write_all(&[5, hello[2]]).await.ok()?;
    if password {
        let mut head = [0; 2];
        c.read_exact(&mut head).await.ok()?;
        let mut user = vec![0; usize::from(head[1])];
        c.read_exact(&mut user).await.ok()?;
        let mut pass = vec![0; usize::from(c.read_u8().await.ok()?)];
        c.read_exact(&mut pass).await.ok()?;
        let ok = user == b"me" && pass == b"right";
        c.write_all(&[1, u8::from(!ok)]).await.ok()?;
        ok.then_some(())?;
    }
    let mut head = [0; 4];
    c.read_exact(&mut head).await.ok()?;
    let host = match head[3] {
        1 => {
            let mut a = [0; 4];
            c.read_exact(&mut a).await.ok()?;
            std::net::Ipv4Addr::from(a).to_string()
        }
        3 => {
            let mut name = vec![0; usize::from(c.read_u8().await.ok()?)];
            c.read_exact(&mut name).await.ok()?;
            String::from_utf8(name).ok()?
        }
        _ => return None,
    };
    let port = c.read_u16().await.ok()?;
    log.lock().unwrap().push(format!("{host}:{port}"));
    let mut up = match host.as_str() {
        TRACKER => TcpStream::connect(tracker).await.ok()?,
        _ => TcpStream::connect((host.as_str(), port)).await.ok()?,
    };
    c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
    tokio::io::copy_bidirectional(&mut c, &mut up).await.ok()?;
    Some(())
}

async fn socks(password: bool, tracker: SocketAddr) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    tokio::spawn(async move {
        while let Ok((c, _)) = l.accept().await {
            tokio::spawn(serve(c, password, tracker, seen.clone()));
        }
    });
    (addr, log)
}

/// An HTTP tracker that always names one peer.
async fn tracker(peer: SocketAddr) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = l.accept().await {
            let mut request = [0; 2048];
            let _ = c.read(&mut request).await;
            let SocketAddr::V4(p) = peer else { unreachable!() };
            let mut body = b"d8:intervali60e5:peers6:".to_vec();
            body.extend_from_slice(&p.ip().octets());
            body.extend_from_slice(&p.port().to_be_bytes());
            body.push(b'e');
            let mut reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
            reply.extend(body);
            let _ = c.write_all(&reply).await;
        }
    });
    addr
}

fn data() -> Vec<u8> {
    (0..200_000).map(|i| (i % 239) as u8).collect()
}

fn torrent(announce: Option<&str>) -> Vec<u8> {
    let data = data();
    let mut pieces = Vec::new();
    for c in data.chunks(PLEN) {
        pieces.extend_from_slice(&Sha1::digest(c));
    }
    let announce = announce.map_or(String::new(), |a| format!("8:announce{}:{a}", a.len()));
    let mut t = format!(
        "d{announce}4:infod6:lengthi{}e4:name4:blob12:piece lengthi{PLEN}e6:pieces{}:",
        data.len(),
        pieces.len()
    )
    .into_bytes();
    t.extend(pieces);
    t.extend_from_slice(b"ee");
    t
}

fn dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("tc-proxy-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

async fn seeder(tag: &str) -> (Engine, SocketAddr) {
    let d = dir(&format!("{tag}-seed"));
    std::fs::write(d.join("blob"), data()).unwrap();
    let cfg = EngineConfig { listen: Some("127.0.0.1:0".parse().unwrap()), utp: UtpMode::Off, ..Default::default() };
    let e = Engine::start(cfg).await.unwrap();
    e.add_torrent(&torrent(None), &d).await.unwrap().wait_complete().await;
    let addr = e.listen_addr().unwrap();
    (e, addr)
}

/// Leech with the proxy at `url`, learning of the seeder only from the tracker.
async fn download(tag: &str, url: &str) -> bool {
    let cfg = EngineConfig { proxy: Some(url.parse::<Proxy>().unwrap()), ..Default::default() };
    let e = Engine::start(cfg).await.unwrap();
    assert!(e.listen_addr().is_none(), "nothing may connect to us behind a proxy");
    let t = torrent(Some(&format!("http://{TRACKER}:6969/announce")));
    let d = dir(tag);
    let h = e.add_torrent(&t, &d).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), h.wait_complete()).await.is_ok()
}

#[tokio::test]
async fn trackers_and_peers_are_reached_through_the_proxy() {
    let (_seed, addr) = seeder("through").await;
    let (proxy, log) = socks(false, tracker(addr).await).await;
    assert!(download("through", &format!("socks5://{proxy}")).await);
    let log = log.lock().unwrap();
    assert!(log.contains(&format!("{TRACKER}:6969")), "the name is for the proxy to resolve: {log:?}");
    assert!(log.contains(&addr.to_string()), "{log:?}");
}

#[tokio::test]
async fn passwords_are_sent_and_a_wrong_one_gets_nowhere() {
    let (_seed, addr) = seeder("auth").await;
    let (proxy, log) = socks(true, tracker(addr).await).await;
    assert!(!download("auth-bad", &format!("socks5://me:wrong@{proxy}")).await);
    assert!(log.lock().unwrap().is_empty(), "nothing is asked of a proxy that would not let us in");
    assert!(download("auth-ok", &format!("socks5://me:right@{proxy}")).await);
}

#[tokio::test]
async fn a_dead_proxy_means_no_connection_at_all() {
    let (_seed, addr) = seeder("dead").await;
    let e = Engine::start(EngineConfig { proxy: Some("socks5://127.0.0.1:1".parse().unwrap()), ..Default::default() })
        .await
        .unwrap();
    let h = e.add_torrent(&torrent(None), dir("dead")).await.unwrap();
    h.add_peer(addr);
    assert!(tokio::time::timeout(Duration::from_secs(3), h.wait_complete()).await.is_err(), "no way around the proxy");
}

#[tokio::test]
async fn what_cannot_be_proxied_is_refused() {
    use rustorrent::tracker::{announce_with, AnnounceParams, Event, TlsConfig, TrackerError};
    let tls = TlsConfig { proxy: Some("socks5://127.0.0.1:1".parse().unwrap()), ..Default::default() };
    let p = AnnounceParams {
        info_hash: [1; 20],
        peer_id: [2; 20],
        port: 1,
        uploaded: 0,
        downloaded: 0,
        left: 0,
        event: Event::Started,
        num_want: 10,
        key: 0,
    };
    let r = announce_with("udp://127.0.0.1:9", &p, Duration::from_secs(1), &tls).await;
    assert!(matches!(r, Err(TrackerError::Unsupported(_))), "{r:?}");
    let cfg = EngineConfig { proxy: tls.proxy, utp: UtpMode::Only, ..Default::default() };
    assert!(Engine::start(cfg).await.is_err());
}
