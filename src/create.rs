//! Making a `.torrent` file (BEP 3) from a file or a folder.
//!
//! ```no_run
//! use rustorrent::create::{create, CreateOptions};
//!
//! let opts = CreateOptions { trackers: vec!["udp://tracker.example:6969".into()], ..Default::default() };
//! let torrent = create("my-folder".as_ref(), &opts, |done, total| eprintln!("{done} of {total}"))?;
//! std::fs::write("my-folder.torrent", torrent)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use crate::bencode::{self, Value};
use crate::metainfo::{is_side_file, safe_component, Metainfo, MAX_PIECE_LENGTH};
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const MIN_PIECE: u64 = 16 * 1024;
/// Largest piece size chosen automatically; some clients struggle past this.
const MAX_AUTO_PIECE: u64 = 16 << 20;
/// The automatic piece size is the smallest that keeps a torrent within this many pieces.
const TARGET_PIECES: u64 = 2000;

/// What goes into the torrent besides the files.
#[derive(Debug, Clone, Default)]
pub struct CreateOptions {
    /// Each one is a tier of its own, so that all of them are announced to.
    pub trackers: Vec<String>,
    /// Web servers that have the files (BEP 19).
    pub web_seeds: Vec<String>,
    pub comment: Option<String>,
    /// Peers come from the trackers alone: no DHT, no peer exchange (BEP 27).
    pub private: bool,
    /// A power of two from 16 KiB to 128 MiB; chosen from the size when `None`.
    pub piece_length: Option<u64>,
    /// Seconds since 1970, written as `creation date`; left out when `None`.
    pub created: Option<u64>,
}

#[derive(Debug)]
pub enum CreateError {
    Io(PathBuf, io::Error),
    /// There is not a single byte to share.
    Empty,
    /// A name a torrent cannot carry as it is.
    BadName(PathBuf),
    PieceLength(u64),
    /// A file got shorter while it was being read.
    Changed(PathBuf),
    /// The result is not a torrent that could be read back (for example, far too many files).
    Invalid(crate::metainfo::Error),
}
impl fmt::Display for CreateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CreateError::Io(p, e) => write!(f, "{}: {e}", p.display()),
            CreateError::Empty => write!(f, "there is nothing to share (no file holds any data)"),
            CreateError::BadName(p) => write!(f, "{}: a torrent cannot carry this name", p.display()),
            CreateError::PieceLength(n) => {
                write!(f, "piece size {n} is not a power of two from {MIN_PIECE} to {MAX_PIECE_LENGTH}")
            }
            CreateError::Changed(p) => write!(f, "{}: changed while it was being read", p.display()),
            CreateError::Invalid(e) => write!(f, "cannot make a torrent of this: {e}"),
        }
    }
}
impl std::error::Error for CreateError {}

/// One file to be shared: where it is, and its place inside the torrent (empty for a single-file one).
struct Found {
    at: PathBuf,
    inside: Vec<String>,
    length: u64,
}

/// The piece size for `total` bytes when none was asked for.
pub fn piece_length_for(total: u64) -> u64 {
    let mut piece = MIN_PIECE;
    while piece < MAX_AUTO_PIECE && total.div_ceil(piece) > TARGET_PIECES {
        piece *= 2;
    }
    piece
}

/// The name as a torrent can hold it, or an error naming `at`.
fn name_of(part: &std::ffi::OsStr, at: &Path) -> Result<String, CreateError> {
    let bad = || CreateError::BadName(at.to_path_buf());
    let name = part.to_str().ok_or_else(bad)?;
    // whoever reads the torrent must see the same name, or the files would not be found
    if safe_component(name.as_bytes()).as_deref() != Some(name) {
        return Err(bad());
    }
    Ok(name.to_string())
}

/// Every regular file under `dir`, in name order. Links are not followed.
fn walk(dir: &Path, inside: &mut Vec<String>, out: &mut Vec<Found>) -> Result<(), CreateError> {
    let io = |e| CreateError::Io(dir.to_path_buf(), e);
    let mut entries = std::fs::read_dir(dir).map_err(io)?.collect::<Result<Vec<_>, _>>().map_err(io)?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let at = entry.path();
        let kind = entry.file_type().map_err(|e| CreateError::Io(at.clone(), e))?;
        if kind.is_symlink() {
            continue;
        }
        let name = name_of(&entry.file_name(), &at)?;
        // our own resume records and part files are not part of anything worth sharing
        if inside.is_empty() && is_side_file(&name) {
            continue;
        }
        inside.push(name);
        if kind.is_dir() {
            walk(&at, inside, out)?;
        } else if kind.is_file() {
            let length = entry.metadata().map_err(|e| CreateError::Io(at.clone(), e))?.len();
            out.push(Found { at, inside: inside.clone(), length });
        }
        inside.pop();
    }
    Ok(())
}

/// Read the files end to end and hash them piece by piece.
fn hash(files: &[Found], piece: usize, total: u64, mut progress: impl FnMut(u64, u64)) -> Result<Vec<u8>, CreateError> {
    let mut hashes = Vec::with_capacity(total.div_ceil(piece as u64) as usize * 20);
    let mut buf = Vec::with_capacity(piece);
    let mut done = 0;
    for file in files {
        let io = |e: io::Error| match e.kind() {
            io::ErrorKind::UnexpectedEof => CreateError::Changed(file.at.clone()),
            _ => CreateError::Io(file.at.clone(), e),
        };
        let mut reader = File::open(&file.at).map_err(io)?;
        let mut left = file.length;
        while left > 0 {
            let at = buf.len();
            let want = ((piece - at) as u64).min(left) as usize;
            buf.resize(at + want, 0);
            reader.read_exact(&mut buf[at..]).map_err(io)?;
            left -= want as u64;
            if buf.len() == piece {
                hashes.extend_from_slice(&crate::sha1_of(&[&buf]));
                done += buf.len() as u64;
                progress(done, total);
                buf.clear();
            }
        }
    }
    if !buf.is_empty() {
        hashes.extend_from_slice(&crate::sha1_of(&[&buf]));
        progress(total, total);
    }
    Ok(hashes)
}

/// Read `path`, a file or a folder, and return the bytes of its `.torrent`. `progress` is told how many of the
/// bytes have been hashed, piece by piece.
pub fn create(path: &Path, opts: &CreateOptions, progress: impl FnMut(u64, u64)) -> Result<Vec<u8>, CreateError> {
    let io = |e| CreateError::Io(path.to_path_buf(), e);
    let kind = std::fs::metadata(path).map_err(io)?;
    // `.` and `..` have no name of their own until they are resolved
    let full = if path.file_name().is_some() { path.to_path_buf() } else { path.canonicalize().map_err(io)? };
    let name = name_of(full.file_name().ok_or_else(|| CreateError::BadName(path.to_path_buf()))?, &full)?;
    let mut files = Vec::new();
    if kind.is_dir() {
        walk(path, &mut Vec::new(), &mut files)?;
    } else {
        files.push(Found { at: path.to_path_buf(), inside: Vec::new(), length: kind.len() });
    }
    let total: u64 = files.iter().map(|f| f.length).sum();
    if total == 0 {
        return Err(CreateError::Empty);
    }
    let piece = opts.piece_length.unwrap_or_else(|| piece_length_for(total));
    if !piece.is_power_of_two() || !(MIN_PIECE..=MAX_PIECE_LENGTH).contains(&piece) {
        return Err(CreateError::PieceLength(piece));
    }
    let hashes = hash(&files, piece as usize, total, progress)?;

    fn text(s: &str) -> Value<'_> {
        Value::Bytes(s.as_bytes())
    }
    let int = |n: u64| Value::Int(i64::try_from(n).unwrap_or(i64::MAX));
    // keys go in sorted order, as the format demands
    let mut info: Vec<(&[u8], Value<'_>)> = Vec::new();
    if kind.is_dir() {
        let list = files
            .iter()
            .map(|f| {
                let path = Value::List(f.inside.iter().map(|s| text(s)).collect());
                Value::Dict(vec![(b"length".as_slice(), int(f.length)), (b"path".as_slice(), path)])
            })
            .collect();
        info.push((b"files", Value::List(list)));
    } else {
        info.push((b"length", int(total)));
    }
    info.push((b"name", text(&name)));
    info.push((b"piece length", int(piece)));
    info.push((b"pieces", Value::Bytes(&hashes)));
    if opts.private {
        info.push((b"private", Value::Int(1)));
    }

    let by = concat!("rustorrent/", env!("CARGO_PKG_VERSION"));
    let mut root: Vec<(&[u8], Value<'_>)> = Vec::new();
    if let Some(first) = opts.trackers.first() {
        root.push((b"announce", text(first)));
    }
    if opts.trackers.len() > 1 {
        let tiers = opts.trackers.iter().map(|u| Value::List(vec![text(u)])).collect();
        root.push((b"announce-list", Value::List(tiers)));
    }
    if let Some(c) = &opts.comment {
        root.push((b"comment", text(c)));
    }
    root.push((b"created by", text(by)));
    if let Some(at) = opts.created {
        root.push((b"creation date", int(at)));
    }
    root.push((b"info", Value::Dict(info)));
    if !opts.web_seeds.is_empty() {
        root.push((b"url-list", Value::List(opts.web_seeds.iter().map(|u| text(u)).collect())));
    }
    let out = bencode::encode(&Value::Dict(root));
    // whatever we hand out, we can read
    Metainfo::parse(&out).map_err(CreateError::Invalid)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("rustorrent-make-{tag}-{}", std::process::id()));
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

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 31 + (i >> 8)) as u8).collect()
    }

    #[test]
    fn a_folder_becomes_a_torrent_whose_hashes_match_the_files() {
        let d = Tmp::new("folder");
        let root = d.0.join("album");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let (a, b) = (data(40_000), data(25_000));
        std::fs::write(root.join("b.bin"), &b).unwrap();
        std::fs::write(root.join("sub").join("a.bin"), &a).unwrap();
        std::fs::write(root.join("empty"), b"").unwrap();
        // ours, and left out
        std::fs::write(root.join(format!(".{}.resume", "ab".repeat(20))), b"x").unwrap();
        let opts = CreateOptions {
            trackers: vec!["http://one/announce".into(), "udp://two:80".into()],
            web_seeds: vec!["https://mirror/".into()],
            comment: Some("hello".into()),
            private: true,
            ..CreateOptions::default()
        };
        let mut seen = Vec::new();
        let bytes = create(&root, &opts, |done, total| seen.push((done, total))).unwrap();
        let m = Metainfo::parse(&bytes).unwrap();
        assert_eq!(m.name, "album");
        let files: Vec<(Vec<String>, u64)> = m.files.iter().map(|f| (f.path.clone(), f.length)).collect();
        let path = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(files, [(path(&["b.bin"]), 25_000), (path(&["empty"]), 0), (path(&["sub", "a.bin"]), 40_000)]);
        assert_eq!((m.piece_length, m.private, m.multi_file), (16 * 1024, true, true));
        let whole = [b, a].concat();
        for (i, chunk) in whole.chunks(16 * 1024).enumerate() {
            assert_eq!(m.piece_hash(i).unwrap(), &crate::sha1_of(&[chunk]), "piece {i}");
        }
        assert_eq!(m.announce.as_deref(), Some("http://one/announce"));
        assert_eq!(m.announce_list, [["http://one/announce"], ["udp://two:80"]]);
        assert_eq!(m.web_seeds, ["https://mirror/"]);
        assert_eq!(seen.last(), Some(&(65_000, 65_000)));
        let link = crate::magnet::parse(&crate::magnet::Magnet::of(&m).to_uri()).unwrap();
        assert_eq!((link.info_hash, link.name.as_deref()), (m.info_hash, Some("album")));
        assert_eq!((link.trackers, link.web_seeds), (opts.trackers, opts.web_seeds));
    }

    #[test]
    fn a_single_file_and_its_refusals() {
        let d = Tmp::new("file");
        let file = d.0.join("one.bin");
        std::fs::write(&file, data(100_000)).unwrap();
        let bytes = create(&file, &CreateOptions { piece_length: Some(32 * 1024), ..Default::default() }, |_, _| {});
        let bytes = bytes.unwrap();
        let m = Metainfo::parse(&bytes).unwrap();
        assert_eq!((m.name.as_str(), m.total_length, m.num_pieces(), m.multi_file), ("one.bin", 100_000, 4, false));
        assert_eq!(m.announce, None);
        for bad in [1000, 48 * 1024, MAX_PIECE_LENGTH * 2] {
            let r = create(&file, &CreateOptions { piece_length: Some(bad), ..Default::default() }, |_, _| {});
            assert!(matches!(r, Err(CreateError::PieceLength(n)) if n == bad), "{bad}");
        }
        let empty = d.0.join("nothing");
        std::fs::write(&empty, b"").unwrap();
        assert!(matches!(create(&empty, &CreateOptions::default(), |_, _| {}), Err(CreateError::Empty)));
        let gone = create(&d.0.join("no such"), &CreateOptions::default(), |_, _| {});
        assert!(matches!(gone, Err(CreateError::Io(..))));
    }

    #[test]
    fn piece_size_grows_with_the_content() {
        assert_eq!(piece_length_for(1), 16 * 1024);
        assert_eq!(piece_length_for(2000 * 16 * 1024), 16 * 1024);
        assert_eq!(piece_length_for(2000 * 16 * 1024 + 1), 32 * 1024);
        assert_eq!(piece_length_for(4 << 30), 4 << 20);
        assert_eq!(piece_length_for(u64::MAX / 2), 16 << 20);
    }
}
