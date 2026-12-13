//! What the interactive client remembers between runs: one small file per torrent, in `~/.rustorrent/session`
//! (`RUSTORRENT_HOME` moves it).

use rustorrent::engine::AddOptions;
use rustorrent::magnet;
use rustorrent::metainfo::Metainfo;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

pub type Id = [u8; 20];

#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    Magnet(String),
    /// The `.torrent` itself, copied, so that deleting the original changes nothing.
    Torrent(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct Item {
    pub id: Id,
    pub name: String,
    pub source: Source,
    pub dir: PathBuf,
    pub paused: bool,
    pub options: AddOptions,
}

/// Names come from strangers and go to a terminal.
pub fn clean(s: &str) -> String {
    let harmless = |c: &char| {
        !c.is_control() && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    s.chars().filter(harmless).collect()
}

fn hex(id: &Id) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// Magnet or `.torrent`: its id and name.
fn identify(source: &Source) -> Result<(Id, String), String> {
    match source {
        Source::Magnet(uri) => {
            let m = magnet::parse(uri).map_err(|e| e.to_string())?;
            let name = m.name.clone().unwrap_or_else(|| format!("magnet {}", &hex(&m.info_hash)[..12]));
            Ok((m.info_hash, clean(&name)))
        }
        Source::Torrent(bytes) => {
            let m = Metainfo::parse(bytes).map_err(|e| e.to_string())?;
            Ok((m.info_hash, clean(&m.name)))
        }
    }
}

impl Item {
    /// From what the user typed or pasted: a magnet link, or the path of a `.torrent` file.
    pub fn from_input(input: &str, dir: &Path, options: AddOptions) -> Result<Item, String> {
        // dragging a file onto a terminal often quotes it
        let input = input.trim().trim_matches(['"', '\'']);
        let source = if crate::cli::is_magnet(input) {
            Source::Magnet(input.to_string())
        } else {
            let size = fs::metadata(input).map_err(|e| format!("{input}: {e}"))?.len();
            if size > 32 << 20 {
                return Err(format!("{input}: too large to be a .torrent file"));
            }
            Source::Torrent(fs::read(input).map_err(|e| format!("{input}: {e}"))?)
        };
        let (id, name) = identify(&source)?;
        let dir = std::path::absolute(dir).map_err(|e| e.to_string())?;
        Ok(Item { id, name, source, dir, paused: false, options })
    }
}

pub fn home() -> Option<PathBuf> {
    let set = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    set("RUSTORRENT_HOME").or_else(|| set("HOME").or_else(|| set("USERPROFILE")).map(|h| h.join(".rustorrent")))
}

pub struct Session {
    dir: PathBuf,
    /// Held while we run: two clients writing the same downloads would ruin them.
    _lock: File,
}

fn numbers(list: &[usize]) -> String {
    list.iter().map(usize::to_string).collect::<Vec<_>>().join(",")
}

fn parse_numbers(s: &str) -> Vec<usize> {
    s.split(',').filter_map(|n| n.parse().ok()).collect()
}

/// Written aside and renamed, so that a crash cannot leave half a file.
fn replace(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("new");
    fs::write(&tmp, data)?;
    fs::rename(tmp, path)
}

impl Session {
    pub fn open(home: &Path) -> Result<Session, String> {
        let dir = home.join("session");
        let why = |e: &dyn std::fmt::Display| format!("cannot use {}: {e}", dir.display());
        fs::create_dir_all(&dir).map_err(|e| why(&e))?;
        let lock = File::create(dir.join("lock")).map_err(|e| why(&e))?;
        lock.try_lock().map_err(|_| "another rustorrent is already running".to_string())?;
        Ok(Session { dir, _lock: lock })
    }

    fn file(&self, id: &Id, kind: &str) -> PathBuf {
        self.dir.join(format!("{}.{kind}", hex(id)))
    }

    pub fn save(&self, item: &Item) -> io::Result<()> {
        let dir = item.dir.to_str().filter(|d| !d.contains(['\n', '\r']));
        let dir = dir.ok_or_else(|| io::Error::other("the folder's name cannot be saved"))?;
        let o = &item.options;
        let mut text = format!(
            "dir={dir}\npaused={}\nsequential={}\nonly={}\nskip={}\nfirst={}\n",
            u8::from(item.paused),
            u8::from(o.sequential),
            numbers(&o.only_files),
            numbers(&o.skip_files),
            numbers(&o.first_files),
        );
        match &item.source {
            Source::Magnet(uri) => text.push_str(&format!("magnet={}\n", uri.replace(['\n', '\r'], ""))),
            Source::Torrent(bytes) => replace(&self.file(&item.id, "torrent"), bytes)?,
        }
        replace(&self.file(&item.id, "entry"), text.as_bytes())
    }

    pub fn remove(&self, id: &Id) {
        for kind in ["entry", "torrent"] {
            let _ = fs::remove_file(self.file(id, kind));
        }
    }

    fn read(&self, entry: &Path) -> Option<Item> {
        let text = fs::read_to_string(entry).ok()?;
        let get = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
        let source = match get("magnet") {
            Some(uri) => Source::Magnet(uri.to_string()),
            None => Source::Torrent(fs::read(entry.with_extension("torrent")).ok()?),
        };
        let (id, name) = identify(&source).ok()?;
        let options = AddOptions {
            sequential: get("sequential") == Some("1"),
            only_files: parse_numbers(get("only").unwrap_or("")),
            skip_files: parse_numbers(get("skip").unwrap_or("")),
            first_files: parse_numbers(get("first").unwrap_or("")),
        };
        Some(Item { id, name, source, dir: get("dir")?.into(), paused: get("paused") == Some("1"), options })
    }

    /// Everything remembered, by name, and the number of entries that could not be read (they are left alone).
    pub fn load(&self) -> (Vec<Item>, usize) {
        let (mut items, mut bad) = (Vec::new(), 0);
        for path in fs::read_dir(&self.dir).into_iter().flatten().flatten().map(|e| e.path()) {
            if path.extension().is_some_and(|x| x == "entry") {
                match self.read(&path) {
                    Some(i) => items.push(i),
                    None => bad += 1,
                }
            }
        }
        items.sort_by_key(|i| i.name.to_lowercase());
        (items, bad)
    }
}
