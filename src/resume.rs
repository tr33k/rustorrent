//! Fast resume: what we had, written at a clean stop, so the next start need not hash everything again.
//!
//! The record is trusted only while every file still has the size and modification time it had then, and it is
//! deleted as soon as it is read: a run that ends any other way leaves none, and the files are checked in full.
use crate::picker::Bitfield;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const MAGIC: &[u8; 8] = b"RTRESUM1";
/// Far more than any real record (2 million pieces and 100,000 files).
const MAX_RECORD: u64 = 4 << 20;

/// Size and modification time; all ones for a file that is not there.
fn stamp(path: &Path) -> [u8; 24] {
    let mut out = [0xff; 24];
    if let Ok(m) = fs::metadata(path) {
        let when = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
        out[..8].copy_from_slice(&m.len().to_be_bytes());
        out[8..].copy_from_slice(&when.to_be_bytes());
    }
    out
}

pub(crate) fn save(path: &Path, info_hash: &[u8; 20], have: &Bitfield, files: &[PathBuf]) -> io::Result<()> {
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(info_hash);
    out.extend_from_slice(have.as_bytes());
    files.iter().for_each(|f| out.extend_from_slice(&stamp(f)));
    // written aside and renamed, so a half-written record is never read
    let tmp = path.with_extension("resume-new");
    let mut f = fs::File::create(&tmp)?;
    f.write_all(&out)?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, path)
}

/// Read and delete the record; `None` unless it is for this torrent and no file has changed since.
pub(crate) fn take(path: &Path, info_hash: &[u8; 20], pieces: usize, files: &[PathBuf]) -> Option<Bitfield> {
    let mut data = Vec::new();
    fs::File::open(path).ok()?.take(MAX_RECORD).read_to_end(&mut data).ok()?;
    fs::remove_file(path).ok()?; // a record we cannot remove could be read again after the files changed
    let rest = data.strip_prefix(MAGIC.as_slice())?.strip_prefix(info_hash.as_slice())?;
    let (bits, stamps) = rest.split_at_checked(pieces.div_ceil(8))?;
    let unchanged = stamps.len() == files.len() * 24
        && stamps.as_chunks::<24>().0.iter().zip(files).all(|(then, f)| *then == stamp(f));
    if !unchanged {
        return None;
    }
    Bitfield::from_wire(bits, pieces).ok()
}
