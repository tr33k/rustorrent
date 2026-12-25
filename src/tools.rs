//! `rustorrent create` and `rustorrent info`: work on `.torrent` files without joining any swarm.

use crate::cli::{fmt_bytes, is_magnet, parse_rate};
use crate::{eline, emit, file_line};
use rustorrent::create::{create, CreateOptions};
use rustorrent::magnet::{self, Magnet};
use rustorrent::metainfo::Metainfo;
use rustorrent::storage::Layout;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CREATE_HELP: &str = "\
USAGE:
    rustorrent create [OPTIONS] <FILE or FOLDER>

    -t, --tracker <URL>    Tracker to announce to: http, https or udp (repeatable)
    -w, --web-seed <URL>   Web server that has the files (repeatable)
    -o, --output <FILE>    Where to write it (default: <name>.torrent here); never overwrites
        --comment <TEXT>   A note carried in the torrent
        --private          Only the trackers may hand out peers (BEP 27); needs a tracker
        --piece-size <N>   A power of two from 16k to 128m (default: chosen from the size)
    -h, --help             Show this help";

#[derive(Debug, Default)]
struct CreateArgs {
    path: PathBuf,
    output: Option<PathBuf>,
    opts: CreateOptions,
}

/// `None` when help was asked for.
fn create_args(args: &[String]) -> Result<Option<CreateArgs>, String> {
    let mut a = CreateArgs::default();
    let mut paths = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v)),
            _ => (arg.as_str(), None),
        };
        let mut value = || inline.or_else(|| it.next().map(String::as_str)).ok_or(format!("{flag} needs a value"));
        match flag {
            "-h" | "--help" => return Ok(None),
            "-t" | "--tracker" => a.opts.trackers.push(url(value()?, &["http://", "https://", "udp://"])?),
            "-w" | "--web-seed" => a.opts.web_seeds.push(url(value()?, &["http://", "https://"])?),
            "-o" | "--output" => a.output = Some(PathBuf::from(value()?)),
            "--comment" => a.opts.comment = Some(value()?.to_string()),
            "--private" => a.opts.private = true,
            "--piece-size" => {
                let v = value()?;
                let n = parse_rate(v).ok().flatten().ok_or(format!("invalid piece size '{v}' (examples: 256k, 2m)"))?;
                a.opts.piece_length = Some(n);
            }
            f if f.starts_with('-') && f.len() > 1 => return Err(format!("unknown option '{f}'")),
            _ => paths.push(arg),
        }
    }
    match paths[..] {
        [one] => a.path = PathBuf::from(one),
        [] => return Err("give the file or folder to share".into()),
        _ => return Err("one file or folder at a time".into()),
    }
    if a.opts.private && a.opts.trackers.is_empty() {
        return Err("--private needs a --tracker: without one nobody could find the other peers".into());
    }
    Ok(Some(a))
}

fn url(u: &str, schemes: &[&str]) -> Result<String, String> {
    let low = u.to_ascii_lowercase();
    let known = schemes.iter().any(|s| low.len() > s.len() && low.starts_with(s));
    if !known || u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("'{u}' is not a URL starting with {}", schemes.join(" or ")));
    }
    Ok(u.to_string())
}

/// Text from a torrent or a link, made safe to print.
fn clean(s: &str) -> String {
    let odd = |c: char| {
        c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    s.chars().map(|c| if odd(c) { '_' } else { c }).collect()
}

fn row(name: &str, value: &str) {
    emit(&format!("  {name:<11} {value}\n"));
}

/// The facts about a torrent, and the magnet link that leads to it.
fn describe(meta: &Metainfo<'_>) {
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    if meta.v2.is_none() {
        row("info hash", &meta.info_hash_hex());
    }
    if let Some(h) = meta.info_hash_v2 {
        row("v2 hash", &hex(&h));
    }
    let files = meta.files.iter().filter(|f| !f.pad).count();
    row("size", &format!("{}, {files} file{}", fmt_bytes(meta.total_length), if files == 1 { "" } else { "s" }));
    row("pieces", &format!("{} of {}", meta.num_pieces(), fmt_bytes(meta.piece_length)));
    if meta.private {
        row("private", "yes: peers from the trackers only");
    }
    let link = Magnet::of(meta);
    for t in &link.trackers {
        row("tracker", &clean(t));
    }
    for w in &meta.web_seeds {
        row("web seed", &clean(w));
    }
    row("magnet", &link.to_uri());
}

fn show_link(m: &Magnet) {
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    emit(&format!("{}\n", m.name.as_deref().map_or_else(|| "(no name in the link)".into(), clean)));
    row("info hash", &hex(&m.info_hash));
    if let Some(h) = m.info_hash_v2 {
        row("v2 hash", &hex(&h));
    }
    for t in &m.trackers {
        row("tracker", &clean(t));
    }
    for w in &m.web_seeds {
        row("web seed", &clean(w));
    }
    for p in &m.peers {
        row("peer", &p.to_string());
    }
    emit("  (sizes and files are known once it is downloading)\n");
}

/// `rustorrent info`: what is inside torrent files and magnet links.
pub fn info(args: &[String]) -> ExitCode {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        emit("USAGE:\n    rustorrent info <FILE.torrent | magnet:?...>...\n");
        return ExitCode::from(if args.is_empty() { 2 } else { 0 });
    }
    let mut code = ExitCode::SUCCESS;
    for (i, input) in args.iter().enumerate() {
        if i > 0 {
            emit("\n");
        }
        let shown = if is_magnet(input) {
            magnet::parse(input).map(|m| show_link(&m)).map_err(|e| e.to_string())
        } else {
            std::fs::read(input).map_err(|e| e.to_string()).and_then(|bytes| {
                let meta = Metainfo::parse(&bytes).map_err(|e| e.to_string())?;
                emit(&format!("{}\n", clean(&meta.name)));
                describe(&meta);
                let comment = rustorrent::bencode::decode(&bytes).ok();
                if let Some(c) = comment.as_ref().and_then(|c| c.get(b"comment")?.as_bytes()) {
                    row("comment", &clean(&String::from_utf8_lossy(c)));
                }
                emit("\n");
                for (i, f) in Layout::from_metainfo(&meta).files.iter().filter(|f| !f.pad).enumerate() {
                    emit(&format!("{}\n", file_line(i + 1, f.length, &f.path, "")));
                }
                Ok(())
            })
        };
        if let Err(e) = shown {
            eline(&format!("rustorrent: {input}: {e}"));
            code = ExitCode::FAILURE;
        }
    }
    code
}

/// A path as something to paste into a shell.
fn quoted(path: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "-_./\\:~+".contains(c);
    if path.chars().all(plain) {
        path.to_string()
    } else if !path.contains(['$', '`', '"']) {
        format!("\"{path}\"")
    } else {
        // double quotes would let the shell expand these; a name can come from someone else's torrent
        format!("'{}'", path.replace('\'', if cfg!(windows) { "''" } else { "'\\''" }))
    }
}

/// Where the folder that holds `path` is, as something to type.
fn parent_of(path: &Path) -> String {
    let parent = match path.parent() {
        // `.` and `..` do not name what they are, so go one up from them
        _ if path.file_name().is_none() => path.join("..").display().to_string(),
        Some(p) if !p.as_os_str().is_empty() => p.display().to_string(),
        _ => ".".to_string(),
    };
    quoted(&parent)
}

fn make(mut a: CreateArgs) -> Result<(), String> {
    // fail now rather than after reading everything
    let taken = |p: &Path| format!("{} already exists; choose another name with -o", p.display());
    let early = a.output.clone().or_else(|| Some(PathBuf::from(format!("{}.torrent", a.path.file_name()?.to_str()?))));
    if let Some(p) = early.filter(|p| p.exists()) {
        return Err(taken(&p));
    }
    a.opts.created = SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
    let live = std::io::stderr().is_terminal();
    let mut shown = Instant::now();
    let bytes = create(&a.path, &a.opts, |done, total| {
        if live && (shown.elapsed() > Duration::from_millis(200) || done == total) {
            shown = Instant::now();
            let pct = done * 100 / total.max(1);
            let _ = write!(std::io::stderr(), "\rhashing {pct:3}%  {} of {}   ", fmt_bytes(done), fmt_bytes(total));
        }
    })
    .map_err(|e| e.to_string())?;
    if live {
        eline("");
    }
    let meta = Metainfo::parse(&bytes).map_err(|e| e.to_string())?;
    let out = a.output.unwrap_or_else(|| PathBuf::from(format!("{}.torrent", meta.name)));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&out).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => taken(&out),
        _ => format!("{}: {e}", out.display()),
    })?;
    file.write_all(&bytes).map_err(|e| format!("{}: {e}", out.display()))?;
    emit(&format!("made {}\n", out.display()));
    row("name", &clean(&meta.name));
    describe(&meta);
    if a.opts.trackers.is_empty() {
        emit("  (no tracker: others find you through the DHT, so give them the magnet link)\n");
    }
    emit(&format!("\nto seed it:  rustorrent {} -o {}\n", quoted(&out.display().to_string()), parent_of(&a.path)));
    Ok(())
}

/// `rustorrent create`: make a `.torrent` from a file or folder.
pub fn create_command(args: &[String]) -> ExitCode {
    match create_args(args) {
        Ok(None) => {
            emit(&format!("{CREATE_HELP}\n"));
            ExitCode::SUCCESS
        }
        Ok(Some(a)) => match make(a) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eline(&format!("rustorrent: {e}"));
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eline(&format!("rustorrent: {e}\nTry 'rustorrent create --help'."));
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::quoted;

    #[test]
    fn the_seeding_hint_is_safe_to_paste() {
        assert_eq!(quoted("dir/file.torrent"), "dir/file.torrent");
        assert_eq!(quoted("my album.torrent"), "\"my album.torrent\"");
        assert_eq!(quoted("a,b"), "\"a,b\"", "PowerShell would make two arguments of it");
        assert_eq!(quoted("$(x)"), "'$(x)'", "double quotes would let the shell run it");
    }
}
