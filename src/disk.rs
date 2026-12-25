//! Piece assembly, hash verification and resume-checking on top of a [`Storage`].
use crate::merkle;
use crate::metainfo::{Metainfo, PieceRoot};
use crate::picker::Bitfield;
use crate::storage::{Layout, Storage};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Standard request/block size.
pub const BLOCK: u32 = 16 * 1024;
/// Largest block we will read for a peer (BEP 3 clients cap around 16 KiB; allow some slack).
pub const MAX_READ: u32 = 128 * 1024;

#[derive(Debug)]
pub enum DiskError {
    InvalidPiece,
    InvalidBlock,
    Io(io::Error),
}
impl fmt::Display for DiskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiskError::InvalidPiece => write!(f, "piece index out of range"),
            DiskError::InvalidBlock => write!(f, "block is misaligned, mis-sized or out of range"),
            DiskError::Io(e) => write!(f, "disk I/O error: {e}"),
        }
    }
}
impl std::error::Error for DiskError {}
impl From<io::Error> for DiskError {
    fn from(e: io::Error) -> Self {
        DiskError::Io(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockOutcome {
    /// Stored in memory; piece still incomplete.
    Buffered,
    /// We already had this block; ignored.
    Duplicate,
    /// Last block arrived, the hash matched, piece written to storage.
    PieceVerified,
    /// Last block arrived but the hash did not match; the piece buffer was dropped.
    PieceFailed,
}

/// Result of [`Disk::buffer_block`].
pub enum Buffered {
    Pending,
    Duplicate,
    Complete(CompletedPiece),
}

/// A fully received, not yet verified piece. Owns its bytes, so it can move to another thread.
pub struct CompletedPiece {
    pub index: u32,
    data: Vec<u8>,
}

struct PieceBuffer {
    data: Vec<u8>,
    got: Vec<bool>,
    count: usize,
}

pub struct Disk<S: Storage> {
    layout: Layout,
    hashes: Expected,
    storage: S,
    buffers: Mutex<HashMap<u32, PieceBuffer>>,
    /// Recycled piece-sized buffers: avoids a fresh allocation (and its page faults) per piece.
    pool: Mutex<Vec<Vec<u8>>>,
    closed: AtomicBool,
    writing: AtomicUsize,
}

/// Most memory kept in recycled piece buffers (never fewer than two of them).
const POOL_BYTES: u64 = 64 << 20;

/// What each piece has to hash to.
enum Expected {
    /// 20 bytes of SHA-1 a piece.
    V1(Vec<u8>),
    /// A SHA-256 merkle root a piece (BEP 52).
    V2(Vec<PieceRoot>),
}
impl Expected {
    fn len(&self) -> usize {
        match self {
            Expected::V1(h) => h.len() / 20,
            Expected::V2(p) => p.len(),
        }
    }
    fn matches(&self, i: usize, data: &[u8]) -> bool {
        match self {
            Expected::V1(h) => crate::sha1_of(&[data]) == h[i * 20..i * 20 + 20],
            Expected::V2(p) => merkle::data_root(data, p[i].leaves as usize) == p[i].root,
        }
    }
}

impl<S: Storage> Disk<S> {
    pub fn new(meta: &Metainfo<'_>, storage: S) -> Self {
        Disk {
            layout: Layout::from_metainfo(meta),
            hashes: match &meta.v2 {
                Some(v2) => Expected::V2(v2.pieces.clone()),
                None => Expected::V1(meta.pieces.to_vec()),
            },
            storage,
            buffers: Mutex::new(HashMap::new()),
            pool: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
            writing: AtomicUsize::new(0),
        }
    }
    pub fn layout(&self) -> &Layout {
        &self.layout
    }
    pub fn storage(&self) -> &S {
        &self.storage
    }
    pub fn num_pieces(&self) -> usize {
        self.hashes.len()
    }

    /// Phase 1 (cheap, no hashing, no I/O): validate a block and copy it into the piece buffer.
    /// When it was the last missing block, the assembled piece is handed back for [`Disk::finish_piece`].
    pub fn buffer_block(&self, piece: u32, begin: u32, data: &[u8]) -> Result<Buffered, DiskError> {
        let pi = piece as usize;
        if pi >= self.num_pieces() {
            return Err(DiskError::InvalidPiece);
        }
        let plen = self.layout.piece_len(pi);
        if !begin.is_multiple_of(BLOCK) || u64::from(begin) >= plen {
            return Err(DiskError::InvalidBlock);
        }
        if data.len() as u64 != plen.saturating_sub(u64::from(begin)).min(u64::from(BLOCK)) {
            return Err(DiskError::InvalidBlock);
        }
        let bi = (begin / BLOCK) as usize;
        let total_blocks = plen.div_ceil(u64::from(BLOCK)) as usize;

        let mut map = self.buffers.lock().unwrap();
        map.entry(piece).or_insert_with(|| {
            let mut data = self.pool.lock().unwrap().pop().unwrap_or_default();
            data.clear();
            // room for the whole piece, but memory is only used up as blocks arrive
            data.reserve_exact(plen as usize);
            PieceBuffer { data, got: vec![false; total_blocks], count: 0 }
        });
        let buf = map.get_mut(&piece).unwrap();
        if buf.got[bi] {
            return Ok(Buffered::Duplicate);
        }
        // blocks are aligned and sized exactly, so one lies either wholly inside what is there or wholly past it
        let start = begin as usize;
        if start >= buf.data.len() {
            buf.data.resize(start, 0);
            buf.data.extend_from_slice(data);
        } else {
            buf.data[start..start + data.len()].copy_from_slice(data);
        }
        buf.got[bi] = true;
        buf.count += 1;
        if buf.count < total_blocks {
            return Ok(Buffered::Pending);
        }
        let done = map.remove(&piece).unwrap();
        Ok(Buffered::Complete(CompletedPiece { index: piece, data: done.data }))
    }

    /// Phase 2 (CPU + I/O heavy): verify the hash and write the whole piece in one pass.
    /// Safe to run on any thread, outside any lock.
    pub fn finish_piece(&self, piece: CompletedPiece) -> Result<BlockOutcome, DiskError> {
        let pi = piece.index as usize;
        let ok = self.hashes.matches(pi, &piece.data);
        let written = if ok { self.guarded_write(self.layout.piece_offset(pi), &piece.data) } else { Ok(()) };
        let keep = (POOL_BYTES / self.layout.piece_length.max(1)).clamp(2, 64) as usize;
        let mut pool = self.pool.lock().unwrap();
        if pool.len() < keep {
            pool.push(piece.data);
        }
        drop(pool);
        written?;
        Ok(if ok { BlockOutcome::PieceVerified } else { BlockOutcome::PieceFailed })
    }

    fn guarded_write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.writing.fetch_add(1, Ordering::SeqCst);
        let r = if self.closed.load(Ordering::SeqCst) {
            Err(io::Error::other("torrent closed"))
        } else {
            self.storage.write_at(offset, data)
        };
        self.writing.fetch_sub(1, Ordering::SeqCst);
        r
    }

    /// Refuse further writes and wait for any write already in progress. After this returns
    /// nothing will touch the files again, so they can be deleted safely. Blocks briefly.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        while self.writing.load(Ordering::SeqCst) > 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Both phases in one call (convenient for tests and simple callers).
    pub fn add_block(&self, piece: u32, begin: u32, data: &[u8]) -> Result<BlockOutcome, DiskError> {
        match self.buffer_block(piece, begin, data)? {
            Buffered::Pending => Ok(BlockOutcome::Buffered),
            Buffered::Duplicate => Ok(BlockOutcome::Duplicate),
            Buffered::Complete(p) => self.finish_piece(p),
        }
    }

    /// Read a block for a peer (seeding). Bounds-checked against the piece.
    pub fn read_block(&self, piece: u32, begin: u32, buf: &mut [u8]) -> Result<(), DiskError> {
        let pi = piece as usize;
        if pi >= self.num_pieces() {
            return Err(DiskError::InvalidPiece);
        }
        let len = buf.len() as u64;
        if len == 0 || len > u64::from(MAX_READ) || u64::from(begin) + len > self.layout.piece_len(pi) {
            return Err(DiskError::InvalidBlock);
        }
        self.storage.read_at(self.layout.piece_offset(pi) + u64::from(begin), buf)?;
        Ok(())
    }

    /// Has any block of this piece been received and not yet written?
    pub fn has_data(&self, piece: u32) -> bool {
        self.buffers.lock().unwrap().contains_key(&piece)
    }
    /// Is this block already buffered (received, its piece not finished yet)?
    pub fn has_block(&self, piece: u32, begin: u32) -> bool {
        self.buffers
            .lock()
            .unwrap()
            .get(&piece)
            .is_some_and(|b| b.got.get((begin / BLOCK) as usize).copied().unwrap_or(false))
    }
    /// Drop a partially received piece.
    pub fn discard(&self, piece: u32) {
        self.buffers.lock().unwrap().remove(&piece);
    }
    pub fn buffered_bytes(&self) -> usize {
        self.buffers.lock().unwrap().values().map(|b| b.data.len()).sum()
    }

    /// Hash-check the data already on disk to find out which pieces we have (resume).
    /// Pieces that are missing, short, or unreadable simply count as not-have.
    pub fn recheck(&self, threads: usize) -> Bitfield {
        let n = self.num_pieces();
        let threads = threads.clamp(1, 64);
        let mut ok: Vec<Vec<usize>> = Vec::new();
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..threads)
                .map(|t| {
                    s.spawn(move || {
                        let mut buf = vec![0u8; self.layout.piece_length as usize];
                        let mut good = Vec::new();
                        // contiguous chunks keep each thread's reads sequential
                        let per = n.div_ceil(threads);
                        for i in (t * per)..((t + 1) * per).min(n) {
                            let len = self.layout.piece_len(i) as usize;
                            if self.storage.read_at(self.layout.piece_offset(i), &mut buf[..len]).is_ok()
                                && self.hashes.matches(i, &buf[..len])
                            {
                                good.push(i);
                            }
                        }
                        good
                    })
                })
                .collect();
            ok = handles.into_iter().map(|h| h.join().unwrap()).collect();
        });
        let mut have = Bitfield::new(n);
        ok.into_iter().flatten().for_each(|i| have.set(i));
        have
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{FileStorage, MemStorage};
    use sha1::{Digest, Sha1};

    /// Deterministic pseudo-random payload.
    fn payload(len: usize) -> Vec<u8> {
        let mut x = 0x2545F4914F6CDD1Du64;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    /// Build a multi-file torrent (with a zero-length file in the middle) over `data`.
    fn build(data: &[u8], file_lens: &[usize], piece: usize) -> Vec<u8> {
        assert_eq!(file_lens.iter().sum::<usize>(), data.len());
        let mut hashes = Vec::new();
        for c in data.chunks(piece) {
            hashes.extend_from_slice(&Sha1::digest(c));
        }
        let mut files = String::new();
        for (i, l) in file_lens.iter().enumerate() {
            files += &format!("d6:lengthi{l}e4:pathl2:f{i}ee");
        }
        let mut info =
            format!("d5:filesl{files}e4:name3:dir12:piece lengthi{piece}e6:pieces{}:", hashes.len()).into_bytes();
        info.extend_from_slice(&hashes);
        info.push(b'e');
        let mut t = b"d4:info".to_vec();
        t.extend_from_slice(&info);
        t.push(b'e');
        t
    }

    fn feed<S: Storage>(d: &Disk<S>, data: &[u8], piece: usize, idx: usize) -> BlockOutcome {
        let start = idx * piece;
        let plen = piece.min(data.len() - start);
        let mut last = BlockOutcome::Buffered;
        // deliver blocks in reverse order to exercise out-of-order assembly
        let blocks: Vec<usize> = (0..plen.div_ceil(BLOCK as usize)).rev().collect();
        for b in blocks {
            let off = b * BLOCK as usize;
            let end = (off + BLOCK as usize).min(plen);
            last = d.add_block(idx as u32, off as u32, &data[start + off..start + end]).unwrap();
        }
        last
    }

    #[test]
    fn assemble_verify_read_back() {
        let data = payload(100_000); // 3 pieces of 32 KiB + a 1,696-byte tail
        let torrent = build(&data, &[40_000, 0, 35_000, 25_000], 32768);
        let m = Metainfo::parse(&torrent).unwrap();
        let disk = Disk::new(&m, MemStorage::new(m.total_length));
        assert_eq!(disk.num_pieces(), 4);
        for i in 0..4 {
            assert_eq!(feed(&disk, &data, 32768, i), BlockOutcome::PieceVerified, "piece {i}");
        }
        assert_eq!(disk.storage().snapshot(), data);
        assert_eq!(disk.buffered_bytes(), 0);
        // read arbitrary slices back across piece/file boundaries
        let mut b = vec![0u8; 5000];
        disk.read_block(1, 30_000, &mut b[..2768]).unwrap();
        assert_eq!(&b[..2768], &data[32768 + 30_000..32768 + 32768]);
    }

    #[test]
    fn blocks_may_arrive_with_gaps_and_in_any_order() {
        let data = payload(2 * 65536);
        let torrent = build(&data, &[data.len()], 65536);
        let m = Metainfo::parse(&torrent).unwrap();
        let disk = Disk::new(&m, MemStorage::new(m.total_length));
        // twice over, so the second round reuses the first one's buffer, old contents and all
        for piece in 0..2u32 {
            let mut last = BlockOutcome::Buffered;
            for b in [2u32, 0, 3, 1] {
                let at = (piece * 65536 + b * BLOCK) as usize;
                last = disk.add_block(piece, b * BLOCK, &data[at..at + BLOCK as usize]).unwrap();
            }
            assert_eq!(last, BlockOutcome::PieceVerified, "piece {piece}");
        }
        assert_eq!(disk.storage().snapshot(), data);
    }

    #[test]
    fn corrupt_block_fails_then_retry_succeeds() {
        let data = payload(70_000);
        let torrent = build(&data, &[70_000], 32768);
        let m = Metainfo::parse(&torrent).unwrap();
        let disk = Disk::new(&m, MemStorage::new(m.total_length));
        let mut bad = data[..16384].to_vec();
        bad[10] ^= 0xff;
        assert_eq!(disk.add_block(0, 0, &bad).unwrap(), BlockOutcome::Buffered);
        assert_eq!(disk.add_block(0, 16384, &data[16384..32768]).unwrap(), BlockOutcome::PieceFailed);
        assert_eq!(disk.storage().snapshot()[..32768], vec![0u8; 32768][..], "nothing written on failure");
        assert_eq!(feed(&disk, &data, 32768, 0), BlockOutcome::PieceVerified);
    }

    #[test]
    fn duplicates_and_bad_geometry() {
        let data = payload(40_000);
        let torrent = build(&data, &[40_000], 32768);
        let m = Metainfo::parse(&torrent).unwrap();
        let disk = Disk::new(&m, MemStorage::new(m.total_length));
        assert_eq!(disk.add_block(0, 0, &data[..16384]).unwrap(), BlockOutcome::Buffered);
        assert_eq!(disk.add_block(0, 0, &data[..16384]).unwrap(), BlockOutcome::Duplicate);
        assert!(matches!(disk.add_block(9, 0, &data[..16384]), Err(DiskError::InvalidPiece)));
        assert!(matches!(disk.add_block(0, 100, &data[..16384]), Err(DiskError::InvalidBlock)), "unaligned");
        assert!(matches!(disk.add_block(0, 0, &data[..1000]), Err(DiskError::InvalidBlock)), "short block");
        assert!(matches!(disk.add_block(0, 32768, &data[..16384]), Err(DiskError::InvalidBlock)), "past piece end");
        // short final piece (7232 bytes) must be sent whole
        assert!(matches!(disk.add_block(1, 0, &data[..16384]), Err(DiskError::InvalidBlock)));
        assert!(disk.add_block(1, 0, &data[32768..]).is_ok());
        assert!(disk.buffered_bytes() > 0);
        disk.discard(0);
        let mut b = [0u8; 10];
        assert!(matches!(disk.read_block(0, 32760, &mut b), Err(DiskError::InvalidBlock)));
        assert!(matches!(disk.read_block(0, 0, &mut []), Err(DiskError::InvalidBlock)));
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("rustorrent-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn files_on_disk_resume_and_detect_corruption() {
        let data = payload(100_000);
        let torrent = build(&data, &[40_000, 0, 35_000, 25_000], 32768);
        let m = Metainfo::parse(&torrent).unwrap();
        let root = tmpdir("resume");
        {
            let st = FileStorage::new(&root, Layout::from_metainfo(&m));
            st.prepare().unwrap();
            let disk = Disk::new(&m, st);
            for i in [0usize, 1, 3] {
                // piece 2 never downloaded
                assert_eq!(feed(&disk, &data, 32768, i), BlockOutcome::PieceVerified);
            }
        }
        // layout on disk: dir/f0 .. f3, with the empty file present
        assert_eq!(std::fs::metadata(root.join("dir/f0")).unwrap().len(), 40_000);
        assert_eq!(std::fs::metadata(root.join("dir/f1")).unwrap().len(), 0);
        assert_eq!(std::fs::metadata(root.join("dir/f3")).unwrap().len(), 25_000);

        // fresh process: reopen and recheck
        let disk = Disk::new(&m, FileStorage::with_max_open(&root, Layout::from_metainfo(&m), 2));
        for threads in [1, 3] {
            let have = disk.recheck(threads);
            assert_eq!(have.iter_ones().collect::<Vec<_>>(), vec![0, 1, 3], "threads={threads}");
        }
        // flip one byte inside piece 3 (last 1,696 bytes live in f3)
        let p = root.join("dir/f3");
        let mut raw = std::fs::read(&p).unwrap();
        let n = raw.len();
        raw[n - 5] ^= 1;
        std::fs::write(&p, raw).unwrap();
        let disk = Disk::new(&m, FileStorage::new(&root, Layout::from_metainfo(&m)));
        assert_eq!(disk.recheck(2).iter_ones().collect::<Vec<_>>(), vec![0, 1]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn recheck_with_nothing_on_disk_creates_nothing() {
        let data = payload(50_000);
        let torrent = build(&data, &[50_000], 32768);
        let m = Metainfo::parse(&torrent).unwrap();
        let root = tmpdir("empty");
        let disk = Disk::new(&m, FileStorage::new(&root, Layout::from_metainfo(&m)));
        assert_eq!(disk.recheck(2).count_ones(), 0);
        assert!(!root.exists(), "recheck must not create files");
    }
}
