//! Metainfo (.torrent) parsing: BitTorrent v1 (BEP 3), v2 (BEP 52) and hybrid torrents.
use crate::bencode::{self, Value};
use crate::merkle::{self, Hash, LEAF};
use crate::sha256::sha256;
use core::fmt;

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
/// Deepest directory nesting read from a v2 file tree.
const MAX_TREE_DEPTH: usize = 32;
/// Most `url-list` entries kept.
const MAX_WEB_SEEDS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Path components, already validated (no `..`, no separators, no empties).
    pub path: Vec<String>,
    pub length: u64,
    /// Byte offset of this file within the concatenated torrent payload.
    pub offset: u64,
    /// A padding file (BEP 47): all zeros, never stored or fetched from a web server.
    pub pad: bool,
}

/// The hash one v2 piece must have: the root of a tree of `leaves` block hashes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PieceRoot {
    pub root: Hash,
    pub leaves: u32,
}

/// What a torrent that only has v2 hashes (BEP 52) adds.
#[derive(Debug, Clone)]
pub struct V2 {
    pub pieces: Vec<PieceRoot>,
    /// For every file longer than a piece: its `pieces root`, and the hash of each of its pieces.
    pub layers: Vec<(Hash, Vec<Hash>)>,
}

/// A piece layer that goes with an info dictionary but is not inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerSpec {
    pub root: Hash,
    /// Number of pieces in the file.
    pub pieces: usize,
}

#[derive(Debug, Clone)]
pub struct Metainfo<'a> {
    /// SHA-1 of `info`; for a v2-only torrent, the first 20 bytes of its SHA-256, which is what the wire,
    /// trackers and the DHT use.
    pub info_hash: [u8; 20],
    /// The full SHA-256 of `info`, for v2 and hybrid torrents.
    pub info_hash_v2: Option<Hash>,
    /// Set for a v2-only torrent. A hybrid one is downloaded and verified as v1.
    pub v2: Option<V2>,
    pub name: String,
    pub piece_length: u64,
    /// Raw concatenated 20-byte SHA-1 hashes (borrowed from the input); empty for a v2-only torrent.
    pub pieces: &'a [u8],
    pub files: Vec<FileEntry>,
    /// True when `info.files` was present: file paths then live under a directory named `name`.
    pub multi_file: bool,
    pub total_length: u64,
    pub private: bool,
    pub announce: Option<String>,
    pub announce_list: Vec<Vec<String>>,
    /// Web servers holding the files (BEP 19 `url-list`); only `http` and `https` entries are kept.
    pub web_seeds: Vec<String>,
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
        let version2 = info.get(b"meta version").and_then(Value::as_int) == Some(2);
        let only_v2 = version2 && info.get(b"pieces").is_none();
        let info_hash_v2 = version2.then(|| sha256(info_bytes));
        let info_hash: [u8; 20] = match info_hash_v2 {
            Some(h) if only_v2 => h[..20].try_into().unwrap(),
            _ => crate::sha1_of(&[info_bytes]),
        };

        let (files, multi_file, total) =
            if only_v2 { tree_files(info, &name, piece_length)?.plain() } else { list_files(info, &name)? };
        let pieces: &'a [u8] = if only_v2 {
            &[]
        } else {
            let p = info.get(b"pieces").and_then(Value::as_bytes).ok_or(Error::Missing("pieces"))?;
            if p.is_empty() || p.len() % 20 != 0 {
                return Err(Error::Invalid("pieces length is not a positive multiple of 20"));
            }
            p
        };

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
        if files.iter().any(|f| f.path.first().is_some_and(|p| is_side_file(p))) {
            return Err(Error::Invalid("a file is named like the engine's own side file"));
        }

        let v2 = if only_v2 {
            Some(load_layers(&root, tree_files(info, &name, piece_length)?, piece_length)?)
        } else if total.div_ceil(piece_length) != (pieces.len() / 20) as u64 {
            return Err(Error::Invalid("piece count does not match total length"));
        } else {
            None
        };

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

        let list = match root.get(b"url-list") {
            Some(Value::List(l)) => l.iter().filter_map(Value::as_bytes).map(lossy).collect(),
            Some(Value::Bytes(b)) => vec![lossy(b)],
            _ => Vec::new(),
        };
        let web = |u: &String| {
            let low = u.to_ascii_lowercase();
            url(u) && (low.starts_with("http://") || low.starts_with("https://"))
        };
        let web_seeds: Vec<String> = list.into_iter().filter(web).take(MAX_WEB_SEEDS).collect();

        Ok(Metainfo {
            web_seeds,
            info_hash,
            info_hash_v2,
            v2,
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
        self.v2.as_ref().map_or(self.pieces.len() / 20, |v| v.pieces.len())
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
        if self.v2.is_none() {
            return Some(self.piece_length.min(self.total_length - start));
        }
        // v2 pieces end with their file
        let f = self.files.iter().find(|f| f.offset <= start && start < f.offset + f.length)?;
        Some(self.piece_length.min(f.offset + f.length - start))
    }

    pub fn info_hash_hex(&self) -> String {
        self.info_hash.iter().map(|b| format!("{b:02x}")).collect()
    }
}

type Files = (Vec<FileEntry>, bool, u64);

/// The files of a v1 info dictionary: the entries, whether they sit in a directory, and their total size.
fn list_files(info: &Value<'_>, name: &str) -> Result<Files, Error> {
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
            let pad = f.get(b"attr").and_then(Value::as_bytes).is_some_and(|a| a.contains(&b'p'));
            files.push(FileEntry { path, length: len as u64, offset: total, pad });
            total = total.checked_add(len as u64).ok_or(Error::Invalid("total size overflow"))?;
        }
    } else {
        let len = info.get(b"length").and_then(Value::as_int).ok_or(Error::Missing("length"))?;
        if len < 0 {
            return Err(Error::Invalid("negative length"));
        }
        total = len as u64;
        files.push(FileEntry { path: vec![name.to_string()], length: total, offset: 0, pad: false });
    }
    Ok((files, multi_file, total))
}

/// The files of a v2 `file tree`, each with its `pieces root`.
struct Tree {
    files: Vec<FileEntry>,
    roots: Vec<Option<Hash>>,
    multi_file: bool,
    total: u64,
}
impl Tree {
    fn plain(self) -> Files {
        (self.files, self.multi_file, self.total)
    }
}

fn tree_files(info: &Value<'_>, name: &str, piece_length: u64) -> Result<Tree, Error> {
    if !piece_length.is_power_of_two() || piece_length < LEAF as u64 {
        return Err(Error::Invalid("v2 piece length must be a power of two of at least 16 KiB"));
    }
    let top = info.get(b"file tree").and_then(Value::as_dict).ok_or(Error::Missing("file tree"))?;
    let mut tree = Tree { files: Vec::new(), roots: Vec::new(), multi_file: true, total: 0 };
    let mut end = 0u64;
    walk(&mut tree, top, &mut Vec::new(), piece_length, &mut end)?;
    if tree.total == 0 {
        return Err(Error::Invalid("empty torrent"));
    }
    tree.multi_file = !(tree.files.len() == 1 && tree.files[0].path == [name.to_string()]);
    Ok(tree)
}

fn walk(
    tree: &mut Tree,
    dir: &[(&[u8], Value<'_>)],
    path: &mut Vec<String>,
    piece_length: u64,
    end: &mut u64,
) -> Result<(), Error> {
    if path.len() >= MAX_TREE_DEPTH {
        return Err(Error::Invalid("file tree is too deep"));
    }
    for (key, node) in dir {
        let component = safe_component(key).ok_or(Error::Invalid("unsafe path component"))?;
        let entries = node.as_dict().ok_or(Error::Invalid("file tree entry is not a dict"))?;
        path.push(component);
        if let Some(file) = node.get(b"") {
            if entries.len() != 1 {
                return Err(Error::Invalid("a file in the tree also has entries under it"));
            }
            let length = file.get(b"length").and_then(Value::as_int).ok_or(Error::Missing("file length"))?;
            let length = u64::try_from(length).map_err(|_| Error::Invalid("negative file length"))?;
            let root = match length {
                0 => None,
                _ => Some(
                    file.get(b"pieces root")
                        .and_then(Value::as_bytes)
                        .and_then(|r| Hash::try_from(r).ok())
                        .ok_or(Error::Missing("pieces root"))?,
                ),
            };
            // every non-empty file starts on a piece boundary
            let offset = match length {
                0 => *end,
                _ => end.checked_next_multiple_of(piece_length).ok_or(Error::Invalid("total size overflow"))?,
            };
            if length > 0 {
                *end = offset.checked_add(length).ok_or(Error::Invalid("total size overflow"))?;
                tree.total += length;
            }
            tree.files.push(FileEntry { path: path.clone(), length, offset, pad: false });
            tree.roots.push(root);
        } else {
            walk(tree, entries, path, piece_length, end)?;
        }
        path.pop();
    }
    Ok(())
}

/// Match the `piece layers` outside the info dictionary with the roots inside it.
fn load_layers(root: &Value<'_>, tree: Tree, piece_length: u64) -> Result<V2, Error> {
    let given = root.get(b"piece layers").and_then(Value::as_dict).unwrap_or(&[]);
    let given: std::collections::HashMap<&[u8], &Value<'_>> = given.iter().map(|(k, v)| (*k, v)).collect();
    let blocks = (piece_length / LEAF as u64) as usize;
    let pad = merkle::zero_root(blocks.trailing_zeros());
    let mut v2 = V2 { pieces: Vec::new(), layers: Vec::new() };
    let mut done = std::collections::HashSet::new();
    for (f, r) in tree.files.iter().zip(&tree.roots) {
        let Some(r) = *r else { continue };
        if f.length <= piece_length {
            let leaves = f.length.div_ceil(LEAF as u64).next_power_of_two() as u32;
            v2.pieces.push(PieceRoot { root: r, leaves });
            continue;
        }
        let n = f.length.div_ceil(piece_length);
        let bytes = given.get(&r[..]).and_then(|v| v.as_bytes()).ok_or(Error::Missing("piece layers"))?;
        // the length is checked against the data actually there before anything is sized from it
        if bytes.len() % 32 != 0 || (bytes.len() / 32) as u64 != n {
            return Err(Error::Invalid("piece layer of the wrong length"));
        }
        let layer: Vec<Hash> = bytes.as_chunks::<32>().0.to_vec();
        if !layer_matches(&layer, &r, pad) {
            return Err(Error::Invalid("piece layer does not match its pieces root"));
        }
        v2.pieces.extend(layer.iter().map(|&root| PieceRoot { root, leaves: blocks as u32 }));
        if done.insert(r) {
            v2.layers.push((r, layer));
        }
    }
    Ok(v2)
}

fn layer_matches(layer: &[Hash], root: &Hash, pad: Hash) -> bool {
    merkle::root(layer.to_vec(), layer.len().next_power_of_two(), pad) == *root
}

/// The piece layers a v2-only info dictionary needs from outside itself, as when it came from a magnet link.
/// Empty for v1 and hybrid torrents.
pub fn layers_needed(info_bytes: &[u8]) -> Result<(u64, Vec<LayerSpec>), Error> {
    let info = bencode::decode(info_bytes)?;
    if info.get(b"meta version").and_then(Value::as_int) != Some(2) || info.get(b"pieces").is_some() {
        return Ok((0, Vec::new()));
    }
    let piece_length = info.get(b"piece length").and_then(Value::as_int).ok_or(Error::Missing("piece length"))?;
    let piece_length = u64::try_from(piece_length)
        .ok()
        .filter(|&p| p <= MAX_PIECE_LENGTH)
        .ok_or(Error::Invalid("piece length is too large"))?;
    let tree = tree_files(&info, "", piece_length)?;
    let mut seen = std::collections::HashSet::new();
    let need = tree
        .files
        .iter()
        .zip(&tree.roots)
        .filter(|(f, _)| f.length > piece_length)
        .filter_map(|(f, r)| {
            let pieces = usize::try_from(f.length.div_ceil(piece_length)).ok()?;
            r.filter(|r| seen.insert(*r)).map(|root| LayerSpec { root, pieces })
        })
        .collect();
    Ok((piece_length, need))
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
pub(crate) fn safe_component(b: &[u8]) -> Option<String> {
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

/// Is this the name of a file the engine keeps beside a download: `.<info hash>.parts` or `.resume`?
pub(crate) fn is_side_file(name: &str) -> bool {
    let hex = name.strip_prefix('.').and_then(|p| {
        let p = p.to_ascii_lowercase();
        [".parts", ".resume", ".resume-new"].iter().find_map(|end| p.strip_suffix(end).map(str::to_owned))
    });
    hex.is_some_and(|h| h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()))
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
