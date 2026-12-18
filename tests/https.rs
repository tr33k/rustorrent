//! HTTPS trackers, against fake trackers that speak real TLS with the certificates in tests/fixtures.
#![cfg(feature = "https")]
use rustorrent::engine::{Engine, EngineConfig, State};
use rustorrent::tracker::{announce_with, AnnounceParams, Event, TlsConfig, TrackerError};
use sha1::{Digest, Sha1};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const CA_PEM: &[u8] = include_bytes!("fixtures/ca.pem");
const CA_DER: &[u8] = include_bytes!("fixtures/ca.der");
const ROGUE_PEM: &[u8] = include_bytes!("fixtures/rogue-ca.pem");
const LOCALHOST: &[u8] = include_bytes!("fixtures/localhost.p12");
const WRONGHOST: &[u8] = include_bytes!("fixtures/wronghost.p12");
const UNTRUSTED: &[u8] = include_bytes!("fixtures/untrusted.p12");
const EXPIRED: &[u8] = include_bytes!("fixtures/expired.p12");

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}
fn params() -> AnnounceParams {
    AnnounceParams {
        info_hash: [7; 20],
        peer_id: [9; 20],
        port: 6881,
        uploaded: 0,
        downloaded: 0,
        left: 100,
        event: Event::Started,
        num_want: 50,
        key: 1,
    }
}
fn peers_body(peers: &[SocketAddr]) -> Vec<u8> {
    let compact: Vec<u8> = peers
        .iter()
        .flat_map(|p| match p {
            SocketAddr::V4(v) => [v.ip().octets().to_vec(), v.port().to_be_bytes().to_vec()].concat(),
            _ => unreachable!(),
        })
        .collect();
    let mut b = b"d8:intervali1800e5:peers".to_vec();
    b.extend(bstr(&compact));
    b.push(b'e');
    b
}
fn http_ok(body: &[u8]) -> Vec<u8> {
    let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
    r.extend_from_slice(body);
    r
}
fn redirect(to: &str) -> Vec<u8> {
    format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
}

/// A fake tracker. `identity` = Some((pkcs12, password)) makes it speak TLS. Returns its address and a
/// counter of requests it actually received (a failed TLS handshake never counts).
type Handler = Arc<dyn Fn(&str) -> Vec<u8> + Send + Sync>;
async fn serve(identity: Option<&[u8]>, handler: Handler) -> (SocketAddr, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let acceptor = identity.map(|p12| {
        let id = native_tls::Identity::from_pkcs12(p12, "test").expect("fixture identity must load");
        Arc::new(tokio_native_tls::TlsAcceptor::from(native_tls::TlsAcceptor::new(id).expect("acceptor")))
    });
    let h = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = l.accept().await else { return };
            let (acceptor, handler, hits) = (acceptor.clone(), handler.clone(), h.clone());
            tokio::spawn(async move {
                async fn talk<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
                    mut s: S,
                    handler: Handler,
                    hits: Arc<AtomicUsize>,
                ) {
                    let mut buf = vec![0u8; 8192];
                    let mut got = 0;
                    while !buf[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut buf[got..]).await {
                            Ok(n) if n > 0 => got += n,
                            _ => return,
                        }
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let head = String::from_utf8_lossy(&buf[..got]).to_string();
                    let reply = handler(&head);
                    let _ = s.write_all(&reply).await;
                    let _ = s.flush().await;
                    let _ = s.shutdown().await;
                }
                match acceptor {
                    Some(a) => {
                        if let Ok(s) = a.accept(tcp).await {
                            talk(s, handler, hits).await;
                        }
                    }
                    None => talk(tcp, handler, hits).await,
                }
            });
        }
    });
    (addr, hits)
}
fn answer(peers: Vec<SocketAddr>) -> Handler {
    Arc::new(move |_| http_ok(&peers_body(&peers)))
}
fn roots(certs: &[&[u8]]) -> TlsConfig {
    TlsConfig { extra_roots: certs.iter().map(|c| c.to_vec()).collect(), ..Default::default() }
}
const WAIT: Duration = Duration::from_secs(10);
fn peer(port: u16) -> SocketAddr {
    SocketAddr::from(([10, 1, 2, 3], port))
}

#[tokio::test]
async fn announces_to_a_trusted_https_tracker() {
    let (addr, hits) = serve(Some(LOCALHOST), answer(vec![peer(5001), peer(5002)])).await;
    let r = announce_with(&format!("https://localhost:{}/announce", addr.port()), &params(), WAIT, &roots(&[CA_PEM]))
        .await
        .expect("announce");
    assert_eq!(r.peers, vec![peer(5001), peer(5002)]);
    assert_eq!(r.interval, 1800);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_der_encoded_root_works_too_and_an_ip_literal_matches_the_certificate_ip() {
    let (addr, _) = serve(Some(LOCALHOST), answer(vec![peer(5003)])).await;
    let r = announce_with(&format!("https://localhost:{}/announce", addr.port()), &params(), WAIT, &roots(&[CA_DER]))
        .await
        .expect("der root");
    assert_eq!(r.peers, vec![peer(5003)]);
    let r = announce_with(&format!("https://127.0.0.1:{}/announce", addr.port()), &params(), WAIT, &roots(&[CA_PEM]))
        .await
        .expect("ip literal");
    assert_eq!(r.peers, vec![peer(5003)]);
}

#[tokio::test]
async fn query_parameters_survive_tls() {
    let seen = Arc::new(std::sync::Mutex::new(String::new()));
    let s2 = seen.clone();
    let (addr, _) = serve(
        Some(LOCALHOST),
        Arc::new(move |head| {
            *s2.lock().unwrap() = head.lines().next().unwrap().to_string();
            http_ok(&peers_body(&[]))
        }),
    )
    .await;
    announce_with(
        &format!("https://localhost:{}/announce?passkey=abc", addr.port()),
        &params(),
        WAIT,
        &roots(&[CA_PEM]),
    )
    .await
    .unwrap();
    let line = seen.lock().unwrap().clone();
    assert!(line.starts_with("GET /announce?passkey=abc&info_hash=%07%07"), "{line}");
    assert!(line.contains("&port=6881") && line.contains("&left=100"), "{line}");
}

#[tokio::test]
async fn an_untrusted_certificate_is_refused_before_anything_is_sent() {
    let (addr, hits) = serve(Some(UNTRUSTED), answer(vec![peer(1)])).await;
    // trusting the real CA does not help: this server's certificate comes from another one
    let e = announce_with(&format!("https://localhost:{}/announce", addr.port()), &params(), WAIT, &roots(&[CA_PEM]))
        .await
        .unwrap_err();
    assert!(matches!(e, TrackerError::Tls(_)), "{e:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 0, "no request may be sent over an unverified connection");
    // and the rogue CA is accepted only when we choose to trust it
    let r =
        announce_with(&format!("https://localhost:{}/announce", addr.port()), &params(), WAIT, &roots(&[ROGUE_PEM]))
            .await
            .expect("explicitly trusted");
    assert_eq!(r.peers, vec![peer(1)]);
}

#[tokio::test]
async fn a_certificate_for_another_host_name_is_refused() {
    let (addr, hits) = serve(Some(WRONGHOST), answer(vec![peer(1)])).await;
    let e = announce_with(&format!("https://localhost:{}/announce", addr.port()), &params(), WAIT, &roots(&[CA_PEM]))
        .await
        .unwrap_err();
    assert!(matches!(e, TrackerError::Tls(_)), "{e:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_expired_certificate_is_refused() {
    let (addr, hits) = serve(Some(EXPIRED), answer(vec![peer(1)])).await;
    let e = announce_with(&format!("https://localhost:{}/announce", addr.port()), &params(), WAIT, &roots(&[CA_PEM]))
        .await
        .unwrap_err();
    assert!(matches!(e, TrackerError::Tls(_)), "{e:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn extra_roots_are_additions_not_a_way_around_verification() {
    // a perfectly good server, but its CA is not in the system store and we gave no extra root
    let (addr, hits) = serve(Some(LOCALHOST), answer(vec![peer(1)])).await;
    let e =
        announce_with(&format!("https://localhost:{}/announce", addr.port()), &params(), WAIT, &TlsConfig::default())
            .await
            .unwrap_err();
    assert!(matches!(e, TrackerError::Tls(_)), "{e:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_unusable_root_certificate_is_an_error_not_silently_ignored() {
    let (addr, _) = serve(Some(LOCALHOST), answer(vec![])).await;
    let e = announce_with(
        &format!("https://localhost:{}/announce", addr.port()),
        &params(),
        WAIT,
        &roots(&[b"definitely not a certificate"]),
    )
    .await
    .unwrap_err();
    assert!(matches!(&e, TrackerError::Tls(m) if m.starts_with("unusable root certificate")), "{e:?}");
}

#[tokio::test]
async fn a_server_that_does_not_speak_tls_fails_cleanly_and_quickly() {
    let (addr, _) = serve(None, answer(vec![peer(1)])).await;
    let t0 = std::time::Instant::now();
    let e = announce_with(
        &format!("https://localhost:{}/announce", addr.port()),
        &params(),
        Duration::from_secs(5),
        &roots(&[CA_PEM]),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, TrackerError::Tls(_) | TrackerError::Io(_) | TrackerError::Timeout), "{e:?}");
    assert!(t0.elapsed() < Duration::from_secs(6));
    // nothing listening at all
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let e = announce_with(
        &format!("https://127.0.0.1:{dead}/announce"),
        &params(),
        Duration::from_secs(5),
        &roots(&[CA_PEM]),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, TrackerError::Io(_) | TrackerError::Timeout), "{e:?}");
}

#[tokio::test]
async fn a_cut_off_reply_is_not_mistaken_for_an_answer() {
    let (addr, _) = serve(
        Some(LOCALHOST),
        Arc::new(|_| {
            let body = peers_body(&[peer(1)]);
            let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
            r.extend_from_slice(&body[..body.len() / 2]); // promises more than it sends
            r
        }),
    )
    .await;
    let r =
        announce_with(&format!("https://localhost:{}/announce", addr.port()), &params(), WAIT, &roots(&[CA_PEM])).await;
    assert!(r.is_err(), "a truncated body must not parse as success: {r:?}");
}

#[tokio::test]
async fn redirects_may_go_up_to_https_but_never_down_to_http() {
    // http -> https: followed
    let (secure, _) = serve(Some(LOCALHOST), answer(vec![peer(7)])).await;
    let to = format!("https://localhost:{}/final/announce", secure.port());
    let (plain, plain_hits) = serve(None, Arc::new(move |_| redirect(&to))).await;
    let r = announce_with(&format!("http://127.0.0.1:{}/announce", plain.port()), &params(), WAIT, &roots(&[CA_PEM]))
        .await
        .expect("upgrade redirect");
    assert_eq!(r.peers, vec![peer(7)]);
    assert_eq!(plain_hits.load(Ordering::SeqCst), 1);

    // https -> http: refused, and the plain server is never contacted
    let (victim, victim_hits) = serve(None, answer(vec![peer(8)])).await;
    let down = format!("http://127.0.0.1:{}/announce", victim.port());
    let (secure2, _) = serve(Some(LOCALHOST), Arc::new(move |_| redirect(&down))).await;
    let e =
        announce_with(&format!("https://localhost:{}/announce", secure2.port()), &params(), WAIT, &roots(&[CA_PEM]))
            .await
            .unwrap_err();
    assert!(matches!(&e, TrackerError::Tls(m) if m.contains("redirect")), "{e:?}");
    assert_eq!(victim_hits.load(Ordering::SeqCst), 0, "the downgrade target must not be contacted");
}

#[tokio::test]
async fn a_relative_redirect_stays_on_https() {
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    let (addr, hits) = serve(
        Some(LOCALHOST),
        Arc::new(move |head| {
            if n2.fetch_add(1, Ordering::SeqCst) == 0 {
                assert!(head.starts_with("GET /first/announce"));
                redirect("/second/announce")
            } else {
                assert!(head.starts_with("GET /second/announce"), "{head}");
                http_ok(&peers_body(&[peer(9)]))
            }
        }),
    )
    .await;
    let r =
        announce_with(&format!("https://localhost:{}/first/announce", addr.port()), &params(), WAIT, &roots(&[CA_PEM]))
            .await
            .expect("relative redirect");
    assert_eq!(r.peers, vec![peer(9)]);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

// ---------------------------------------------------------------- through the engine

fn torrent(content: &[u8], announce: &str) -> Vec<u8> {
    let mut pieces = Vec::new();
    for c in content.chunks(32 * 1024) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    let mut t = b"d8:announce".to_vec();
    t.extend(bstr(announce.as_bytes()));
    t.extend(b"4:infod6:lengthi");
    t.extend(content.len().to_string().bytes());
    t.extend(b"e4:name4:blob12:piece lengthi32768e6:pieces");
    t.extend(bstr(&pieces));
    t.extend(b"ee");
    t
}
struct Tmp(std::path::PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-https-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn ecfg(tls: TlsConfig) -> EngineConfig {
    EngineConfig {
        listen: Some("127.0.0.1:0".parse().unwrap()),
        tracker_min_interval: Duration::from_millis(100),
        tracker_retry: Duration::from_millis(100),
        tracker_max_retry: Duration::from_millis(300),
        tracker_timeout: Duration::from_secs(3),
        tracker_tls: tls,
        ..Default::default()
    }
}

#[tokio::test]
async fn an_engine_finds_its_peer_through_an_https_tracker_and_downloads() {
    let data: Vec<u8> = (0..300_000).map(|i| ((i * 13) ^ (i >> 4)) as u8).collect();
    let (sd, dd) = (Tmp::new("seed"), Tmp::new("leech"));
    std::fs::write(sd.0.join("blob"), &data).unwrap();
    let seeder = Engine::start(ecfg(TlsConfig::default())).await.unwrap();
    let seed_addr = seeder.listen_addr().unwrap();
    let (tracker, hits) =
        serve(Some(LOCALHOST), answer(vec![SocketAddr::from(([127, 0, 0, 1], seed_addr.port()))])).await;
    let t = torrent(&data, &format!("https://localhost:{}/announce", tracker.port()));
    let s = seeder.add_torrent(&t, &sd.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), s.wait_complete()).await.expect("seed check");

    // trusting the CA: found through the tracker alone (no add_peer, no DHT)
    let leech = Engine::start(ecfg(roots(&[CA_PEM]))).await.unwrap();
    let h = leech.add_torrent(&t, &dd.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), h.wait_complete()).await.expect("download through the https tracker");
    assert_eq!(std::fs::read(dd.0.join("blob")).unwrap(), data);
    let st = h.stats().tracker.expect("tracker status");
    assert!(st.error.is_none() && st.url.as_deref().is_some_and(|u| u.starts_with("https://")), "{st:?}");
    assert!(hits.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn an_engine_that_does_not_trust_the_tracker_reports_why_and_gets_no_peers() {
    let data: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
    let (sd, dd) = (Tmp::new("seed2"), Tmp::new("leech2"));
    std::fs::write(sd.0.join("blob"), &data).unwrap();
    let seeder = Engine::start(ecfg(TlsConfig::default())).await.unwrap();
    let (tracker, hits) =
        serve(Some(LOCALHOST), answer(vec![SocketAddr::from(([127, 0, 0, 1], seeder.listen_addr().unwrap().port()))]))
            .await;
    let t = torrent(&data, &format!("https://localhost:{}/announce", tracker.port()));
    let s = seeder.add_torrent(&t, &sd.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), s.wait_complete()).await.expect("seed check");

    let leech = Engine::start(ecfg(TlsConfig::default())).await.unwrap(); // does not trust the test CA
    let h = leech.add_torrent(&t, &dd.0).await.unwrap();
    // the verdict can take a couple of seconds: Windows tries to look an unknown root up before giving up
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while h.stats().tracker.is_none() && std::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let st = h.stats();
    assert_eq!((st.state, st.peers), (State::Downloading, 0), "no verified tracker, no peers");
    let err = st.tracker.and_then(|t| t.error).expect("the failure is reported");
    assert!(err.contains("tls"), "{err}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------- the command line

fn run_cli(args: Vec<String>, secs: u64) -> std::process::Output {
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_rustorrent"))
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        if c.try_wait().unwrap().is_some() {
            return c.wait_with_output().unwrap();
        }
        if std::time::Instant::now() > end {
            let _ = c.kill();
            let o = c.wait_with_output().unwrap();
            panic!(
                "CLI did not exit in {secs}s\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test]
async fn the_command_line_downloads_through_an_https_tracker_with_ca_cert() {
    let data: Vec<u8> = (0..200_000).map(|i| ((i * 7) ^ (i >> 3)) as u8).collect();
    let (sd, dd) = (Tmp::new("cli-seed"), Tmp::new("cli-leech"));
    std::fs::write(sd.0.join("blob"), &data).unwrap();
    let seeder = Engine::start(ecfg(TlsConfig::default())).await.unwrap();
    let (tracker, _) =
        serve(Some(LOCALHOST), answer(vec![SocketAddr::from(([127, 0, 0, 1], seeder.listen_addr().unwrap().port()))]))
            .await;
    let t = torrent(&data, &format!("https://localhost:{}/announce", tracker.port()));
    let s = seeder.add_torrent(&t, &sd.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), s.wait_complete()).await.expect("seed check");
    let tf = dd.0.join("x.torrent");
    std::fs::write(&tf, &t).unwrap();
    let ca = format!("{}/tests/fixtures/ca.pem", env!("CARGO_MANIFEST_DIR"));
    let out = dd.0.join("out");
    let args = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = ["--no-seed", "--no-listen", "--no-dht", "-o", out.to_str().unwrap()]
            .iter()
            .map(|s| s.to_string())
            .collect();
        v.extend(extra.iter().map(|s| s.to_string()));
        v.push(tf.to_str().unwrap().to_string());
        v
    };
    // a missing CA file is a clear failure, not a silent fallback
    let o = tokio::task::spawn_blocking({
        let a = args(&["--ca-cert", "no-such-file.pem"]);
        move || run_cli(a, 20)
    })
    .await
    .unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("cannot read no-such-file.pem"));
    // with the CA, the download completes with the tracker as its only source
    let o = tokio::task::spawn_blocking({
        let a = args(&["--ca-cert", &ca]);
        move || run_cli(a, 40)
    })
    .await
    .unwrap();
    assert!(
        o.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(std::fs::read(out.join("blob")).unwrap(), data);
}
