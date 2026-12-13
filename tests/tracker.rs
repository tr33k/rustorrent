use rustorrent::tracker::{announce, AnnounceParams, Event, TrackerError, TrackerList};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

fn params(event: Event) -> AnnounceParams {
    let mut info_hash = [0xAB; 20];
    info_hash[0] = 0x00;
    info_hash[1] = b' ';
    AnnounceParams {
        info_hash,
        peer_id: *b"-RO0001-abcdefghijkl",
        port: 6881,
        uploaded: 11,
        downloaded: 22,
        left: 33,
        event,
        num_want: 40,
        key: 0xDEADBEEF,
    }
}
const T: Duration = Duration::from_secs(5);

/// Serve each connection with the next canned raw response; record request heads.
async fn http_mock(responses: Vec<Vec<u8>>) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    tokio::spawn(async move {
        for resp in responses {
            let Ok((mut s, _)) = l.accept().await else { return };
            let mut buf = vec![0u8; 4096];
            let mut got = 0;
            while !buf[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut buf[got..]).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                got += n;
            }
            seen2.lock().unwrap().push(String::from_utf8_lossy(&buf[..got]).to_string());
            let _ = s.write_all(&resp).await;
            let _ = s.shutdown().await;
        }
    });
    (addr, seen)
}
fn ok(body: &[u8]) -> Vec<u8> {
    let mut v = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    v.extend_from_slice(body);
    v
}
fn peers_body() -> Vec<u8> {
    let mut b = b"d8:completei3e10:incompletei1e8:intervali1800e5:peers12:".to_vec();
    b.extend_from_slice(&[10, 0, 0, 1, 0x1a, 0xe1, 10, 0, 0, 2, 0x1a, 0xe2]);
    b.push(b'e');
    b
}

#[tokio::test]
async fn http_request_is_well_formed_and_reply_parsed() {
    let (addr, seen) = http_mock(vec![ok(&peers_body())]).await;
    let r = announce(&format!("http://{addr}/announce?passkey=xyz"), &params(Event::Started), T).await.unwrap();
    assert_eq!(r.interval, 1800);
    assert_eq!((r.seeders, r.leechers), (Some(3), Some(1)));
    assert_eq!(r.peers, vec!["10.0.0.1:6881".parse().unwrap(), "10.0.0.2:6882".parse().unwrap()]);
    let req = seen.lock().unwrap()[0].clone();
    let line = req.lines().next().unwrap();
    assert!(line.starts_with("GET /announce?passkey=xyz&info_hash=%00%20%AB%AB"), "{line}");
    for want in [
        "&port=6881",
        "&uploaded=11",
        "&downloaded=22",
        "&left=33",
        "&compact=1",
        "&numwant=40",
        "&key=deadbeef",
        "&event=started",
    ] {
        assert!(line.contains(want), "{want} missing in {line}");
    }
    assert!(line.contains("&peer_id=-RO0001-abcdefghijkl"));
    assert!(req.contains("Host: 127.0.0.1:") && req.contains("Connection: close"));
    // no event parameter for a regular announce
    let (addr, seen) = http_mock(vec![ok(&peers_body())]).await;
    announce(&format!("http://{addr}/announce"), &params(Event::None), T).await.unwrap();
    assert!(!seen.lock().unwrap()[0].contains("event="));
}

#[tokio::test]
async fn http_chunked_redirect_and_errors() {
    // chunked reply
    let body = peers_body();
    let mut chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for c in body.chunks(7) {
        chunked.extend(format!("{:x}\r\n", c.len()).bytes());
        chunked.extend_from_slice(c);
        chunked.extend(b"\r\n");
    }
    chunked.extend(b"0\r\n\r\n");
    let (addr, _) = http_mock(vec![chunked]).await;
    assert_eq!(announce(&format!("http://{addr}/announce"), &params(Event::None), T).await.unwrap().peers.len(), 2);

    // redirect (absolute path) then success
    let (addr, seen) = http_mock(vec![
        b"HTTP/1.1 301 Moved\r\nLocation: /moved/announce\r\nContent-Length: 0\r\n\r\n".to_vec(),
        ok(&peers_body()),
    ])
    .await;
    assert_eq!(announce(&format!("http://{addr}/announce"), &params(Event::None), T).await.unwrap().peers.len(), 2);
    assert!(seen.lock().unwrap()[1].starts_with("GET /moved/announce?info_hash="));

    // redirect loop is bounded
    let loop_resp = b"HTTP/1.1 302 Found\r\nLocation: /again/announce\r\nContent-Length: 0\r\n\r\n".to_vec();
    let (addr, _) = http_mock(vec![loop_resp.clone(); 6]).await;
    assert!(matches!(
        announce(&format!("http://{addr}/announce"), &params(Event::None), T).await,
        Err(TrackerError::Protocol(_))
    ));

    // failure reason, bare http error, junk
    let (addr, _) = http_mock(vec![ok(b"d14:failure reason12:unregisterede")]).await;
    match announce(&format!("http://{addr}/announce"), &params(Event::None), T).await {
        Err(TrackerError::Failure(m)) => assert_eq!(m, "unregistered"),
        o => panic!("{o:?}"),
    }
    let (addr, _) = http_mock(vec![b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n".to_vec()]).await;
    assert!(
        matches!(announce(&format!("http://{addr}/announce"), &params(Event::None), T).await, Err(TrackerError::Failure(m)) if m.contains("503"))
    );
    let (addr, _) = http_mock(vec![b"\x00\x01garbage".to_vec()]).await;
    assert!(announce(&format!("http://{addr}/announce"), &params(Event::None), T).await.is_err());
}

#[tokio::test]
async fn http_oversized_and_silent_servers_are_bounded() {
    // > 1 MiB of body
    let mut huge = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
    huge.extend(std::iter::repeat_n(b'x', 2 << 20));
    let (addr, _) = http_mock(vec![huge]).await;
    assert!(matches!(
        announce(&format!("http://{addr}/announce"), &params(Event::None), T).await,
        Err(TrackerError::Protocol(_)) | Err(TrackerError::Io(_))
    ));

    // accepts but never answers
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let (_s, _) = l.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
    });
    let t = std::time::Instant::now();
    let r = announce(&format!("http://{addr}/announce"), &params(Event::None), Duration::from_millis(300)).await;
    assert!(matches!(r, Err(TrackerError::Timeout)));
    assert!(t.elapsed() < Duration::from_secs(3));
}

/// A BEP 15 tracker. `noise` = send a bogus datagram before each real reply.
async fn udp_mock(noise: bool, drop_first: bool) -> (SocketAddr, Arc<Mutex<Vec<Vec<u8>>>>) {
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = s.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut dropped = !drop_first;
        loop {
            let Ok((n, from)) = s.recv_from(&mut buf).await else { return };
            let p = buf[..n].to_vec();
            seen2.lock().unwrap().push(p.clone());
            if !dropped {
                dropped = true; // pretend the first datagram was lost
                continue;
            }
            if noise {
                let _ = s.send_to(&[9, 9, 9], from).await; // too short
                let mut wrong = vec![0, 0, 0, 0, 0xde, 0xad, 0xbe, 0xef];
                wrong.extend_from_slice(&[0; 8]);
                let _ = s.send_to(&wrong, from).await; // wrong transaction id
            }
            let action = u32::from_be_bytes(p[8..12].try_into().unwrap());
            let txn = &p[12..16];
            let mut r = Vec::new();
            if action == 0 && n == 16 {
                r.extend_from_slice(&0u32.to_be_bytes());
                r.extend_from_slice(txn);
                r.extend_from_slice(&0x1122334455667788u64.to_be_bytes());
            } else if action == 1 && n == 98 && p[..8] == 0x1122334455667788u64.to_be_bytes() {
                r.extend_from_slice(&1u32.to_be_bytes());
                r.extend_from_slice(txn);
                r.extend_from_slice(&900u32.to_be_bytes());
                r.extend_from_slice(&4u32.to_be_bytes()); // leechers
                r.extend_from_slice(&6u32.to_be_bytes()); // seeders
                r.extend_from_slice(&[192, 168, 1, 9, 0x1a, 0xe1]);
                r.extend_from_slice(&[0, 0, 0, 0, 0, 80]); // unusable
                r.extend_from_slice(&[8, 8, 8, 8, 0x1a, 0xe2]);
            } else {
                r.extend_from_slice(&3u32.to_be_bytes());
                r.extend_from_slice(txn);
                r.extend_from_slice(b"bad request");
            }
            let _ = s.send_to(&r, from).await;
        }
    });
    (addr, seen)
}

#[tokio::test]
async fn udp_full_exchange_and_packet_layout() {
    let (addr, seen) = udp_mock(false, false).await;
    let r = announce(&format!("udp://{addr}/announce"), &params(Event::Completed), T).await.unwrap();
    assert_eq!(r.interval, 900);
    assert_eq!((r.seeders, r.leechers), (Some(6), Some(4)));
    assert_eq!(r.peers, vec!["192.168.1.9:6881".parse().unwrap(), "8.8.8.8:6882".parse().unwrap()]);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(&seen[0][..8], &0x41727101980u64.to_be_bytes());
    let a = &seen[1];
    assert_eq!(a.len(), 98);
    assert_eq!(&a[16..36], &params(Event::None).info_hash);
    assert_eq!(&a[36..56], b"-RO0001-abcdefghijkl");
    assert_eq!(u64::from_be_bytes(a[56..64].try_into().unwrap()), 22); // downloaded
    assert_eq!(u64::from_be_bytes(a[64..72].try_into().unwrap()), 33); // left
    assert_eq!(u64::from_be_bytes(a[72..80].try_into().unwrap()), 11); // uploaded
    assert_eq!(u32::from_be_bytes(a[80..84].try_into().unwrap()), 1); // event = completed
    assert_eq!(u32::from_be_bytes(a[88..92].try_into().unwrap()), 0xDEADBEEF);
    assert_eq!(i32::from_be_bytes(a[92..96].try_into().unwrap()), 40);
    assert_eq!(u16::from_be_bytes(a[96..98].try_into().unwrap()), 6881);
}

#[tokio::test]
async fn udp_ignores_noise_and_retransmits_after_loss() {
    let (addr, seen) = udp_mock(true, true).await;
    let r = announce(&format!("udp://{addr}"), &params(Event::Started), Duration::from_millis(400)).await.unwrap();
    assert_eq!(r.peers.len(), 2);
    assert!(seen.lock().unwrap().len() >= 3, "first connect was lost, so it must have been resent");
}

#[tokio::test]
async fn udp_error_reply_and_dead_tracker() {
    // a tracker that answers every connect with an error
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = s.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 64];
        while let Ok((_, from)) = s.recv_from(&mut buf).await {
            let mut r = 3u32.to_be_bytes().to_vec();
            r.extend_from_slice(&buf[12..16]);
            r.extend_from_slice(b"go away");
            let _ = s.send_to(&r, from).await;
        }
    });
    match announce(&format!("udp://{addr}"), &params(Event::None), T).await {
        Err(TrackerError::Failure(m)) => assert_eq!(m, "go away"),
        o => panic!("{o:?}"),
    }
    // nobody listening: must time out, not hang
    let dead = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = dead.local_addr().unwrap();
    let t = std::time::Instant::now();
    let r = announce(&format!("udp://{addr}"), &params(Event::None), Duration::from_millis(80)).await;
    assert!(matches!(r, Err(TrackerError::Timeout)), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn tier_fallback_and_promotion() {
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap() // listener dropped: connection refused
    };
    let (good, _) = http_mock(vec![ok(&peers_body()), ok(&peers_body())]).await;
    let tiers = vec![vec![
        format!("http://{dead}/announce"),
        "https://skipped/a".to_string(),
        format!("http://{good}/announce"),
    ]];
    let mut list = TrackerList::new(None, &tiers, 3);
    let (url, r) = list.announce(&params(Event::None), T).await.unwrap();
    assert!(url.contains(&good.to_string()));
    assert_eq!(r.peers.len(), 2);
    assert_eq!(list.tiers()[0][0], url, "the working tracker moves to the front");
    let mut none = TrackerList::new(Some("http://x:y"), &[], 1);
    assert!(none.announce(&params(Event::None), T).await.is_err());
}
