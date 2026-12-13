//! Extension protocol (BEP 10) and metadata exchange (BEP 9): lets a peer that only has an
//! info-hash (from a magnet link) download the torrent's `info` dictionary from other peers.
use crate::bencode::{self, Value};
use crate::merkle::{self, Hash};
use crate::sha256::sha256;
use crate::wire::HashSpec;
use crate::wire::{Handshake, Message};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// The id we ask peers to use for ut_metadata messages sent to us.
/// Most piece hashes fetched for one torrent (64 MiB of them), and requests outstanding at once.
const MAX_LAYER_HASHES: usize = 2 << 20;
const MAX_HASH_REQUESTS: usize = 32;
pub const UT_METADATA: u8 = 1;
/// Metadata travels in pieces of this size (the last one may be shorter).
pub const METADATA_PIECE: usize = 16 * 1024;
/// Largest metadata we will accept (a 100k-piece torrent is about 2 MiB).
pub const MAX_METADATA: usize = 8 << 20;

/// Our extended handshake payload (message id 0). `pex` advertises ut_pex (never for private
/// torrents); `listen_port` tells the peer where to reach us (0 = we do not accept connections).
pub fn our_handshake(metadata_size: usize, pex: bool, listen_port: u16) -> Vec<u8> {
    let mut m = vec![(&b"ut_metadata"[..], Value::Int(i64::from(UT_METADATA)))];
    if pex {
        m.push((b"ut_pex", Value::Int(i64::from(crate::pex::UT_PEX))));
    }
    let mut d = vec![(&b"m"[..], Value::Dict(m)), (b"metadata_size", Value::Int(metadata_size as i64))];
    if listen_port != 0 {
        d.push((b"p", Value::Int(i64::from(listen_port))));
    }
    d.push((b"v", Value::Bytes(b"rustorrent")));
    bencode::encode(&Value::Dict(d))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PeerExt {
    /// Id the peer wants us to use when sending it ut_metadata messages.
    pub ut_metadata: Option<u8>,
    pub metadata_size: Option<usize>,
    /// Id the peer wants us to use when sending it ut_pex messages.
    pub ut_pex: Option<u8>,
    /// The port the peer accepts connections on (`p`).
    pub listen_port: Option<u16>,
}

pub fn parse_handshake(payload: &[u8]) -> Option<PeerExt> {
    let v = bencode::decode(payload).ok()?;
    v.as_dict()?;
    let ext_id = |name: &[u8]| {
        v.get(b"m")
            .and_then(|m| m.get(name))
            .and_then(Value::as_int)
            .and_then(|i| u8::try_from(i).ok())
            .filter(|i| *i != 0)
    };
    let size = v.get(b"metadata_size").and_then(Value::as_int).and_then(|i| usize::try_from(i).ok());
    let port = v.get(b"p").and_then(Value::as_int).and_then(|p| u16::try_from(p).ok()).filter(|p| *p != 0);
    Some(PeerExt {
        ut_metadata: ext_id(b"ut_metadata"),
        metadata_size: size,
        ut_pex: ext_id(b"ut_pex"),
        listen_port: port,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum MetaMsg<'a> {
    Request(u32),
    Data { piece: u32, total: usize, data: &'a [u8] },
    Reject(u32),
}

pub fn parse_metadata_msg(payload: &[u8]) -> Option<MetaMsg<'_>> {
    let (v, used) = bencode::decode_prefix(payload).ok()?;
    let ty = v.get(b"msg_type")?.as_int()?;
    let piece = u32::try_from(v.get(b"piece")?.as_int()?).ok()?;
    match ty {
        0 => Some(MetaMsg::Request(piece)),
        1 => {
            let total = usize::try_from(v.get(b"total_size")?.as_int()?).ok()?;
            Some(MetaMsg::Data { piece, total, data: &payload[used..] })
        }
        2 => Some(MetaMsg::Reject(piece)),
        _ => None,
    }
}

pub fn encode_request(piece: u32) -> Vec<u8> {
    bencode::encode(&Value::Dict(vec![(b"msg_type", Value::Int(0)), (b"piece", Value::Int(i64::from(piece)))]))
}
pub fn encode_reject(piece: u32) -> Vec<u8> {
    bencode::encode(&Value::Dict(vec![(b"msg_type", Value::Int(2)), (b"piece", Value::Int(i64::from(piece)))]))
}
/// Header of a data message; the caller appends the raw piece bytes.
pub fn encode_data_header(piece: u32, total: usize) -> Vec<u8> {
    bencode::encode(&Value::Dict(vec![
        (b"msg_type", Value::Int(1)),
        (b"piece", Value::Int(i64::from(piece))),
        (b"total_size", Value::Int(total as i64)),
    ]))
}

/// Number of metadata pieces for `size` bytes.
pub fn piece_count(size: usize) -> usize {
    size.div_ceil(METADATA_PIECE)
}

/// Build the reply to a metadata request: a data message with the piece, or a reject.
pub fn answer_request(info: &[u8], piece: u32) -> Vec<u8> {
    let start = piece as usize * METADATA_PIECE;
    if start >= info.len() {
        return encode_reject(piece);
    }
    let end = (start + METADATA_PIECE).min(info.len());
    let mut p = encode_data_header(piece, info.len());
    p.extend_from_slice(&info[start..end]);
    p
}

#[derive(Debug)]
pub enum MetadataError {
    Io(io::Error),
    Timeout,
    InfoHashMismatch,
    NoExtensions,
    /// The peer does not offer ut_metadata or does not have the metadata.
    Unavailable,
    Rejected,
    /// Bad size, bad piece, or a protocol violation.
    Protocol(&'static str),
    /// The assembled metadata does not hash to the info-hash we asked for.
    BadHash,
}
impl fmt::Display for MetadataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MetadataError::Io(e) => write!(f, "metadata fetch i/o error: {e}"),
            MetadataError::Timeout => write!(f, "metadata fetch timed out"),
            MetadataError::InfoHashMismatch => write!(f, "peer is serving a different torrent"),
            MetadataError::NoExtensions => write!(f, "peer does not support the extension protocol"),
            MetadataError::Unavailable => write!(f, "peer cannot provide metadata"),
            MetadataError::Rejected => write!(f, "peer rejected the metadata request"),
            MetadataError::Protocol(m) => write!(f, "metadata protocol error: {m}"),
            MetadataError::BadHash => write!(f, "metadata does not match the info-hash"),
        }
    }
}
impl std::error::Error for MetadataError {}
impl From<io::Error> for MetadataError {
    fn from(e: io::Error) -> Self {
        MetadataError::Io(e)
    }
}
impl From<crate::wire::Error> for MetadataError {
    fn from(_: crate::wire::Error) -> Self {
        MetadataError::Protocol("malformed peer message")
    }
}

/// Connect to `addr` and download the info dictionary for `info_hash`, verified against the hash.
pub async fn fetch_metadata(
    addr: SocketAddr,
    info_hash: [u8; 20],
    peer_id: [u8; 20],
    connect: Duration,
    total: Duration,
) -> Result<Vec<u8>, MetadataError> {
    let work = async {
        let s = timeout(connect, TcpStream::connect(addr)).await.map_err(|_| MetadataError::Timeout)??;
        s.set_nodelay(true).ok();
        fetch_metadata_from(s, info_hash, peer_id).await
    };
    timeout(total, work).await.map_err(|_| MetadataError::Timeout)?
}

/// The same over any established connection (we are the initiator). Public so it can be tested in memory.
pub async fn fetch_metadata_from<IO>(io: IO, info_hash: [u8; 20], peer_id: [u8; 20]) -> Result<Vec<u8>, MetadataError>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    Ok(fetch_torrent_from(io, info_hash, None, peer_id).await?.info)
}

/// What a magnet link's swarm gives us: the info dictionary and, for a v2 torrent, its piece layers.
pub(crate) struct Fetched {
    pub info: Vec<u8>,
    pub layers: Vec<(Hash, Vec<Hash>)>,
}

/// SHA-1 for a v1 info hash, truncated SHA-256 for a v2 one; the whole SHA-256 when the link gave it.
fn is_info(info: &[u8], info_hash: &[u8; 20], full: Option<&Hash>) -> bool {
    match full {
        Some(full) if info_hash[..] == full[..20] => sha256(info) == *full,
        _ => Sha1::digest(info).as_slice() == info_hash || sha256(info)[..20] == info_hash[..],
    }
}

pub(crate) async fn fetch_torrent_from<IO>(
    io: IO,
    info_hash: [u8; 20],
    info_hash_v2: Option<Hash>,
    peer_id: [u8; 20],
) -> Result<Fetched, MetadataError>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    let (mut rd, mut wr) = tokio::io::split(io);
    wr.write_all(&Handshake::new(info_hash, peer_id).encode()).await?;
    wr.flush().await?;
    let mut hs = [0u8; Handshake::LEN];
    let mut got = 0;
    let theirs = loop {
        if let Some(h) = Handshake::decode(&hs[..got]).map_err(|_| MetadataError::Protocol("bad handshake"))? {
            break h;
        }
        let n = rd.read(&mut hs[got..]).await?;
        if n == 0 {
            return Err(MetadataError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
        got += n;
    };
    if theirs.info_hash != info_hash {
        return Err(MetadataError::InfoHashMismatch);
    }
    if !theirs.supports_extensions() {
        return Err(MetadataError::NoExtensions);
    }
    // extended handshake: we have no metadata of our own to offer yet, so only advertise the extension
    let mut out = Vec::new();
    let ours = bencode::encode(&Value::Dict(vec![
        (b"m", Value::Dict(vec![(b"ut_metadata", Value::Int(i64::from(UT_METADATA)))])),
        (b"v", Value::Bytes(b"rustorrent")),
    ]));
    Message::Extended { id: 0, payload: &ours }.encode_into(&mut out);
    wr.write_all(&out).await?;
    wr.flush().await?;

    let mut inbuf: Vec<u8> = Vec::new();
    let mut peer: Option<PeerExt> = None;
    let mut size = 0usize;
    let mut pieces: Vec<Option<Vec<u8>>> = Vec::new();
    let mut have = 0usize;
    loop {
        let mut pos = 0;
        while let Some((m, used)) = Message::decode(&inbuf[pos..])? {
            pos += used;
            let Message::Extended { id, payload } = m else { continue };
            if id == 0 {
                if peer.is_some() {
                    continue; // a repeated handshake changes nothing we need
                }
                let ext = parse_handshake(payload).ok_or(MetadataError::Protocol("bad extended handshake"))?;
                let (Some(their_id), Some(sz)) = (ext.ut_metadata, ext.metadata_size) else {
                    return Err(MetadataError::Unavailable);
                };
                if sz == 0 || sz > MAX_METADATA {
                    return Err(MetadataError::Protocol("implausible metadata size"));
                }
                size = sz;
                pieces = vec![None; piece_count(sz)];
                peer = Some(ext);
                let mut req = Vec::new();
                for i in 0..pieces.len() as u32 {
                    Message::Extended { id: their_id, payload: &encode_request(i) }.encode_into(&mut req);
                }
                wr.write_all(&req).await?;
                wr.flush().await?;
            } else if id == UT_METADATA && peer.is_some() {
                match parse_metadata_msg(payload) {
                    Some(MetaMsg::Data { piece, total, data }) => {
                        if total != size {
                            return Err(MetadataError::Protocol("metadata size changed"));
                        }
                        let i = piece as usize;
                        let want = if i + 1 == pieces.len() { size - i * METADATA_PIECE } else { METADATA_PIECE };
                        if i >= pieces.len() || data.len() != want {
                            return Err(MetadataError::Protocol("wrong piece length"));
                        }
                        if pieces[i].is_none() {
                            pieces[i] = Some(data.to_vec());
                            have += 1;
                        }
                    }
                    Some(MetaMsg::Reject(_)) => return Err(MetadataError::Rejected),
                    Some(MetaMsg::Request(p)) => {
                        // we have nothing to give yet
                        let mut o = Vec::new();
                        if let Some(their_id) = peer.and_then(|p| p.ut_metadata) {
                            Message::Extended { id: their_id, payload: &encode_reject(p) }.encode_into(&mut o);
                            wr.write_all(&o).await?;
                            wr.flush().await?;
                        }
                    }
                    None => return Err(MetadataError::Protocol("bad metadata message")),
                }
            }
        }
        inbuf.drain(..pos);
        if peer.is_some() && have == pieces.len() {
            let info: Vec<u8> = pieces.into_iter().flatten().flatten().collect();
            if !is_info(&info, &info_hash, info_hash_v2.as_ref()) {
                return Err(MetadataError::BadHash);
            }
            let layers = fetch_layers(&mut rd, &mut wr, &mut inbuf, &info).await?;
            return Ok(Fetched { info, layers });
        }
        inbuf.reserve(32 * 1024);
        if rd.read_buf(&mut inbuf).await? == 0 {
            return Err(MetadataError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
    }
}

/// Ask for the piece layers a v2 info dictionary needs, and check each against its file's root.
async fn fetch_layers<R, W>(
    rd: &mut R,
    wr: &mut W,
    inbuf: &mut Vec<u8>,
    info: &[u8],
) -> Result<Vec<(Hash, Vec<Hash>)>, MetadataError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (piece_length, need) =
        crate::metainfo::layers_needed(info).map_err(|_| MetadataError::Protocol("unusable v2 info dictionary"))?;
    let base_layer = (piece_length / merkle::LEAF as u64).max(1).trailing_zeros();
    let total: usize = need.iter().map(|l| l.pieces).sum();
    if total > MAX_LAYER_HASHES {
        return Err(MetadataError::Protocol("piece layers are implausibly large"));
    }
    let mut layers: Vec<(Hash, Vec<Hash>)> = need.iter().map(|l| (l.root, vec![[0; 32]; l.pieces])).collect();
    let mut wanted = need.iter().enumerate().flat_map(|(file, l)| {
        let length = l.pieces.next_power_of_two().min(merkle::MAX_REQUEST as usize);
        (0..l.pieces).step_by(length).map(move |index| (file, index, length))
    });
    let mut asked: HashMap<HashSpec, (usize, usize)> = HashMap::new();
    loop {
        let mut req = Vec::new();
        while asked.len() < MAX_HASH_REQUESTS {
            let Some((file, index, length)) = wanted.next() else { break };
            let spec = HashSpec {
                pieces_root: need[file].root,
                base_layer,
                index: index as u32,
                length: length as u32,
                proof_layers: 0,
            };
            asked.insert(spec, (file, index));
            Message::HashRequest(spec).encode_into(&mut req);
        }
        if asked.is_empty() {
            break;
        }
        if !req.is_empty() {
            wr.write_all(&req).await?;
            wr.flush().await?;
        }
        let mut pos = 0;
        while let Some((m, used)) = Message::decode(&inbuf[pos..])? {
            pos += used;
            match m {
                Message::Hashes { spec, hashes } => {
                    let Some((file, index)) = asked.remove(&spec) else { continue };
                    if hashes.len() < spec.length as usize * 32 {
                        return Err(MetadataError::Protocol("too few hashes"));
                    }
                    // what lies past the end of the file is padding, and not kept
                    let room = &mut layers[file].1[index..];
                    for (to, from) in room.iter_mut().zip(hashes.as_chunks::<32>().0.iter().take(spec.length as usize))
                    {
                        *to = *from;
                    }
                }
                Message::HashReject(spec) if asked.contains_key(&spec) => return Err(MetadataError::Rejected),
                _ => {}
            }
        }
        inbuf.drain(..pos);
        if pos == 0 {
            inbuf.reserve(32 * 1024);
            if rd.read_buf(inbuf).await? == 0 {
                return Err(MetadataError::Io(io::ErrorKind::UnexpectedEof.into()));
            }
        }
    }
    let pad = merkle::zero_root(base_layer);
    for (root, layer) in &layers {
        if merkle::root(layer.clone(), layer.len().next_power_of_two(), pad) != *root {
            return Err(MetadataError::BadHash);
        }
    }
    Ok(layers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_roundtrip_and_hostile_input() {
        let h = our_handshake(12345, true, 6881);
        assert_eq!(
            parse_handshake(&h),
            Some(PeerExt {
                ut_metadata: Some(UT_METADATA),
                metadata_size: Some(12345),
                ut_pex: Some(crate::pex::UT_PEX),
                listen_port: Some(6881)
            })
        );
        let private = parse_handshake(&our_handshake(1, false, 0)).unwrap();
        assert_eq!(
            (private.ut_pex, private.listen_port),
            (None, None),
            "private torrents advertise no pex and no port"
        );
        assert_eq!(parse_handshake(b"d1:md11:ut_metadatai0eee"), Some(PeerExt::default()), "id 0 means disabled");
        assert_eq!(parse_handshake(b"d1:pi0ee").unwrap().listen_port, None);
        assert_eq!(parse_handshake(b"d1:pi70000ee").unwrap().listen_port, None);
        assert_eq!(
            parse_handshake(b"d1:md11:ut_metadatai999eee").unwrap().ut_metadata,
            None,
            "out-of-range id ignored"
        );
        assert_eq!(parse_handshake(b"d13:metadata_sizei-5ee").unwrap().metadata_size, None);
        assert!(parse_handshake(b"junk").is_none());
        assert!(parse_handshake(b"i5e").is_none());
    }

    #[test]
    fn data_messages_carry_trailing_bytes() {
        let info: Vec<u8> = (0..40_000u32).map(|i| i as u8).collect();
        assert_eq!(piece_count(info.len()), 3);
        let p = answer_request(&info, 2);
        match parse_metadata_msg(&p) {
            Some(MetaMsg::Data { piece: 2, total: 40_000, data }) => assert_eq!(data, &info[32768..]),
            o => panic!("{o:?}"),
        }
        assert_eq!(parse_metadata_msg(&answer_request(&info, 3)), Some(MetaMsg::Reject(3)));
        assert_eq!(parse_metadata_msg(&encode_request(7)), Some(MetaMsg::Request(7)));
        assert!(parse_metadata_msg(b"d8:msg_typei9e5:piecei0ee").is_none());
        assert!(parse_metadata_msg(b"d8:msg_typei0e5:piecei-1ee").is_none());
        assert!(parse_metadata_msg(b"nope").is_none());
    }
}
