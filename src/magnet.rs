//! Magnet links (BEP 9): `magnet:?xt=urn:btih:<hash>&dn=<name>&tr=<tracker>&x.pe=<host:port>`.
use std::fmt;
use std::net::SocketAddr;

const MAX_URI: usize = 16 * 1024;
const MAX_TRACKERS: usize = 64;
const MAX_PEERS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Magnet {
    pub info_hash: [u8; 20],
    /// Display name (`dn`); only a hint, never used as a file name.
    pub name: Option<String>,
    pub trackers: Vec<String>,
    /// Explicit peers (`x.pe`).
    pub peers: Vec<SocketAddr>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MagnetError {
    NotMagnet,
    TooLong,
    /// No `xt=urn:btih:` parameter (v2-only `btmh` links are not supported).
    NoInfoHash,
    BadInfoHash,
}
impl fmt::Display for MagnetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            MagnetError::NotMagnet => "not a magnet link",
            MagnetError::TooLong => "magnet link is too long",
            MagnetError::NoInfoHash => "magnet link has no BitTorrent v1 info-hash (xt=urn:btih:)",
            MagnetError::BadInfoHash => "magnet link has a malformed info-hash",
        })
    }
}
impl std::error::Error for MagnetError {}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode a query component (`+` is a space). Malformed escapes are kept literally.
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() && hex_val(b[i + 1]).is_some() && hex_val(b[i + 2]).is_some() => {
                out.push(hex_val(b[i + 1]).unwrap() << 4 | hex_val(b[i + 2]).unwrap());
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_hex20(s: &str) -> Option<[u8; 20]> {
    let b = s.as_bytes();
    if b.len() != 40 {
        return None;
    }
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = hex_val(b[2 * i])? << 4 | hex_val(b[2 * i + 1])?;
    }
    Some(out)
}

/// RFC 4648 base32 (case-insensitive, no padding) of exactly 20 bytes = 32 characters.
fn decode_base32_20(s: &str) -> Option<[u8; 20]> {
    if s.len() != 32 {
        return None;
    }
    let (mut acc, mut bits, mut out) = (0u32, 0u32, Vec::with_capacity(20));
    for c in s.bytes() {
        let v = match c.to_ascii_uppercase() {
            c @ b'A'..=b'Z' => c - b'A',
            c @ b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        acc = (acc << 5) | u32::from(v);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out.try_into().ok()
}

pub fn parse(uri: &str) -> Result<Magnet, MagnetError> {
    if uri.len() > MAX_URI {
        return Err(MagnetError::TooLong);
    }
    let uri = uri.trim();
    let query =
        uri.get(..8).filter(|p| p.eq_ignore_ascii_case("magnet:?")).map(|_| &uri[8..]).ok_or(MagnetError::NotMagnet)?;
    let mut hash = None;
    let mut m = Magnet { info_hash: [0; 20], name: None, trackers: Vec::new(), peers: Vec::new() };
    let mut saw_btih = false;
    for kv in query.split('&') {
        let Some((k, v)) = kv.split_once('=') else { continue };
        let v = percent_decode(v);
        match k.to_ascii_lowercase().as_str() {
            "xt" => {
                if let Some(h) = v.strip_prefix("urn:btih:").or_else(|| v.strip_prefix("URN:BTIH:")) {
                    saw_btih = true;
                    if hash.is_none() {
                        hash = decode_hex20(h).or_else(|| decode_base32_20(h));
                    }
                }
            }
            "dn" if m.name.is_none() => m.name = Some(v.chars().filter(|c| !c.is_control()).take(200).collect()),
            "tr" if m.trackers.len() < MAX_TRACKERS && !v.is_empty() => m.trackers.push(v),
            "x.pe" if m.peers.len() < MAX_PEERS => {
                if let Ok(a) = v.parse::<SocketAddr>() {
                    m.peers.push(a);
                }
            }
            _ => {}
        }
    }
    match hash {
        Some(h) => {
            m.info_hash = h;
            Ok(m)
        }
        None if saw_btih => Err(MagnetError::BadInfoHash),
        None => Err(MagnetError::NoInfoHash),
    }
}

/// Wrap a downloaded `info` dictionary into a complete .torrent file (with the magnet's trackers).
pub fn to_torrent(info: &[u8], trackers: &[String]) -> Vec<u8> {
    fn bstr(out: &mut Vec<u8>, s: &[u8]) {
        out.extend_from_slice(s.len().to_string().as_bytes());
        out.push(b':');
        out.extend_from_slice(s);
    }
    // keys must be sorted: announce, announce-list, info
    let mut t = b"d".to_vec();
    if let Some(first) = trackers.first() {
        t.extend_from_slice(b"8:announce");
        bstr(&mut t, first.as_bytes());
        t.extend_from_slice(b"13:announce-listl");
        for u in trackers {
            t.push(b'l');
            bstr(&mut t, u.as_bytes());
            t.push(b'e');
        }
        t.push(b'e');
    }
    t.extend_from_slice(b"4:info");
    t.extend_from_slice(info);
    t.push(b'e');
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "0123456789abcdef0123456789abcdef01234567";
    fn want() -> [u8; 20] {
        decode_hex20(HEX).unwrap()
    }

    #[test]
    fn hex_and_all_fields() {
        let m = parse(&format!("magnet:?xt=urn:btih:{HEX}&dn=My+Movie%20%282024%29&tr=http%3A%2F%2Ft.example%2Fann&tr=udp://x.example:80&x.pe=10.0.0.5:6881&x.pe=junk")).unwrap();
        assert_eq!(m.info_hash, want());
        assert_eq!(m.name.as_deref(), Some("My Movie (2024)"));
        assert_eq!(m.trackers, vec!["http://t.example/ann", "udp://x.example:80"]);
        assert_eq!(m.peers, vec!["10.0.0.5:6881".parse::<SocketAddr>().unwrap()]);
    }

    #[test]
    fn base32_hash_matches_hex() {
        // base32 of the same 20 bytes
        let b32 = "AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";
        assert_eq!(parse(&format!("magnet:?xt=urn:btih:{b32}")).unwrap().info_hash, want());
        assert_eq!(parse(&format!("MAGNET:?xt=urn:btih:{}", b32.to_lowercase())).unwrap().info_hash, want());
        assert_eq!(parse(&format!("  magnet:?XT=urn:btih:{HEX}\n")).unwrap().info_hash, want());
    }

    #[test]
    fn rejects_bad_links() {
        assert_eq!(parse("http://example.com"), Err(MagnetError::NotMagnet));
        assert_eq!(parse(""), Err(MagnetError::NotMagnet));
        assert_eq!(parse("magnet:?dn=x"), Err(MagnetError::NoInfoHash));
        assert_eq!(parse("magnet:?xt=urn:btmh:1220abcd"), Err(MagnetError::NoInfoHash));
        assert_eq!(parse("magnet:?xt=urn:btih:zzzz"), Err(MagnetError::BadInfoHash));
        assert_eq!(parse(&format!("magnet:?xt=urn:btih:{}", &HEX[..39])), Err(MagnetError::BadInfoHash));
        assert_eq!(parse(&format!("magnet:?xt=urn:btih:{}", "!".repeat(40))), Err(MagnetError::BadInfoHash));
        assert_eq!(parse(&format!("magnet:?xt=urn:btih:{HEX}&dn={}", "a".repeat(MAX_URI))), Err(MagnetError::TooLong));
        assert_eq!(parse("magnet:é"), Err(MagnetError::NotMagnet)); // non-ASCII right after the scheme must not panic
    }

    #[test]
    fn limits_and_name_is_sanitised() {
        let mut u = format!("magnet:?xt=urn:btih:{HEX}&dn=a%00b%0Ac");
        for i in 0..200 {
            u.push_str(&format!("&tr=http://t{i}.example/a"));
        }
        let m = parse(&u).unwrap();
        assert_eq!(m.trackers.len(), MAX_TRACKERS);
        assert_eq!(m.name.as_deref(), Some("abc"), "control characters removed");
    }

    #[test]
    fn percent_decoding_edge_cases() {
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("a+b"), "a b");
    }

    #[test]
    fn wraps_info_into_a_parseable_torrent() {
        let info = b"d6:lengthi3e4:name1:x12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae";
        let t = to_torrent(info, &["http://t/a".to_string(), "udp://u:1".to_string()]);
        let m = crate::metainfo::Metainfo::parse(&t).unwrap();
        assert_eq!(m.announce.as_deref(), Some("http://t/a"));
        assert_eq!(m.announce_list, vec![vec!["http://t/a".to_string()], vec!["udp://u:1".to_string()]]);
        assert_eq!(m.info_bytes, &info[..]);
        let bare = to_torrent(info, &[]);
        assert!(crate::metainfo::Metainfo::parse(&bare).unwrap().announce.is_none());
    }
}
