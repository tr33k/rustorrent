//! Peer wire protocol: handshake and length-prefixed messages (BEP 3, 6, 10).
use core::fmt;

pub const PROTOCOL: &[u8; 19] = b"BitTorrent protocol";
/// Largest frame we accept. Real frames are a 16 KiB block or a bitfield.
pub const MAX_FRAME: usize = 1 << 23;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    BadProtocol,
    FrameTooLarge(usize),
    BadLength { id: u8, len: usize },
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::BadProtocol => write!(f, "not a BitTorrent handshake"),
            Error::FrameTooLarge(n) => write!(f, "frame of {n} bytes exceeds limit"),
            Error::BadLength { id, len } => write!(f, "message {id} has invalid length {len}"),
        }
    }
}
impl std::error::Error for Error {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    pub reserved: [u8; 8],
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
}

impl Handshake {
    pub const LEN: usize = 68;

    /// A handshake advertising the extension protocol (BEP 10) and fast extension (BEP 6).
    pub fn new(info_hash: [u8; 20], peer_id: [u8; 20]) -> Self {
        let mut reserved = [0u8; 8];
        reserved[5] |= 0x10;
        reserved[7] |= 0x04;
        Handshake { reserved, info_hash, peer_id }
    }
    pub fn supports_extensions(&self) -> bool {
        self.reserved[5] & 0x10 != 0
    }
    pub fn supports_fast(&self) -> bool {
        self.reserved[7] & 0x04 != 0
    }
    pub fn supports_dht(&self) -> bool {
        self.reserved[7] & 0x01 != 0
    }

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[0] = 19;
        b[1..20].copy_from_slice(PROTOCOL);
        b[20..28].copy_from_slice(&self.reserved);
        b[28..48].copy_from_slice(&self.info_hash);
        b[48..68].copy_from_slice(&self.peer_id);
        b
    }

    /// `Ok(None)` means "need more bytes".
    pub fn decode(buf: &[u8]) -> Result<Option<Handshake>, Error> {
        // reject early as soon as the prefix can't be right
        if let Some(&l) = buf.first() {
            if l != 19 {
                return Err(Error::BadProtocol);
            }
        }
        let n = buf.len().min(20);
        if n > 1 && buf[1..n] != PROTOCOL[..n - 1] {
            return Err(Error::BadProtocol);
        }
        if buf.len() < Self::LEN {
            return Ok(None);
        }
        Ok(Some(Handshake {
            reserved: buf[20..28].try_into().unwrap(),
            info_hash: buf[28..48].try_into().unwrap(),
            peer_id: buf[48..68].try_into().unwrap(),
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message<'a> {
    KeepAlive,
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(u32),
    Bitfield(&'a [u8]),
    Request {
        index: u32,
        begin: u32,
        length: u32,
    },
    Piece {
        index: u32,
        begin: u32,
        block: &'a [u8],
    },
    Cancel {
        index: u32,
        begin: u32,
        length: u32,
    },
    Port(u16),
    // BEP 6 fast extension
    SuggestPiece(u32),
    HaveAll,
    HaveNone,
    RejectRequest {
        index: u32,
        begin: u32,
        length: u32,
    },
    AllowedFast(u32),
    // BEP 52: merkle tree hashes
    HashRequest(HashSpec),
    Hashes {
        spec: HashSpec,
        /// 32 bytes each: the hashes asked for, then the uncle hashes that prove them.
        hashes: &'a [u8],
    },
    HashReject(HashSpec),
    /// BEP 10 extended message
    Extended {
        id: u8,
        payload: &'a [u8],
    },
    Unknown {
        id: u8,
        payload: &'a [u8],
    },
}

/// Which hashes of which file's tree (BEP 52).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HashSpec {
    pub pieces_root: [u8; 32],
    /// Levels above the 16 KiB blocks at which the hashes start.
    pub base_layer: u32,
    pub index: u32,
    pub length: u32,
    pub proof_layers: u32,
}

impl HashSpec {
    const LEN: usize = 48;
    fn decode(p: &[u8]) -> Self {
        HashSpec {
            pieces_root: p[..32].try_into().unwrap(),
            base_layer: u32_at(p, 32),
            index: u32_at(p, 36),
            length: u32_at(p, 40),
            proof_layers: u32_at(p, 44),
        }
    }
    fn encode(&self, id: u8, hashes: &[u8], out: &mut Vec<u8>) {
        out.extend_from_slice(&((1 + Self::LEN + hashes.len()) as u32).to_be_bytes());
        out.push(id);
        out.extend_from_slice(&self.pieces_root);
        for v in [self.base_layer, self.index, self.length, self.proof_layers] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        out.extend_from_slice(hashes);
    }
}

#[inline]
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Write only the header of a `Piece` message for a block of `block_len` bytes.
/// The caller appends exactly `block_len` bytes of data right after it, which lets a
/// server read file data straight into the output buffer without an intermediate copy.
pub fn encode_piece_header(out: &mut Vec<u8>, index: u32, begin: u32, block_len: usize) {
    out.extend_from_slice(&((9 + block_len) as u32).to_be_bytes());
    out.push(7);
    out.extend_from_slice(&index.to_be_bytes());
    out.extend_from_slice(&begin.to_be_bytes());
}

impl<'a> Message<'a> {
    /// Decode one message from the front of `buf`.
    /// `Ok(None)` = incomplete; otherwise the message and the bytes consumed.
    pub fn decode(buf: &'a [u8]) -> Result<Option<(Message<'a>, usize)>, Error> {
        if buf.len() < 4 {
            return Ok(None);
        }
        let len = u32_at(buf, 0) as usize;
        if len > MAX_FRAME {
            return Err(Error::FrameTooLarge(len));
        }
        if len == 0 {
            return Ok(Some((Message::KeepAlive, 4)));
        }
        if buf.len() < 4 + len {
            return Ok(None);
        }
        let id = buf[4];
        let p = &buf[5..4 + len];
        let bad = || Error::BadLength { id, len };
        let m = match id {
            0 | 1 | 2 | 3 | 14 | 15 => {
                if !p.is_empty() {
                    return Err(bad());
                }
                match id {
                    0 => Message::Choke,
                    1 => Message::Unchoke,
                    2 => Message::Interested,
                    3 => Message::NotInterested,
                    14 => Message::HaveAll,
                    _ => Message::HaveNone,
                }
            }
            4 | 13 | 17 => {
                if p.len() != 4 {
                    return Err(bad());
                }
                let v = u32_at(p, 0);
                match id {
                    4 => Message::Have(v),
                    13 => Message::SuggestPiece(v),
                    _ => Message::AllowedFast(v),
                }
            }
            5 => Message::Bitfield(p),
            6 | 8 | 16 => {
                if p.len() != 12 {
                    return Err(bad());
                }
                let (index, begin, length) = (u32_at(p, 0), u32_at(p, 4), u32_at(p, 8));
                match id {
                    6 => Message::Request { index, begin, length },
                    8 => Message::Cancel { index, begin, length },
                    _ => Message::RejectRequest { index, begin, length },
                }
            }
            7 => {
                if p.len() < 8 {
                    return Err(bad());
                }
                Message::Piece { index: u32_at(p, 0), begin: u32_at(p, 4), block: &p[8..] }
            }
            9 => {
                if p.len() != 2 {
                    return Err(bad());
                }
                Message::Port(u16::from_be_bytes([p[0], p[1]]))
            }
            20 => {
                if p.is_empty() {
                    return Err(bad());
                }
                Message::Extended { id: p[0], payload: &p[1..] }
            }
            21 | 23 => {
                if p.len() != HashSpec::LEN {
                    return Err(bad());
                }
                let spec = HashSpec::decode(p);
                if id == 21 {
                    Message::HashRequest(spec)
                } else {
                    Message::HashReject(spec)
                }
            }
            22 => {
                if p.len() < HashSpec::LEN || !(p.len() - HashSpec::LEN).is_multiple_of(32) {
                    return Err(bad());
                }
                Message::Hashes { spec: HashSpec::decode(p), hashes: &p[HashSpec::LEN..] }
            }
            _ => Message::Unknown { id, payload: p },
        };
        Ok(Some((m, 4 + len)))
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        fn head(out: &mut Vec<u8>, len: usize, id: u8) {
            out.extend_from_slice(&(len as u32).to_be_bytes());
            out.push(id);
        }
        fn triple(out: &mut Vec<u8>, id: u8, a: u32, b: u32, c: u32) {
            head(out, 13, id);
            out.extend_from_slice(&a.to_be_bytes());
            out.extend_from_slice(&b.to_be_bytes());
            out.extend_from_slice(&c.to_be_bytes());
        }
        match *self {
            Message::KeepAlive => out.extend_from_slice(&[0, 0, 0, 0]),
            Message::Choke => head(out, 1, 0),
            Message::Unchoke => head(out, 1, 1),
            Message::Interested => head(out, 1, 2),
            Message::NotInterested => head(out, 1, 3),
            Message::Have(i) => {
                head(out, 5, 4);
                out.extend_from_slice(&i.to_be_bytes());
            }
            Message::Bitfield(b) => {
                head(out, 1 + b.len(), 5);
                out.extend_from_slice(b);
            }
            Message::Request { index, begin, length } => triple(out, 6, index, begin, length),
            Message::Piece { index, begin, block } => {
                head(out, 9 + block.len(), 7);
                out.extend_from_slice(&index.to_be_bytes());
                out.extend_from_slice(&begin.to_be_bytes());
                out.extend_from_slice(block);
            }
            Message::Cancel { index, begin, length } => triple(out, 8, index, begin, length),
            Message::HashRequest(spec) => spec.encode(21, &[], out),
            Message::Hashes { spec, hashes } => spec.encode(22, hashes, out),
            Message::HashReject(spec) => spec.encode(23, &[], out),
            Message::Port(p) => {
                head(out, 3, 9);
                out.extend_from_slice(&p.to_be_bytes());
            }
            Message::SuggestPiece(i) => {
                head(out, 5, 13);
                out.extend_from_slice(&i.to_be_bytes());
            }
            Message::HaveAll => head(out, 1, 14),
            Message::HaveNone => head(out, 1, 15),
            Message::RejectRequest { index, begin, length } => triple(out, 16, index, begin, length),
            Message::AllowedFast(i) => {
                head(out, 5, 17);
                out.extend_from_slice(&i.to_be_bytes());
            }
            Message::Extended { id, payload } => {
                head(out, 2 + payload.len(), 20);
                out.push(id);
                out.extend_from_slice(payload);
            }
            Message::Unknown { id, payload } => {
                head(out, 1 + payload.len(), id);
                out.extend_from_slice(payload);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(m: Message<'_>) {
        let mut b = Vec::new();
        m.encode_into(&mut b);
        let (d, used) = Message::decode(&b).unwrap().unwrap();
        assert_eq!(used, b.len());
        assert_eq!(d, m);
        // every strict prefix must report "incomplete", never error or panic
        for n in 0..b.len() {
            assert_eq!(Message::decode(&b[..n]), Ok(None), "prefix {n}");
        }
    }

    #[test]
    fn roundtrip_all() {
        rt(Message::KeepAlive);
        rt(Message::Choke);
        rt(Message::Unchoke);
        rt(Message::Interested);
        rt(Message::NotInterested);
        rt(Message::Have(7));
        rt(Message::Bitfield(&[0xff, 0x80]));
        rt(Message::Request { index: 1, begin: 16384, length: 16384 });
        rt(Message::Piece { index: 2, begin: 0, block: b"hello" });
        rt(Message::Cancel { index: 3, begin: 4, length: 5 });
        rt(Message::Port(6881));
        rt(Message::SuggestPiece(9));
        rt(Message::HaveAll);
        rt(Message::HaveNone);
        rt(Message::RejectRequest { index: 1, begin: 2, length: 3 });
        rt(Message::AllowedFast(11));
        rt(Message::Extended { id: 1, payload: b"d1:ai1ee" });
        rt(Message::Unknown { id: 99, payload: b"zz" });
    }

    #[test]
    fn piece_header_matches_full_encoding() {
        let mut a = Vec::new();
        Message::Piece { index: 5, begin: 32768, block: b"abcdef" }.encode_into(&mut a);
        let mut b = Vec::new();
        encode_piece_header(&mut b, 5, 32768, 6);
        b.extend_from_slice(b"abcdef");
        assert_eq!(a, b);
    }

    #[test]
    fn known_bytes() {
        // request(index=1, begin=0x4000, len=0x4000) per BEP 3
        let wire = [0, 0, 0, 13, 6, 0, 0, 0, 1, 0, 0, 0x40, 0, 0, 0, 0x40, 0];
        let (m, n) = Message::decode(&wire).unwrap().unwrap();
        assert_eq!(n, 17);
        assert_eq!(m, Message::Request { index: 1, begin: 0x4000, length: 0x4000 });
    }

    #[test]
    fn rejects_bad_frames() {
        assert!(matches!(Message::decode(&[0xff, 0xff, 0xff, 0xff, 0]), Err(Error::FrameTooLarge(_))));
        assert!(matches!(Message::decode(&[0, 0, 0, 3, 4, 0, 0]), Err(Error::BadLength { id: 4, .. })));
        assert!(matches!(Message::decode(&[0, 0, 0, 2, 0, 0]), Err(Error::BadLength { id: 0, .. })));
        assert!(matches!(Message::decode(&[0, 0, 0, 5, 7, 0, 0, 0, 0]), Err(Error::BadLength { id: 7, .. })));
    }

    #[test]
    fn handshake() {
        let h = Handshake::new([7; 20], [9; 20]);
        let b = h.encode();
        assert_eq!(b[0], 19);
        assert_eq!(Handshake::decode(&b).unwrap(), Some(h.clone()));
        assert!(h.supports_extensions() && h.supports_fast());
        for n in 0..68 {
            assert_eq!(Handshake::decode(&b[..n]), Ok(None));
        }
        let mut bad = b;
        bad[3] ^= 1;
        assert_eq!(Handshake::decode(&bad), Err(Error::BadProtocol));
        assert_eq!(Handshake::decode(&[18]), Err(Error::BadProtocol));
    }
}

/// The pieces a peer at `ip` may fetch from us while choked (BEP 6, "allowed fast"). Both ends can compute it;
/// only the address's /24 counts, so changing address within a network earns nothing new.
pub fn allowed_fast_set(ip: std::net::Ipv4Addr, info_hash: &[u8; 20], pieces: usize, k: usize) -> Vec<u32> {
    use sha1::{Digest, Sha1};
    let k = k.min(pieces);
    let mut x = (u32::from(ip) & 0xffff_ff00).to_be_bytes().to_vec();
    x.extend_from_slice(info_hash);
    let mut set = Vec::with_capacity(k);
    while set.len() < k {
        x = Sha1::digest(&x).to_vec();
        for word in x.as_chunks::<4>().0 {
            let index = (u32::from_be_bytes(*word) as usize % pieces) as u32;
            if set.len() < k && !set.contains(&index) {
                set.push(index);
            }
        }
    }
    set
}

#[cfg(test)]
mod allowed_fast_tests {
    #[test]
    fn matches_the_vectors_in_bep_6() {
        let ip = "80.4.4.200".parse().unwrap();
        let seven = super::allowed_fast_set(ip, &[0xaa; 20], 1313, 7);
        assert_eq!(seven, [1059, 431, 808, 1217, 287, 376, 1188]);
        let nine = super::allowed_fast_set(ip, &[0xaa; 20], 1313, 9);
        assert_eq!(nine, [1059, 431, 808, 1217, 287, 376, 1188, 353, 508]);
        assert_eq!(super::allowed_fast_set(ip, &[0xaa; 20], 3, 10).len(), 3);
    }
}
