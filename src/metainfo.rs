//! BitTorrent v1 metainfo (.torrent) parsing.
use crate::bencode::{self, Value};
use core::fmt;
use sha1::{Digest, Sha1};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Bencode(bencode::Error),
    Missing(&'static str),
    Invalid(&'static str),
}
impl From<bencode::Error> for Error {
    fn from(e: bencode::Error) -> Self {
        Error::Bencode(e)
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Bencode(e) => write!(f, "{e}"),
            Error::Missing(k) => write!(f, "missing field `{k}`"),
            Error::Invalid(m) => write!(f, "invalid metainfo: {m}"),
        }
    }
}
impl std::error::Error for Error {}

/// Largest piece size accepted. Real torrents stay at or below 64 MiB.
pub const MAX_PIECE_LENGTH: u64 = 128 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Path components, already validated (no `..`, no separators, no empties).
    pub path: Vec<String>,
    pub length: u64,
    /// Byte offset of this file within the concatenated torrent payload.
    pub offset: u64,
}

#[derive(Debug, Clone)]
pub struct Metainfo<'a> {
    pub info_hash: [u8; 20],
    pub name: String,
    pub piece_length: u64,
    /// Raw concatenated 20-byte SHA-1 hashes (borrowed from the input).
    pub pieces: &'a [u8],
    pub files: Vec<FileEntry>,
    /// True when `info.files` was present: file paths then live under a directory named `name`.
    pub multi_file: bool,
    pub total_length: u64,
    pub private: bool,
    pub announce: Option<String>,
    pub announce_list: Vec<Vec<String>>,
    /// The raw bencoded `info` dictionary exactly as it appeared (what the info-hash covers).
    pub info_bytes: &'a [u8],
}

impl<'a> Metainfo<'a> {
    pub fn parse(input: &'a [u8]) -> Result<Self, Error> {
        let root = bencode::decode(input)?;
        if root.as_dict().is_none() {
            return Err(Error::Invalid("root is not a dict"));
        }
        let span = bencode::top_level_span(input, b"info")?.ok_or(Error::Missing("info"))?;
        let info_bytes = &input[span];
        let info_hash: [u8; 20] = Sha1::digest(info_bytes).into();
        let info = root.get(b"info").ok_or(Error::Missing("info"))?;
        if info.as_dict().is_none() {
            return Err(Error::Invalid("info is not a dict"));
        }

        let name = safe_component(info.get(b"name").and_then(Value::as_bytes).ok_or(Error::Missing("name"))?)
            .ok_or(Error::Invalid("unsafe or empty name"))?;
        let piece_length = info.get(b"piece length").and_then(Value::as_int).ok_or(Error::Missing("piece length"))?;
        if piece_length <= 0 {
            return Err(Error::Invalid("piece length must be positive"));
        }
        let piece_length = piece_length as u64;
        // a whole piece is assembled in memory, so an absurd size would let a torrent exhaust it
        if piece_length > MAX_PIECE_LENGTH {
            return Err(Error::Invalid("piece length is too large"));
        }
        let pieces = info.get(b"pieces").and_then(Value::as_bytes).ok_or(Error::Missing("pieces"))?;
        if pieces.is_empty() || pieces.len() % 20 != 0 {
            return Err(Error::Invalid("pieces length is not a positive multiple of 20"));
        }

        let mut files = Vec::new();
        let mut total: u64 = 0;
        let multi_file = info.get(b"files").is_some();
        if let Some(list) = info.get(b"files") {
            let list = list.as_list().ok_or(Error::Invalid("files is not a list"))?;
            if list.is_empty() {
                return Err(Error::Invalid("empty file list"));
            }
            for f in list {
                let len = f.get(b"length").and_then(Value::as_int).ok_or(Error::Missing("file length"))?;
                if len < 0 {
                    return Err(Error::Invalid("negative file length"));
                }
                let comps = f.get(b"path").and_then(Value::as_list).ok_or(Error::Missing("file path"))?;
                if comps.is_empty() {
                    return Err(Error::Invalid("empty file path"));
                }
                let mut path = Vec::with_capacity(comps.len());
                for c in comps {
                    let c = c.as_bytes().and_then(safe_component).ok_or(Error::Invalid("unsafe path component"))?;
                    path.push(c);
                }
                files.push(FileEntry { path, length: len as u64, offset: total });
                total = total.checked_add(len as u64).ok_or(Error::Invalid("total size overflow"))?;
            }
        } else {
            let len = info.get(b"length").and_then(Value::as_int).ok_or(Error::Missing("length"))?;
            if len < 0 {
                return Err(Error::Invalid("negative length"));
            }
            total = len as u64;
            files.push(FileEntry { path: vec![name.clone()], length: total, offset: 0 });
        }

        // two entries naming one file would overwrite each other and never pass the hash check
        let mut seen = std::collections::HashSet::new();
        let fold = cfg!(any(windows, target_os = "macos"));
        for f in &files {
            let key = f.path.join("/");
            if !seen.insert(if fold { key.to_lowercase() } else { key }) {
                return Err(Error::Invalid("two files have the same path"));
            }
        }

        // the engine keeps data for skipped files in `.<info hash>.parts`; no torrent may write there
        let side_file = |p: &String| {
            let hex =
                p.strip_prefix('.').and_then(|p| p.to_ascii_lowercase().strip_suffix(".parts").map(str::to_owned));
            hex.is_some_and(|h| h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        };
        if files.iter().any(|f| f.path.first().is_some_and(side_file)) {
            return Err(Error::Invalid("a file is named like the engine's own side file"));
        }

        let expected = total.div_ceil(piece_length);
        if expected != (pieces.len() / 20) as u64 {
            return Err(Error::Invalid("piece count does not match total length"));
        }

        // a URL holding spaces or control codes is not a URL, and would be printed as it came
        let url = |u: &String| u.chars().all(|c| crate::printable(c) && c != ' ');
        let announce = root.get(b"announce").and_then(Value::as_bytes).map(lossy).filter(url);
        let mut announce_list = Vec::new();
        if let Some(tiers) = root.get(b"announce-list").and_then(Value::as_list) {
            for t in tiers {
                if let Some(urls) = t.as_list() {
                    let tier: Vec<String> = urls.iter().filter_map(Value::as_bytes).map(lossy).filter(url).collect();
                    if !tier.is_empty() {
                        announce_list.push(tier);
                    }
                }
            }
        }

        Ok(Metainfo {
            info_hash,
            name,
            piece_length,
            pieces,
            files,
            multi_file,
            total_length: total,
            private: info.get(b"private").and_then(Value::as_int) == Some(1),
            announce,
            announce_list,
            info_bytes,
        })
    }

    pub fn num_pieces(&self) -> usize {
        self.pieces.len() / 20
    }

    pub fn piece_hash(&self, index: usize) -> Option<&[u8; 20]> {
        self.pieces.get(index * 20..index * 20 + 20)?.try_into().ok()
    }

    /// Length of piece `index` (the last piece may be short).
    pub fn piece_len(&self, index: usize) -> Option<u64> {
        if index >= self.num_pieces() {
            return None;
        }
        let start = index as u64 * self.piece_length;
        Some(self.piece_length.min(self.total_length - start))
    }

    pub fn info_hash_hex(&self) -> String {
        self.info_hash.iter().map(|b| format!("{b:02x}")).collect()
    }
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Windows gives some names a meaning of their own: devices (`NUL`, `COM1.txt`), characters it forbids, and
/// trailing dots or spaces that it silently drops. Rewrite those so every file lands where it says it does.
fn portable_name(s: &str) -> String {
    let mut out: String = s.chars().map(|c| if c.is_control() || r#"<>"|?*"#.contains(c) { '_' } else { c }).collect();
    let kept = out.trim_end_matches(['.', ' ']).len();
    let dropped = out.len() - kept;
    out.truncate(kept);
    out.extend(std::iter::repeat_n('_', dropped));
    let stem = out.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.ends_with(|c: char| c.is_ascii_digit());
    if numbered || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        out.insert(0, '_');
    }
    out
}

/// A single path component that cannot escape its directory.
fn safe_component(b: &[u8]) -> Option<String> {
    let s = core::str::from_utf8(b).ok()?;
    let bad = s.is_empty()
        || s == "."
        || s == ".."
        || s.bytes().any(|c| c == b'/' || c == b'\\' || c == 0)
        || s.contains(':') && cfg!(windows);
    if bad {
        None
    } else {
        let s: String = s.chars().map(|c| if crate::printable(c) { c } else { '_' }).collect();
        Some(if cfg!(windows) { portable_name(&s) } else { s })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn torrent(info_tail: &str) -> Vec<u8> {
        let mut v = b"d8:announce23:http://tracker.test/ann4:info".to_vec();
        v.extend_from_slice(info_tail.as_bytes());
        v.push(b'e');
        v
    }
    const INFO: &str =
        "d6:lengthi32768e4:name9:test.file12:piece lengthi16384e6:pieces40:AAAAAAAAAAAAAAAAAAAABBBBBBBBBBBBBBBBBBBBe";

    #[test]
    fn infohash_matches_independent_sha1() {
        // expected value computed with Python's hashlib over the exact info bytes
        let t = torrent(INFO);
        let m = Metainfo::parse(&t).unwrap();
        assert_eq!(m.info_hash_hex(), "31124b62025d8e694dd4bfb4a3e1da20239e05a7");
        assert_eq!(m.name, "test.file");
        assert_eq!(m.num_pieces(), 2);
        assert_eq!(m.total_length, 32768);
        assert_eq!(m.piece_hash(1), Some(b"BBBBBBBBBBBBBBBBBBBB"));
        assert_eq!(m.announce.as_deref(), Some("http://tracker.test/ann"));
    }

    #[test]
    fn short_last_piece() {
        let info =
            "d6:lengthi20000e4:name1:a12:piece lengthi16384e6:pieces40:AAAAAAAAAAAAAAAAAAAABBBBBBBBBBBBBBBBBBBBe";
        let t = torrent(info);
        let m = Metainfo::parse(&t).unwrap();
        assert_eq!(m.piece_len(0), Some(16384));
        assert_eq!(m.piece_len(1), Some(20000 - 16384));
        assert_eq!(m.piece_len(2), None);
    }

    #[test]
    fn multi_file_offsets() {
        let info = "d5:filesld6:lengthi10e4:pathl1:aeed6:lengthi5e4:pathl3:sub1:beee4:name3:dir12:piece lengthi16384e6:pieces20:AAAAAAAAAAAAAAAAAAAAe";
        let t = torrent(info);
        let m = Metainfo::parse(&t).unwrap();
        assert_eq!(m.files.len(), 2);
        assert_eq!(m.files[1].offset, 10);
        assert_eq!(m.files[1].path, vec!["sub", "b"]);
        assert_eq!(m.total_length, 15);
    }

    #[test]
    fn rejects_path_traversal() {
        let info =
            "d5:filesld6:lengthi1e4:pathl2:..1:xeee4:name3:dir12:piece lengthi16384e6:pieces20:AAAAAAAAAAAAAAAAAAAAe";
        assert!(matches!(Metainfo::parse(&torrent(info)), Err(Error::Invalid(_))));
        let info = "d6:lengthi1e4:name2:..12:piece lengthi16384e6:pieces20:AAAAAAAAAAAAAAAAAAAAe";
        assert!(Metainfo::parse(&torrent(info)).is_err());
    }

    #[test]
    fn rejects_inconsistent() {
        // 3 pieces claimed for a 1-piece payload
        let info = "d6:lengthi10e4:name1:a12:piece lengthi16384e6:pieces60:AAAAAAAAAAAAAAAAAAAABBBBBBBBBBBBBBBBBBBBCCCCCCCCCCCCCCCCCCCCe";
        assert!(Metainfo::parse(&torrent(info)).is_err());
        // pieces not a multiple of 20
        let info = "d6:lengthi10e4:name1:a12:piece lengthi16384e6:pieces5:AAAAAe";
        assert!(Metainfo::parse(&torrent(info)).is_err());
        // zero piece length
        let info = "d6:lengthi10e4:name1:a12:piece lengthi0e6:pieces20:AAAAAAAAAAAAAAAAAAAAe";
        assert!(Metainfo::parse(&torrent(info)).is_err());
        assert!(Metainfo::parse(b"i1e").is_err());
        assert!(Metainfo::parse(b"de").is_err());
    }

    #[test]
    fn hostile_names_and_sizes_are_defused() {
        for (given, want) in [
            ("NUL", "_NUL"),
            ("com1.txt", "_com1.txt"),
            ("a.", "a_"),
            (".. ", "___"),
            ("x?<y", "x__y"),
            ("normal name.mkv", "normal name.mkv"),
            ("console", "console"),
        ] {
            assert_eq!(portable_name(given), want, "{given:?}");
        }
        let huge = "d6:lengthi1e4:name1:a12:piece lengthi1099511627776e6:pieces20:AAAAAAAAAAAAAAAAAAAAe";
        assert!(Metainfo::parse(&torrent(huge)).is_err());
        let twice = "d5:filesld6:lengthi1e4:pathl1:aeed6:lengthi1e4:pathl1:aeee4:name3:dir12:piece lengthi16384e6:pieces20:AAAAAAAAAAAAAAAAAAAAe";
        assert!(Metainfo::parse(&torrent(twice)).is_err());
    }
}
