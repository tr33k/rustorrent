//! Where the data of files nobody asked for goes.
//!
//! A piece shared by a wanted and a skipped file has to be kept whole, to be verified and passed on.
//! Writing the skipped part into the skipped file would make that file appear, often at full
//! length, so it goes into one small side file per torrent instead: a plain run of records,
//! `[torrent offset: u64 LE][length: u32 LE][data]`.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

const HEADER: u64 = 12;

#[derive(Debug, Clone, Copy)]
struct Record {
    /// Where the data starts inside the side file.
    pos: u64,
    len: u32,
}

#[derive(Debug)]
pub(crate) struct PartFile {
    path: PathBuf,
    /// By torrent offset.
    index: BTreeMap<u64, Record>,
    end: u64,
}

impl PartFile {
    /// Read the index of an existing side file, if there is one. Records that cannot belong to a
    /// torrent of `total` bytes, and a tail cut short by a crash, are ignored and later overwritten.
    pub fn open(path: PathBuf, total: u64) -> Self {
        let mut part = PartFile { path, index: BTreeMap::new(), end: 0 };
        let Ok(mut f) = File::open(&part.path) else { return part };
        let size = f.metadata().map_or(0, |m| m.len());
        let mut head = [0u8; HEADER as usize];
        while part.end + HEADER <= size && f.seek(SeekFrom::Start(part.end)).is_ok() && f.read_exact(&mut head).is_ok()
        {
            let offset = u64::from_le_bytes(head[..8].try_into().unwrap());
            let len = u32::from_le_bytes(head[8..].try_into().unwrap());
            let pos = part.end + HEADER;
            let fits = offset.checked_add(u64::from(len)).is_some_and(|e| e <= total);
            if len == 0 || !fits || pos + u64::from(len) > size {
                break;
            }
            part.index.insert(offset, Record { pos, len });
            part.end = pos + u64::from(len);
        }
        part
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    pub fn write(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut f = OpenOptions::new().write(true).create(true).truncate(false).open(&self.path)?;
        let len = u32::try_from(data.len()).map_err(|_| io::Error::other("piece too large"))?;
        match self.index.get(&offset) {
            Some(r) if r.len == len => {
                f.seek(SeekFrom::Start(r.pos))?;
                f.write_all(data)
            }
            _ => {
                f.seek(SeekFrom::Start(self.end))?;
                f.write_all(&offset.to_le_bytes())?;
                f.write_all(&len.to_le_bytes())?;
                f.write_all(data)?;
                self.index.insert(offset, Record { pos: self.end + HEADER, len });
                self.end += HEADER + u64::from(len);
                Ok(())
            }
        }
    }

    /// Fill `buf` from `offset` if one record holds all of it; `false` if none does.
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> io::Result<bool> {
        let Some((&start, r)) = self.index.range(..=offset).next_back() else { return Ok(false) };
        if offset + buf.len() as u64 > start + u64::from(r.len) {
            return Ok(false);
        }
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(r.pos + (offset - start)))?;
        f.read_exact(buf)?;
        Ok(true)
    }

    /// Hand every record starting inside `[from, to)` to `put`, then drop those records. If `put`
    /// fails nothing is dropped. The side file is deleted once it holds nothing.
    pub fn take(&mut self, from: u64, to: u64, mut put: impl FnMut(u64, &[u8]) -> io::Result<()>) -> io::Result<()> {
        let taken: Vec<(u64, u32)> = self.index.range(from..to).map(|(&o, r)| (o, r.len)).collect();
        if taken.is_empty() {
            return Ok(());
        }
        for &(offset, len) in &taken {
            let mut buf = vec![0; len as usize];
            self.read(offset, &mut buf)?;
            put(offset, &buf)?;
        }
        // rewrite what is left beside the old file and swap, so a crash loses nothing
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".new");
        let mut rest = PartFile { path: PathBuf::from(tmp), index: BTreeMap::new(), end: 0 };
        let _ = fs::remove_file(&rest.path);
        for (&offset, r) in self.index.iter().filter(|(&o, _)| o < from || o >= to) {
            let mut buf = vec![0; r.len as usize];
            self.read(offset, &mut buf)?;
            rest.write(offset, &buf)?;
        }
        if rest.index.is_empty() {
            fs::remove_file(&self.path)?;
        } else {
            fs::rename(&rest.path, &self.path)?;
        }
        self.index = rest.index;
        self.end = rest.end;
        Ok(())
    }

    pub fn delete(&mut self) {
        let _ = fs::remove_file(&self.path);
        self.index.clear();
        self.end = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("tc-part-{tag}-{}", std::process::id()));
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn records_survive_reopening_and_a_cut_off_tail_is_ignored() {
        let p = path("reopen");
        let mut a = PartFile::open(p.clone(), 1000);
        a.write(100, b"hello").unwrap();
        a.write(500, b"world").unwrap();
        a.write(100, b"HELLO").unwrap(); // same place: overwritten, not appended
        assert_eq!(fs::metadata(&p).unwrap().len(), 2 * (HEADER + 5));

        let cut = OpenOptions::new().write(true).open(&p).unwrap();
        cut.set_len(2 * (HEADER + 5) - 1).unwrap();
        let mut b = PartFile::open(p.clone(), 1000);
        let mut buf = [0; 3];
        assert!(b.read(101, &mut buf).unwrap());
        assert_eq!(&buf, b"ELL");
        assert!(!b.read(500, &mut buf).unwrap(), "the cut record is gone");
        assert!(!b.read(104, &mut buf).unwrap(), "reaches past its record");
        b.write(500, b"again").unwrap();
        let mut buf = [0; 5];
        assert!(PartFile::open(p.clone(), 1000).read(500, &mut buf).unwrap());
        assert_eq!(&buf, b"again");
        // nothing outside the torrent is believed
        assert!(PartFile::open(p.clone(), 50).is_empty());
        b.delete();
        assert!(!p.exists());
    }

    #[test]
    fn taking_records_leaves_the_others_and_removes_an_empty_file() {
        let p = path("take");
        let mut a = PartFile::open(p.clone(), 1000);
        a.write(0, b"aa").unwrap();
        a.write(10, b"bb").unwrap();
        assert!(a.take(10, 20, |_, _| Err(io::Error::other("no"))).is_err());
        let mut buf = [0; 2];
        assert!(a.read(10, &mut buf).unwrap(), "kept when it could not be moved");

        let mut got = Vec::new();
        a.take(10, 20, |o, d| {
            got.push((o, d.to_vec()));
            Ok(())
        })
        .unwrap();
        assert_eq!(got, [(10, b"bb".to_vec())]);
        assert!(!a.read(10, &mut buf).unwrap() && a.read(0, &mut buf).unwrap());
        assert_eq!(fs::metadata(&p).unwrap().len(), HEADER + 2);
        a.take(0, 1000, |_, _| Ok(())).unwrap();
        assert!(!p.exists());
    }
}
