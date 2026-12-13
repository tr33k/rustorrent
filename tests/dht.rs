#[path = "common/fake_dht.rs"]
mod fake_dht;
use rustorrent::bencode::{self, Value};
use rustorrent::dht::{random_20, Dht, DhtConfig};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::UdpSocket;

fn cfg(bootstrap: Vec<String>) -> DhtConfig {
    DhtConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        bootstrap,
        query_timeout: Duration::from_millis(400),
        ..Default::default()
    }
}
async fn network(n: usize) -> Vec<Dht> {
    let first = Dht::start(cfg(vec![])).await.unwrap();
    let seed = first.local_addr().to_string();
    let mut nodes = vec![first];
    for i in 1..n {
        // bootstrap through the seed and one earlier node, like a real node learning of a couple of contacts
        let other = nodes[i / 2].local_addr().to_string();
        let d = Dht::start(cfg(vec![seed.clone(), other])).await.unwrap();
        d.bootstrap().await;
        nodes.push(d);
    }
    nodes
}

/// A bare UDP client speaking raw KRPC.
struct Raw {
    s: UdpSocket,
    to: SocketAddr,
}
impl Raw {
    async fn new(to: SocketAddr) -> Raw {
        Raw { s: UdpSocket::bind("127.0.0.1:0").await.unwrap(), to }
    }
    async fn send(&self, b: &[u8]) {
        self.s.send_to(b, self.to).await.unwrap();
    }
    async fn recv(&self) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; 8192];
        match tokio::time::timeout(Duration::from_millis(600), self.s.recv_from(&mut buf)).await {
            Ok(Ok((n, _))) => Some(buf[..n].to_vec()),
            _ => None,
        }
    }
    async fn ask(&self, pkt: &[u8]) -> Option<Vec<u8>> {
        self.send(pkt).await;
        self.recv().await
    }
}
fn q(name: &str, args: &[(&str, Vec<u8>)], ints: &[(&str, i64)]) -> Vec<u8> {
    // hand-built so the test does not depend on the library's own encoder; keys sorted
    let mut all: Vec<(String, Vec<u8>)> =
        args.iter().map(|(k, v)| (k.to_string(), [format!("{}:", v.len()).into_bytes(), v.clone()].concat())).collect();
    all.extend(ints.iter().map(|(k, v)| (k.to_string(), format!("i{v}e").into_bytes())));
    all.sort();
    let mut a = b"d".to_vec();
    for (k, v) in all {
        a.extend(format!("{}:{}", k.len(), k).bytes());
        a.extend(v);
    }
    a.push(b'e');
    let mut p = b"d1:a".to_vec();
    p.extend(a);
    p.extend(format!("1:q{}:{}1:t2:xy1:y1:qe", name.len(), name).bytes());
    p
}
fn field<'a>(v: &'a Value<'a>, k: &[u8]) -> Option<&'a Value<'a>> {
    v.get(b"r")?.get(k)
}

#[tokio::test]
async fn announce_and_lookup_across_a_24_node_network() {
    let nodes = network(24).await;
    for d in &nodes {
        assert!(d.node_count() >= 3, "a node joined the network but knows only {} others", d.node_count());
    }
    let hash = random_20();
    let a = nodes[5].announce(hash, 7000).await;
    assert!(a.announced_to >= 3, "announced to {}", a.announced_to);
    let found = nodes[19].get_peers(hash).await;
    assert!(found.contains(&"127.0.0.1:7000".parse().unwrap()), "found {found:?}");
    // a second announcer; the third node sees both
    nodes[11].announce(hash, 7001).await;
    let found = nodes[2].get_peers(hash).await;
    assert!(
        found.contains(&"127.0.0.1:7000".parse().unwrap()) && found.contains(&"127.0.0.1:7001".parse().unwrap()),
        "{found:?}"
    );
    // an unrelated hash has no peers
    assert!(nodes[3].get_peers(random_20()).await.is_empty());
    for d in &nodes {
        d.shutdown();
    }
}

#[tokio::test]
async fn token_protocol_and_error_replies() {
    let node = Dht::start(cfg(vec![])).await.unwrap();
    let c = Raw::new(node.local_addr()).await;
    let me = vec![0x42u8; 20];
    let hash = vec![0x77u8; 20];

    // ping
    let r = c.ask(&q("ping", &[("id", me.clone())], &[])).await.unwrap();
    let v = bencode::decode(&r).unwrap();
    assert_eq!(v.get(b"y").unwrap().as_bytes(), Some(&b"r"[..]));
    assert_eq!(v.get(b"t").unwrap().as_bytes(), Some(&b"xy"[..]));
    assert_eq!(field(&v, b"id").unwrap().as_bytes(), Some(&node.node_id()[..]));

    // get_peers hands out a token and, with nothing stored, no values
    let r = c.ask(&q("get_peers", &[("id", me.clone()), ("info_hash", hash.clone())], &[])).await.unwrap();
    let v = bencode::decode(&r).unwrap();
    let token = field(&v, b"token").unwrap().as_bytes().unwrap().to_vec();
    assert!(field(&v, b"values").is_none());

    // wrong token -> error 203, nothing stored
    let r = c
        .ask(&q(
            "announce_peer",
            &[("id", me.clone()), ("info_hash", hash.clone()), ("token", b"forged!!".to_vec())],
            &[("port", 5555), ("implied_port", 0)],
        ))
        .await
        .unwrap();
    let v = bencode::decode(&r).unwrap();
    assert_eq!(v.get(b"y").unwrap().as_bytes(), Some(&b"e"[..]));
    assert_eq!(v.get(b"e").unwrap().as_list().unwrap()[0].as_int(), Some(203));
    assert!(node.stored_peers(&[0x77; 20]).is_empty());

    // right token -> stored with the port we asked for; the same port 0 is refused
    let bad_port = c
        .ask(&q(
            "announce_peer",
            &[("id", me.clone()), ("info_hash", hash.clone()), ("token", token.clone())],
            &[("port", 0), ("implied_port", 0)],
        ))
        .await
        .unwrap();
    assert_eq!(bencode::decode(&bad_port).unwrap().get(b"y").unwrap().as_bytes(), Some(&b"e"[..]));
    let ok = c
        .ask(&q(
            "announce_peer",
            &[("id", me.clone()), ("info_hash", hash.clone()), ("token", token.clone())],
            &[("port", 5555), ("implied_port", 0)],
        ))
        .await
        .unwrap();
    assert_eq!(bencode::decode(&ok).unwrap().get(b"y").unwrap().as_bytes(), Some(&b"r"[..]));
    assert_eq!(node.stored_peers(&[0x77; 20]), vec!["127.0.0.1:5555".parse::<SocketAddr>().unwrap()]);

    // implied_port uses the packet's source port instead
    let src = c.s.local_addr().unwrap().port();
    c.ask(&q(
        "announce_peer",
        &[("id", me.clone()), ("info_hash", hash.clone()), ("token", token.clone())],
        &[("port", 1), ("implied_port", 1)],
    ))
    .await
    .unwrap();
    assert!(node.stored_peers(&[0x77; 20]).contains(&SocketAddr::new("127.0.0.1".parse().unwrap(), src)));

    // and now get_peers returns them as compact values
    let r = c.ask(&q("get_peers", &[("id", me.clone()), ("info_hash", hash.clone())], &[])).await.unwrap();
    let v = bencode::decode(&r).unwrap();
    assert_eq!(field(&v, b"values").unwrap().as_list().unwrap().len(), 2);

    // unknown method and bad arguments
    let r = c.ask(&q("frobnicate", &[("id", me.clone())], &[])).await.unwrap();
    assert_eq!(bencode::decode(&r).unwrap().get(b"e").unwrap().as_list().unwrap()[0].as_int(), Some(204));
    for pkt in [
        q("find_node", &[("id", me.clone()), ("target", b"short".to_vec())], &[]),
        q("get_peers", &[("id", me.clone())], &[]),
        q("ping", &[("id", b"short".to_vec())], &[]),
    ] {
        let r = c.ask(&pkt).await.unwrap();
        assert_eq!(bencode::decode(&r).unwrap().get(b"e").unwrap().as_list().unwrap()[0].as_int(), Some(203));
    }
    node.shutdown();
}

#[tokio::test]
async fn garbage_and_spoofed_packets_do_not_hurt_the_node() {
    let node = Dht::start(cfg(vec![])).await.unwrap();
    let c = Raw::new(node.local_addr()).await;
    let small: Vec<Vec<u8>> = vec![
        vec![],
        b"\x00".to_vec(),
        b"hello".to_vec(),
        b"d1:y1:qe".to_vec(),
        b"d1:t2:xy1:y1:q1:q4:ping1:a3:bade".to_vec(),
        // transaction id far too long
        [&b"d1:t99:"[..], &[b'a'; 99], b"1:y1:qe"].concat(),
        // replies and errors nobody asked for
        b"d1:rd2:id20:aaaaaaaaaaaaaaaaaaaae1:t2:xy1:y1:re".to_vec(),
        b"d1:eli201e3:bade1:t2:xy1:y1:ee".to_vec(),
        vec![0xff; 1400],
        // deeply nested and very long structures
        [b"l".repeat(700), b"e".repeat(700)].concat(),
        vec![b'd'; 1400],
    ];
    for j in &small {
        c.send(j).await;
    }
    let ping = || q("ping", &[("id", vec![1; 20])], &[]);
    let r = c.ask(&ping()).await.expect("node must survive a burst of junk");
    assert_eq!(bencode::decode(&r).unwrap().get(b"y").unwrap().as_bytes(), Some(&b"r"[..]));
    // oversized datagrams, one at a time (together they would simply overflow the OS socket buffer)
    let deep = [b"l".repeat(4500), b"e".repeat(4500)].concat();
    for big in [vec![b'd'; 60_000], deep, vec![0u8; 20_000]] {
        // macOS refuses to send datagrams over 9216 bytes: then the node cannot be sent one either
        if c.s.send_to(&big, c.to).await.is_err() {
            continue;
        }
        let r = c.ask(&ping()).await.expect("node must survive an oversized datagram");
        assert_eq!(bencode::decode(&r).unwrap().get(b"y").unwrap().as_bytes(), Some(&b"r"[..]));
    }
    node.shutdown();
}

#[tokio::test]
async fn busy_node_stops_taking_new_hashes() {
    let node = Dht::start(DhtConfig { max_stored_hashes: 3, ..cfg(vec![]) }).await.unwrap();
    let c = Raw::new(node.local_addr()).await;
    let me = vec![9u8; 20];
    let mut codes = Vec::new();
    for i in 0..5u8 {
        let hash = vec![i; 20];
        let r = c.ask(&q("get_peers", &[("id", me.clone()), ("info_hash", hash.clone())], &[])).await.unwrap();
        let v = bencode::decode(&r).unwrap();
        let token = field(&v, b"token").unwrap().as_bytes().unwrap().to_vec();
        let r = c
            .ask(&q(
                "announce_peer",
                &[("id", me.clone()), ("info_hash", hash), ("token", token)],
                &[("port", 100 + i as i64), ("implied_port", 0)],
            ))
            .await
            .unwrap();
        let v = bencode::decode(&r).unwrap();
        codes.push(if v.get(b"y").unwrap().as_bytes() == Some(&b"r"[..]) {
            0
        } else {
            v.get(b"e").unwrap().as_list().unwrap()[0].as_int().unwrap()
        });
    }
    assert_eq!(codes, vec![0, 0, 0, 202, 202]);
    node.shutdown();
}

#[tokio::test]
async fn dead_bootstrap_hosts_and_shutdown_are_handled() {
    let dead = {
        let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        s.local_addr().unwrap()
    };
    let d =
        Dht::start(cfg(vec![dead.to_string(), "nonexistent.invalid:6881".into(), "not a host".into()])).await.unwrap();
    let t = std::time::Instant::now();
    assert_eq!(d.bootstrap().await, 0);
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(d.get_peers(random_20()).await.is_empty());
    // add_node on a live node works, on a dead one fails
    let live = Dht::start(cfg(vec![])).await.unwrap();
    assert!(d.add_node(live.local_addr()).await);
    assert_eq!(d.node_count(), 1);
    assert!(!d.add_node(dead).await);
    // after shutdown, calls return promptly instead of hanging
    d.shutdown();
    let t = std::time::Instant::now();
    assert!(!d.add_node(live.local_addr()).await);
    assert!(t.elapsed() < Duration::from_secs(2));
    live.shutdown();
}

// ------------------------------------------------------------------ how fast the first peers arrive

fn patient(bootstrap: SocketAddr) -> DhtConfig {
    DhtConfig { query_timeout: Duration::from_secs(3), ..cfg(vec![bootstrap.to_string()]) }
}

#[tokio::test]
async fn a_lookup_made_while_still_joining_waits_for_the_first_node() {
    let peer: SocketAddr = "127.0.0.1:4321".parse().unwrap();
    let router = fake_dht::node(Duration::from_millis(400), 0, None, Some(peer)).await;
    let d = Dht::start(patient(router.addr)).await.unwrap();
    // at once: the routing table is still empty
    assert_eq!(d.get_peers([0; 20]).await, vec![peer]);
}

#[tokio::test]
async fn the_first_lookup_is_not_stranded_on_a_router_that_ignores_get_peers() {
    let peer: SocketAddr = "127.0.0.1:4321".parse().unwrap();
    let live = fake_dht::node(Duration::from_millis(100), 0, None, Some(peer)).await;
    let router = fake_dht::router(([1; 20], live.addr)).await;
    let d = Dht::start(patient(router.addr)).await.unwrap();
    assert_eq!(d.get_peers([0; 20]).await, vec![peer]);
}

#[tokio::test]
async fn dead_nodes_do_not_hold_the_lookup_up() {
    let peer: SocketAddr = "127.0.0.1:4321".parse().unwrap();
    let live = fake_dht::node(Duration::ZERO, 0, None, Some(peer)).await;
    // six silent nodes closer to the target than the live one: asked three at a time and waited for, they
    // would cost 6 s before the live node is reached
    let router = fake_dht::node(Duration::ZERO, 6, Some(([1; 20], live.addr)), None).await;
    // no bootstrap: just the lookup, from a node we add by hand
    let d = Dht::start(DhtConfig { query_timeout: Duration::from_secs(3), ..cfg(vec![]) }).await.unwrap();
    assert!(d.add_node(router.addr).await);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let t0 = std::time::Instant::now();
    let search = {
        let d = d.clone();
        tokio::spawn(async move { d.get_peers_streaming([0; 20], &tx).await })
    };
    assert_eq!(rx.recv().await, Some(peer));
    assert!(t0.elapsed() < Duration::from_millis(2800), "{:?}", t0.elapsed());
    assert_eq!(search.await.unwrap(), vec![peer]);
}

#[tokio::test]
async fn peers_are_reported_before_the_lookup_is_over() {
    let peer: SocketAddr = "127.0.0.1:4321".parse().unwrap();
    let router = fake_dht::node(Duration::ZERO, 1, None, Some(peer)).await;
    // no bootstrap: just the lookup, from a node we add by hand
    let d = Dht::start(DhtConfig { query_timeout: Duration::from_secs(3), ..cfg(vec![]) }).await.unwrap();
    assert!(d.add_node(router.addr).await);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let search = {
        let d = d.clone();
        tokio::spawn(async move { d.get_peers_streaming([0; 20], &tx).await })
    };
    let first = tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await.expect("no early peer");
    assert_eq!(first, Some(peer));
    assert!(!search.is_finished(), "the silent node is still being waited for");
    assert_eq!(search.await.unwrap(), vec![peer]);
}
