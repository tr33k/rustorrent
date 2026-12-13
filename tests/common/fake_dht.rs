//! A scripted DHT node on loopback: slow to answer if asked to, full of dead neighbours, and holding one peer.

use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::UdpSocket;

fn compact(a: SocketAddr) -> Vec<u8> {
    let SocketAddr::V4(a) = a else { panic!("IPv4 only") };
    let mut v = a.ip().octets().to_vec();
    v.extend(a.port().to_be_bytes());
    v
}
fn bstr(b: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", b.len()).into_bytes();
    v.extend_from_slice(b);
    v
}

pub struct FakeNode {
    pub addr: SocketAddr,
    /// Sockets of the neighbours that never answer (kept open so nothing is refused).
    _dead: Vec<UdpSocket>,
}

/// Start a node whose every reply takes `delay`, names `dead` silent neighbours (closer to any target below
/// `[1, ..]` than real nodes) plus `also`, and returns `peer` to `get_peers`.
pub async fn node(
    delay: Duration,
    dead: u8,
    also: Option<([u8; 20], SocketAddr)>,
    peer: Option<SocketAddr>,
) -> FakeNode {
    start(false, delay, dead, also, peer).await
}

/// A bootstrap router: it names one other node, and never answers `get_peers`.
#[allow(dead_code)]
pub async fn router(knows: ([u8; 20], SocketAddr)) -> FakeNode {
    start(true, Duration::ZERO, 0, Some(knows), None).await
}

async fn start(
    router: bool,
    delay: Duration,
    dead: u8,
    also: Option<([u8; 20], SocketAddr)>,
    peer: Option<SocketAddr>,
) -> FakeNode {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let mut nodes = Vec::new();
    let mut silent = Vec::new();
    for i in 0..dead {
        let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut id = [0u8; 20];
        id[19] = i + 1;
        nodes.extend_from_slice(&id);
        nodes.extend(compact(s.local_addr().unwrap()));
        silent.push(s);
    }
    if let Some((id, a)) = also {
        nodes.extend_from_slice(&id);
        nodes.extend(compact(a));
    }
    tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        loop {
            let Ok((n, from)) = sock.recv_from(&mut buf).await else { continue };
            let q = &buf[..n];
            if router && q.windows(9).any(|w| w == b"get_peers") {
                continue;
            }
            let Some(at) = q.windows(5).rposition(|w| w == b"1:t2:") else { continue };
            let txn = &q[at + 5..at + 7];
            let mut r = b"d1:rd2:id".to_vec();
            r.extend(bstr(&[0xee; 20]));
            r.extend(b"5:nodes");
            r.extend(bstr(&nodes));
            r.extend(b"5:token2:ok");
            if let Some(p) = peer.filter(|_| q.windows(9).any(|w| w == b"get_peers")) {
                r.extend(b"6:valuesl");
                r.extend(bstr(&compact(p)));
                r.push(b'e');
            }
            r.extend(b"e1:t2:");
            r.extend_from_slice(txn);
            r.extend(b"1:y1:re");
            tokio::time::sleep(delay).await;
            let _ = sock.send_to(&r, from).await;
        }
    });
    FakeNode { addr, _dead: silent }
}
