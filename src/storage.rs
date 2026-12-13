//! Torrent layout (piece/offset -> files) and storage backends.
use crate::metainfo::Metainfo;
use crate::partfile::PartFile;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

#[derive(Debug, Clone)]
pub struct FileSpan {
    /// Relative to the download root. Components were validated by `Metainfo::parse`.
    pub path: PathBuf,
    pub offset: u64,
    pub length: u64,
    /// A padding file: reads as zeros, writes are dropped, nothing exists on disk.
    pub pad: bool,
}

#[derive(Debug, Clone)]
pub struct Layout {
    pub piece_length: u64,
    pub total: u64,
    pub files: Vec<FileSpan>,
    /// Every file starts on a piece boundary and its last piece is short (BEP 52).
    pub aligned: bool,
}

/// One contiguous run inside a single file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub file: usize,
    pub file_offset: u64,
    pub len: u64,
}

pub struct Segments<'a> {
    files: &'a [FileSpan],
    idx: usize,
    off: u64,
    left: u64,
}

impl Iterator for Segments<'_> {
    type Item = Segment;
    fn next(&mut self) -> Option<Segment> {
        while self.left > 0 {
            let f = self.files.get(self.idx)?;
            if f.length == 0 || self.off >= f.offset + f.length {
                self.idx += 1;
                continue;
            }
            let file_offset = self.off - f.offset;
            let n = (f.length - file_offset).min(self.left);
            let seg = Segment { file: self.idx, file_offset, len: n };
            self.off += n;
            self.left -= n;
            self.idx += 1;
            return Some(seg);
        }
        None
    }
}

impl Layout {
    pub fn from_metainfo(m: &Metainfo<'_>) -> Self {
        let files = m
            .files
            .iter()
            .map(|f| {
                let mut p = PathBuf::new();
                if m.multi_file {
                    p.push(&m.name);
                }
                f.path.iter().for_each(|c| p.push(c));
                FileSpan { path: p, offset: f.offset, length: f.length, pad: f.pad }
            })
            .collect();
        let total = m.files.iter().map(|f| f.offset + f.length).max().unwrap_or(0);
        Layout { piece_length: m.piece_length, total, files, aligned: m.v2.is_some() }
    }

    pub fn num_pieces(&self) -> usize {
        self.total.div_ceil(self.piece_length) as usize
    }
    pub fn piece_offset(&self, i: usize) -> u64 {
        i as u64 * self.piece_length
    }
    pub fn piece_len(&self, i: usize) -> u64 {
        let start = self.piece_offset(i);
        let mut end = self.total;
        if self.aligned {
            let at = self.files.partition_point(|f| f.offset + f.length <= start);
            end = self.files.get(at).map_or(start, |f| f.offset + f.length);
        }
        self.piece_length.min(end.saturating_sub(start))
    }

    /// Split `[offset, offset+len)` into per-file runs (skipping zero-length files).
    pub fn segments(&self, offset: u64, len: u64) -> Segments<'_> {
        let idx = self.files.partition_point(|f| f.offset + f.length <= offset);
        Segments { files: &self.files, idx, off: offset, left: len }
    }
}

/// Byte-addressed view of the whole torrent payload.
pub trait Storage: Send + Sync {
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()>;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

fn check_range(total: u64, offset: u64, len: usize) -> io::Result<()> {
    match offset.checked_add(len as u64) {
        Some(end) if end <= total => Ok(()),
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "range outside torrent")),
    }
}

/// RAM-backed storage, for tests and benchmarks.
pub struct MemStorage {
    data: RwLock<Vec<u8>>,
}
impl MemStorage {
    pub fn new(total: u64) -> Self {
        MemStorage { data: RwLock::new(vec![0; total as usize]) }
    }
    pub fn snapshot(&self) -> Vec<u8> {
        self.data.read().unwrap().clone()
    }
}
impl Storage for MemStorage {
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut d = self.data.write().unwrap();
        check_range(d.len() as u64, offset, data.len())?;
        d[offset as usize..offset as usize + data.len()].copy_from_slice(data);
        Ok(())
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let d = self.data.read().unwrap();
        check_range(d.len() as u64, offset, buf.len())?;
        buf.copy_from_slice(&d[offset as usize..offset as usize + buf.len()]);
        Ok(())
    }
}

// ---- positional I/O that never touches a shared cursor ----
#[cfg(unix)]
fn pwrite(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}
#[cfg(unix)]
fn pread(f: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, off)
}
#[cfg(windows)]
fn pwrite(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}
#[cfg(windows)]
fn pread(f: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_read(buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let rest = buf;
        buf = &mut rest[n..];
        off += n as u64;
    }
    Ok(())
}

struct Handles {
    map: HashMap<usize, Arc<File>>,
    order: VecDeque<usize>,
}

/// Files under `root`, opened lazily with a bounded number of open handles.
pub struct FileStorage {
    root: PathBuf,
    layout: Layout,
    handles: Mutex<Handles>,
    max_open: usize,
    /// Files nobody asked for: they are not preallocated.
    skipped: Vec<AtomicBool>,
    /// Takes the data of skipped files that are not on disk (see [`FileStorage::with_part_file`]).
    part: Option<Mutex<PartFile>>,
}

impl FileStorage {
    pub fn new(root: impl Into<PathBuf>, layout: Layout) -> Self {
        Self::with_max_open(root, layout, 128)
    }
    pub fn with_max_open(root: impl Into<PathBuf>, layout: Layout, max_open: usize) -> Self {
        FileStorage {
            skipped: layout.files.iter().map(|_| AtomicBool::new(false)).collect(),
            part: None,
            root: root.into(),
            layout,
            handles: Mutex::new(Handles { map: HashMap::new(), order: VecDeque::new() }),
            max_open: max_open.max(1),
        }
    }
    /// Keep what belongs to skipped files in the side file `path` instead of creating them. Without
    /// one, a skipped file is created when a piece it shares with a wanted file is written.
    pub fn with_part_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.part = Some(Mutex::new(PartFile::open(path.into(), self.layout.total)));
        self
    }
    /// Is anything held in the side file?
    pub fn has_part_data(&self) -> bool {
        self.part.as_ref().is_some_and(|p| !p.lock().unwrap().is_empty())
    }
    /// Move what the side file holds for this file into the file itself (it is wanted now).
    pub fn restore(&self, file: usize) -> io::Result<()> {
        let (Some(part), Some(span)) = (&self.part, self.layout.files.get(file)) else { return Ok(()) };
        let mut part = part.lock().unwrap();
        part.take(span.offset, span.offset + span.length, |offset, data| {
            self.preallocate(file)?;
            pwrite(&*self.file(file, true)?, data, offset - span.offset)
        })
    }
    /// Make the writes so far durable.
    pub fn sync(&self) -> io::Result<()> {
        let open: Vec<Arc<File>> = self.handles.lock().unwrap().map.values().cloned().collect();
        // a handle opened read-only has nothing to flush, and Windows refuses to try
        open.iter().try_for_each(|f| match f.sync_all() {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(()),
            r => r,
        })
    }
    /// Delete the side file.
    pub fn delete_part_file(&self) {
        if let Some(p) = &self.part {
            p.lock().unwrap().delete();
        }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Mark a file as not wanted (or wanted again). A skipped file is not created by
    /// [`prepare`](Self::prepare); it still appears if a piece shared with a wanted file is written.
    pub fn set_skipped(&self, file: usize, skipped: bool) {
        if let Some(s) = self.skipped.get(file) {
            s.store(skipped, Ordering::Relaxed);
        }
    }
    fn is_skipped(&self, file: usize) -> bool {
        self.skipped[file].load(Ordering::Relaxed)
    }

    /// Create every wanted file (including empty ones) at its final size. Sparse where the OS allows.
    pub fn prepare(&self) -> io::Result<()> {
        for i in 0..self.layout.files.len() {
            if !self.is_skipped(i) && !self.layout.files[i].pad {
                self.preallocate(i)?;
            }
        }
        Ok(())
    }

    /// Create one file at its final size, whether or not a handle to it is already cached.
    pub fn preallocate(&self, idx: usize) -> io::Result<()> {
        let f = self.file(idx, true)?;
        let len = self.layout.files[idx].length;
        if f.metadata()?.len() < len {
            f.set_len(len)?;
        }
        Ok(())
    }

    fn open(&self, idx: usize, create: bool) -> io::Result<File> {
        let span = &self.layout.files[idx];
        let path = self.root.join(&span.path);
        if create {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path)?;
            if !self.is_skipped(idx) && f.metadata()?.len() < span.length {
                f.set_len(span.length)?;
            }
            Ok(f)
        } else {
            match OpenOptions::new().read(true).write(true).open(&path) {
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => OpenOptions::new().read(true).open(&path),
                r => r,
            }
        }
    }

    fn file(&self, idx: usize, create: bool) -> io::Result<Arc<File>> {
        let mut h = self.handles.lock().unwrap();
        if let Some(f) = h.map.get(&idx) {
            return Ok(f.clone());
        }
        let f = Arc::new(self.open(idx, create)?);
        h.map.insert(idx, f.clone());
        h.order.push_back(idx);
        while h.order.len() > self.max_open {
            if let Some(old) = h.order.pop_front() {
                h.map.remove(&old);
            }
        }
        Ok(f)
    }
}

impl Storage for FileStorage {
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        check_range(self.layout.total, offset, data.len())?;
        let mut done = 0usize;
        for s in self.layout.segments(offset, data.len() as u64) {
            let bytes = &data[done..done + s.len as usize];
            done += s.len as usize;
            if self.layout.files[s.file].pad {
                continue;
            }
            if let (true, Some(part)) = (self.is_skipped(s.file), &self.part) {
                let span = &self.layout.files[s.file];
                let mut part = part.lock().unwrap();
                // asked again under the lock, so this cannot slip in behind a `restore`
                if self.is_skipped(s.file) && !self.root.join(&span.path).exists() {
                    part.write(span.offset + s.file_offset, bytes)?;
                    continue;
                }
            }
            let f = self.file(s.file, true)?;
            pwrite(&f, bytes, s.file_offset)?;
        }
        Ok(())
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(self.layout.total, offset, buf.len())?;
        let mut done = 0usize;
        for s in self.layout.segments(offset, buf.len() as u64) {
            let out = &mut buf[done..done + s.len as usize];
            done += s.len as usize;
            if self.layout.files[s.file].pad {
                out.fill(0);
                continue;
            }
            if let Some(part) = &self.part {
                let part = part.lock().unwrap();
                if !part.is_empty() && part.read(self.layout.files[s.file].offset + s.file_offset, out)? {
                    continue;
                }
            }
            let f = self.file(s.file, false)?;
            pread(&f, out, s.file_offset)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(lens: &[u64], piece: u64) -> Layout {
        let mut off = 0;
        let files = lens
            .iter()
            .enumerate()
            .map(|(i, &l)| {
                let f = FileSpan { path: PathBuf::from(format!("d/f{i}")), offset: off, length: l, pad: false };
                off += l;
                f
            })
            .collect();
        Layout { piece_length: piece, total: off, files, aligned: false }
    }

    #[test]
    fn segments_cross_files_and_skip_empty() {
        let l = layout(&[10, 0, 5, 20], 16);
        let segs: Vec<_> = l.segments(8, 12).collect();
        assert_eq!(
            segs,
            vec![
                Segment { file: 0, file_offset: 8, len: 2 },
                Segment { file: 2, file_offset: 0, len: 5 },
                Segment { file: 3, file_offset: 0, len: 5 },
            ]
        );
        assert_eq!(l.segments(0, 0).count(), 0);
        assert_eq!(l.segments(10, 5).collect::<Vec<_>>(), vec![Segment { file: 2, file_offset: 0, len: 5 }]);
        assert_eq!(l.num_pieces(), 3);
        assert_eq!(l.piece_len(2), 3);
        // total bytes covered == requested
        assert_eq!(l.segments(0, l.total).map(|s| s.len).sum::<u64>(), l.total);
    }

    #[test]
    fn mem_storage_bounds() {
        let m = MemStorage::new(8);
        m.write_at(2, b"abc").unwrap();
        let mut b = [0u8; 3];
        m.read_at(2, &mut b).unwrap();
        assert_eq!(&b, b"abc");
        assert!(m.write_at(7, b"xx").is_err());
        assert!(m.read_at(u64::MAX, &mut b).is_err());
    }
}
