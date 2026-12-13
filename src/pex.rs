//! Peer exchange (BEP 11, `ut_pex`): peers tell each other which other peers they are connected to.
use crate::bencode::{self, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;

/// The id we ask peers to use for ut_pex messages sent to us.
pub const UT_PEX: u8 = 2;
/// Most addresses one message may add (and, on receipt, the most we look at).
pub const MAX_PER_MESSAGE: usize = 50;
/// Most addresses we accept from a single received message.
pub const MAX_ACCEPT_PER_MESSAGE: usize = 200;
/// Most addresses we accept from one peer over a connection's lifetime.
pub const MAX_ACCEPT_PER_PEER: usize = 500;

/// Flag bits of `added.f`.
pub const FLAG_SEED: u8 = 0x02;
/// We (the sender) opened that connection, so the address is known to accept inbound connections.
pub const FLAG_OUTGOING: u8 = 0x10;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PexMessage {
    pub added: Vec<(SocketAddr, u8)>,
    pub dropped: Vec<SocketAddr>,
}

/// An address worth dialing: a real unicast host and a non-zero port.
pub fn dialable(a: &SocketAddr) -> bool {
    a.port() != 0
        && match a.ip() {
            IpAddr::V4(v) => !(v.is_unspecified() || v.is_multicast() || v.is_broadcast()),
            IpAddr::V6(v) => !(v.is_unspecified() || v.is_multicast()),
        }
}

fn push_v4(buf: &mut Vec<u8>, a: &SocketAddr) -> bool {
    match a {
        SocketAddr::V4(v) => {
            buf.extend_from_slice(&v.ip().octets());
            buf.extend_from_slice(&v.port().to_be_bytes());
            true
        }
        SocketAddr::V6(_) => false,
    }
}
fn push_v6(buf: &mut Vec<u8>, a: &SocketAddr) -> bool {
    match a {
        SocketAddr::V6(v) => {
            buf.extend_from_slice(&v.ip().octets());
            buf.extend_from_slice(&v.port().to_be_bytes());
            true
        }
        SocketAddr::V4(_) => false,
    }
}

/// Encode a ut_pex payload (the part after the extended message id).
pub fn encode(m: &PexMessage) -> Vec<u8> {
    let (mut a4, mut f4, mut a6, mut f6, mut d4, mut d6) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (addr, flags) in m.added.iter().take(MAX_PER_MESSAGE) {
        if push_v4(&mut a4, addr) {
            f4.push(*flags);
        } else if push_v6(&mut a6, addr) {
            f6.push(*flags);
        }
    }
    for addr in m.dropped.iter().take(MAX_PER_MESSAGE) {
        if !push_v4(&mut d4, addr) {
            push_v6(&mut d6, addr);
        }
    }
    let mut d: Vec<(&[u8], Value)> = Vec::new();
    // keys in sorted order
    if !a4.is_empty() {
        d.push((b"added", Value::Bytes(&a4)));
        d.push((b"added.f", Value::Bytes(&f4)));
    }
    if !a6.is_empty() {
        d.push((b"added6", Value::Bytes(&a6)));
        d.push((b"added6.f", Value::Bytes(&f6)));
    }
    if !d4.is_empty() {
        d.push((b"dropped", Value::Bytes(&d4)));
    }
    if !d6.is_empty() {
        d.push((b"dropped6", Value::Bytes(&d6)));
    }
    d.sort_by(|a, b| a.0.cmp(b.0));
    bencode::encode(&Value::Dict(d))
}

fn parse_v4(b: &[u8]) -> Vec<SocketAddr> {
    b.as_chunks::<6>()
        .0
        .iter()
        .map(|c| SocketAddr::new(IpAddr::V4(Ipv4Addr::new(c[0], c[1], c[2], c[3])), u16::from_be_bytes([c[4], c[5]])))
        .collect()
}
fn parse_v6(b: &[u8]) -> Vec<SocketAddr> {
    b.as_chunks::<18>()
        .0
        .iter()
        .map(|c| {
            let mut ip = [0u8; 16];
            ip.copy_from_slice(&c[..16]);
            SocketAddr::new(IpAddr::V6(Ipv6Addr::from(ip)), u16::from_be_bytes([c[16], c[17]]))
        })
        .collect()
}

/// Decode a received ut_pex payload. Never trusts lengths: a trailing partial address is ignored,
/// missing or short flag strings read as zero flags, and unusable addresses are dropped.
pub fn decode(payload: &[u8]) -> Option<PexMessage> {
    let v = bencode::decode(payload).ok()?;
    v.as_dict()?;
    let bytes = |k: &[u8]| v.get(k).and_then(Value::as_bytes).unwrap_or(&[]);
    let mut m = PexMessage::default();
    let (a4, f4) = (parse_v4(bytes(b"added")), bytes(b"added.f"));
    let (a6, f6) = (parse_v6(bytes(b"added6")), bytes(b"added6.f"));
    for (i, a) in a4.into_iter().enumerate() {
        if dialable(&a) {
            m.added.push((a, f4.get(i).copied().unwrap_or(0)));
        }
    }
    for (i, a) in a6.into_iter().enumerate() {
        if dialable(&a) {
            m.added.push((a, f6.get(i).copied().unwrap_or(0)));
        }
    }
    m.added.truncate(MAX_ACCEPT_PER_MESSAGE);
    for a in parse_v4(bytes(b"dropped")).into_iter().chain(parse_v6(bytes(b"dropped6"))).take(MAX_ACCEPT_PER_MESSAGE) {
        m.dropped.push(a);
    }
    Some(m)
}

struct HubState {
    next: u64,
    peers: HashMap<u64, (SocketAddr, u8)>,
}

/// The dialable addresses of every peer currently connected to one torrent.
/// Sessions publish themselves here and read it to build their ut_pex messages.
pub struct PexHub {
    st: Mutex<HubState>,
}

impl Default for PexHub {
    fn default() -> Self {
        PexHub { st: Mutex::new(HubState { next: 1, peers: HashMap::new() }) }
    }
}

impl PexHub {
    pub fn register(&self, addr: SocketAddr, flags: u8) -> u64 {
        let mut s = self.st.lock().unwrap();
        let id = s.next;
        s.next += 1;
        s.peers.insert(id, (addr, flags));
        id
    }
    pub fn set_flags(&self, id: u64, flags: u8) {
        if let Some(p) = self.st.lock().unwrap().peers.get_mut(&id) {
            p.1 = flags;
        }
    }
    pub fn unregister(&self, id: u64) {
        self.st.lock().unwrap().peers.remove(&id);
    }
    /// Is some connected peer reachable at this address?
    pub fn contains_addr(&self, addr: &SocketAddr) -> bool {
        self.st.lock().unwrap().peers.values().any(|(a, _)| a == addr)
    }
    pub fn len(&self) -> usize {
        self.st.lock().unwrap().peers.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Everyone except `except`, one entry per address.
    pub fn snapshot(&self, except: u64) -> HashMap<SocketAddr, u8> {
        let s = self.st.lock().unwrap();
        s.peers.iter().filter(|(id, _)| **id != except).map(|(_, (a, f))| (*a, *f)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn roundtrip_mixed_families_with_flags() {
        let m = PexMessage {
            added: vec![
                (a("1.2.3.4:6881"), FLAG_SEED),
                (a("[2001:db8::1]:51413"), FLAG_OUTGOING),
                (a("5.6.7.8:80"), 0),
            ],
            dropped: vec![a("9.9.9.9:1"), a("[::1]:2")],
        };
        let back = decode(&encode(&m)).unwrap();
        let mut want = m.clone();
        want.added.sort_by_key(|x| x.0);
        let mut got = back.clone();
        got.added.sort_by_key(|x| x.0);
        assert_eq!(got.added, want.added);
        assert_eq!(back.dropped.len(), 2);
        assert!(back.dropped.contains(&a("9.9.9.9:1")) && back.dropped.contains(&a("[::1]:2")));
    }

    #[test]
    fn encoding_is_canonical_and_bounded() {
        let big = PexMessage {
            added: (0..500u16)
                .map(|i| (SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, (i >> 8) as u8, i as u8)), 1000 + i), 0))
                .collect(),
            dropped: vec![],
        };
        let enc = encode(&big);
        let d = decode(&enc).unwrap();
        assert_eq!(d.added.len(), MAX_PER_MESSAGE, "senders never exceed the per-message cap");
        let v = bencode::decode(&enc).unwrap();
        assert_eq!(bencode::encode(&v), enc, "keys sorted");
        assert!(decode(&encode(&PexMessage::default())).unwrap().added.is_empty());
    }

    #[test]
    fn decode_is_defensive() {
        // trailing partial address, short flag string, unusable addresses
        let mut raw = b"d5:added20:".to_vec();
        raw.extend_from_slice(&[1, 2, 3, 4, 0x1a, 0xe1]); // good
        raw.extend_from_slice(&[0, 0, 0, 0, 0, 80]); // unspecified
        raw.extend_from_slice(&[7, 7, 7, 7, 0, 0]); // port 0
        raw.extend_from_slice(&[9, 9]); // partial
        raw.extend_from_slice(b"7:added.f1:\x02e");
        let m = decode(&raw).unwrap();
        assert_eq!(m.added, vec![(a("1.2.3.4:6881"), 2)]);
        assert!(decode(b"junk").is_none());
        assert!(decode(b"i1e").is_none());
        assert!(decode(b"le").is_none());
        // wrong value types are ignored, not fatal
        assert_eq!(decode(b"d5:addedi5e7:droppedl1:aee").unwrap(), PexMessage::default());
        // multicast and broadcast
        let mut mc = b"d5:added12:".to_vec();
        mc.extend_from_slice(&[224, 0, 0, 1, 0, 80, 255, 255, 255, 255, 0, 80]);
        mc.push(b'e');
        assert!(decode(&mc).unwrap().added.is_empty());
    }

    #[test]
    fn decode_caps_what_a_single_message_can_add() {
        let mut raw = b"d5:added".to_vec();
        let n = 2000usize;
        raw.extend(format!("{}:", n * 6).bytes());
        for i in 0..n {
            raw.extend_from_slice(&[10, 1, (i >> 8) as u8, i as u8, 0x1f, 0x90]);
        }
        raw.push(b'e');
        assert_eq!(decode(&raw).unwrap().added.len(), MAX_ACCEPT_PER_MESSAGE);
    }

    #[test]
    fn hub_tracks_membership() {
        let h = PexHub::default();
        let x = h.register(a("1.1.1.1:1"), 0);
        let y = h.register(a("2.2.2.2:2"), FLAG_OUTGOING);
        assert_eq!(h.len(), 2);
        assert!(h.contains_addr(&a("2.2.2.2:2")) && !h.contains_addr(&a("3.3.3.3:3")));
        let snap = h.snapshot(x);
        assert_eq!(snap.len(), 1, "a peer is never told about itself");
        assert_eq!(snap[&a("2.2.2.2:2")], FLAG_OUTGOING);
        h.set_flags(y, FLAG_SEED);
        assert_eq!(h.snapshot(x)[&a("2.2.2.2:2")], FLAG_SEED);
        h.unregister(y);
        h.unregister(y);
        assert!(h.snapshot(x).is_empty() && !h.is_empty());
    }
}
