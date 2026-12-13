//! The interactive client: what `rustorrent` does when run in a terminal. A list of torrents that is remembered
//! between runs, driven by single keys.

use crate::cli::{fmt_bytes, fmt_eta, fmt_rate, Options};
use crate::display::{cell, fit, state_name};
use crate::session::{clean, Id, Item, Session, Source};
use console::{Key, Term};
use rustorrent::engine::{AddOptions, Engine, EngineConfig, State, TorrentHandle, TorrentStats};
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::AbortHandle;

const KEYS: &str = " a add   p pause/resume   d remove   up/down select   q quit";
const WELCOME: &str = "No torrents yet. Press a, paste a magnet link or the path of a .torrent file, then press Enter.";

type Added = (Id, Result<TorrentHandle, String>);

struct Row {
    item: Item,
    handle: Option<TorrentHandle>,
    /// The attempt to add it, while that runs (a magnet link can take a while).
    adding: Option<AbortHandle>,
    error: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Mode {
    List,
    Typing(String),
    ConfirmRemove,
}

pub struct Client {
    engine: Engine,
    session: Session,
    rows: Vec<Row>,
    selected: usize,
    mode: Mode,
    note: String,
    dir: PathBuf,
    defaults: AddOptions,
    peers: Vec<SocketAddr>,
    added: UnboundedSender<Added>,
}

/// One torrent as a line of the list.
fn line(name: &str, size: &str, done: &str, down: &str, up: &str, state: &str, width: usize) -> String {
    let fixed = 2 + 11 + 7 + 13 + 13 + 14;
    let name = cell(name, width.saturating_sub(fixed).clamp(12, 60));
    format!("{name}  {size:>9}  {done:>5}  {down:>11}  {up:>11}  {state}")
}

fn percent(s: &TorrentStats) -> u64 {
    (s.bytes_done * 100).checked_div(s.bytes_total).unwrap_or(100)
}

impl Client {
    pub fn new(engine: Engine, session: Session, o: &Options, dir: PathBuf) -> (Client, UnboundedReceiver<Added>) {
        let (added, rx) = unbounded_channel();
        let defaults = AddOptions {
            sequential: o.sequential,
            only_files: o.only_files.clone(),
            skip_files: o.skip_files.clone(),
            first_files: o.first_files.clone(),
        };
        let client = Client {
            engine,
            session,
            rows: Vec::new(),
            selected: 0,
            mode: Mode::List,
            note: String::new(),
            dir,
            defaults,
            peers: o.peers.clone(),
            added,
        };
        (client, rx)
    }

    /// Bring back what the last run had.
    pub fn restore(&mut self) {
        let (items, bad) = self.session.load();
        for item in items {
            self.rows.push(Row { item, handle: None, adding: None, error: None });
            self.start(self.rows.len() - 1);
        }
        if bad > 0 {
            self.note = format!("{bad} remembered torrent(s) could not be read and were left alone");
        }
    }

    /// Hand row `i` to the engine; the result arrives on the channel.
    fn start(&mut self, i: usize) {
        let row = &mut self.rows[i];
        row.error = None;
        let (engine, item, tx) = (self.engine.clone(), row.item.clone(), self.added.clone());
        let task = tokio::spawn(async move {
            let r = match &item.source {
                Source::Magnet(uri) => engine.add_magnet_with(uri, &item.dir, item.options.clone()).await,
                Source::Torrent(bytes) => engine.add_torrent_with(bytes, &item.dir, item.options.clone()).await,
            };
            let _ = tx.send((item.id, r.map_err(|e| e.to_string())));
        });
        row.adding = Some(task.abort_handle());
    }

    fn save(&mut self, i: usize) {
        if let Err(e) = self.session.save(&self.rows[i].item) {
            self.note = format!("this will be forgotten on quit: {e}");
        }
    }

    /// A magnet link or `.torrent` path, from the command line or the prompt.
    pub fn add(&mut self, input: &str) {
        match Item::from_input(input, &self.dir, self.defaults.clone()) {
            Err(e) => self.note = clean(&e),
            Ok(item) => {
                if let Some(i) = self.rows.iter().position(|r| r.item.id == item.id) {
                    self.selected = i;
                    self.note = "that torrent is already in the list".into();
                    return;
                }
                self.note = format!("added {}", item.name);
                self.rows.push(Row { item, handle: None, adding: None, error: None });
                self.selected = self.rows.len() - 1;
                self.save(self.selected);
                self.start(self.selected);
            }
        }
    }

    pub fn finished_adding(&mut self, (id, result): Added) {
        let Some(row) = self.rows.iter_mut().find(|r| r.item.id == id) else { return };
        row.adding = None;
        match result {
            Ok(h) => {
                if row.item.paused {
                    h.pause();
                }
                self.peers.iter().for_each(|p| h.add_peer(*p));
                row.item.name = clean(h.name());
                row.handle = Some(h);
            }
            Err(e) => row.error = Some(clean(&e)),
        }
    }

    fn toggle_pause(&mut self) {
        let i = self.selected;
        let Some(row) = self.rows.get_mut(i) else { return };
        if row.error.is_some() {
            return self.start(i); // try again
        }
        let stopped = row.handle.as_ref().is_some_and(|h| h.stats().state == State::Finished);
        row.item.paused = !row.item.paused && !stopped;
        if let Some(h) = &row.handle {
            if row.item.paused {
                h.pause();
            } else {
                h.resume();
            }
        }
        self.note = format!("{} {}", if row.item.paused { "paused" } else { "resumed" }, row.item.name);
        self.save(i);
    }

    async fn remove(&mut self, delete_files: bool) {
        if self.selected >= self.rows.len() {
            return;
        }
        let row = self.rows.remove(self.selected);
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        if let Some(t) = row.adding {
            t.abort();
        }
        self.session.remove(&row.item.id);
        let name = row.item.name;
        self.note = match self.engine.remove_torrent(&row.item.id, delete_files).await {
            Ok(()) if delete_files => format!("removed {name} and its files"),
            // nothing was loaded, so we do not know which files are its own
            Err(_) if delete_files => format!("removed {name} from the list; no files were deleted"),
            Err(e) if row.handle.is_some() => format!("removing {name}: {e}"),
            _ => format!("removed {name}; its files are still there"),
        };
    }

    /// React to one key; `false` means quit.
    pub async fn key(&mut self, key: Key) -> bool {
        match std::mem::replace(&mut self.mode, Mode::List) {
            Mode::List => match key {
                Key::Char('q') => return false,
                Key::Char('a') | Key::Enter => {
                    self.note.clear();
                    self.mode = Mode::Typing(String::new());
                }
                Key::ArrowUp | Key::Char('k') => self.selected = self.selected.saturating_sub(1),
                Key::ArrowDown | Key::Char('j') => {
                    self.selected = (self.selected + 1).min(self.rows.len().saturating_sub(1));
                }
                Key::Char('p' | ' ') => self.toggle_pause(),
                Key::Char('d') | Key::Del if !self.rows.is_empty() => self.mode = Mode::ConfirmRemove,
                _ => {}
            },
            Mode::Typing(mut text) => match key {
                Key::Enter => {
                    if !text.trim().is_empty() {
                        self.add(&text);
                    }
                }
                Key::Escape => {}
                Key::Backspace => {
                    text.pop();
                    self.mode = Mode::Typing(text);
                }
                Key::Char(c) => {
                    if !c.is_control() {
                        text.push(c);
                    }
                    self.mode = Mode::Typing(text);
                }
                _ => self.mode = Mode::Typing(text),
            },
            Mode::ConfirmRemove => match key {
                Key::Char('y') => self.remove(false).await,
                Key::Char('f') => self.remove(true).await,
                _ => self.note = "nothing removed".into(),
            },
        }
        true
    }

    /// The screen, as at most `height` lines no wider than `width`.
    pub fn render(&self, width: usize, height: usize) -> Vec<String> {
        let stats: Vec<Option<TorrentStats>> = self.rows.iter().map(|r| r.handle.as_ref().map(|h| h.stats())).collect();
        let total = |f: fn(&TorrentStats) -> u64| stats.iter().flatten().map(f).sum::<u64>();
        let mut out = vec![format!(
            " rustorrent {}   down {}   up {}   saving to {}",
            env!("CARGO_PKG_VERSION"),
            fmt_rate(total(|s| s.download_rate)),
            fmt_rate(total(|s| s.upload_rate)),
            self.dir.display()
        )];
        out.push(String::new());
        // what is below the list: a blank, two lines about the selection, the note or prompt, the keys
        let room = height.saturating_sub(out.len() + 1 + 5).max(1);
        if self.rows.is_empty() {
            out.push(format!(" {WELCOME}"));
        } else {
            out.push(format!("  {}", line("name", "size", "done", "down", "up", "state", width)));
            let first = self.selected.saturating_sub(room - 1);
            for (i, row) in self.rows.iter().enumerate().skip(first).take(room) {
                let mark = if i == self.selected { "> " } else { "  " };
                let text = match &stats[i] {
                    Some(s) => line(
                        &row.item.name,
                        &fmt_bytes(s.bytes_total),
                        &format!("{}%", percent(s)),
                        &fmt_rate(s.download_rate),
                        &fmt_rate(s.upload_rate),
                        state_name(s.state),
                        width,
                    ),
                    None => {
                        let state = match (&row.error, row.item.paused) {
                            (Some(_), _) => "failed",
                            (None, true) => "paused",
                            (None, false) => "finding",
                        };
                        line(&row.item.name, "", "", "", "", state, width)
                    }
                };
                out.push(format!("{mark}{text}"));
            }
        }
        out.push(String::new());
        if let Some(row) = self.rows.get(self.selected) {
            let (first, second) = match stats.get(self.selected).and_then(Option::as_ref) {
                Some(s) => {
                    let left = s.bytes_total.saturating_sub(s.bytes_done);
                    let eta = match s.state {
                        State::Downloading => format!("   time left {}", fmt_eta(left, s.download_rate)),
                        _ => String::new(),
                    };
                    let tracker = s.tracker.as_ref().and_then(|t| t.error.as_ref());
                    let trouble = s.error.as_ref().or(tracker).map_or(String::new(), |e| format!("   {}", clean(e)));
                    (
                        format!(" peers {}   ratio {:.2}{eta}{trouble}", s.peers, s.share_ratio),
                        format!(" in {}", row.item.dir.display()),
                    )
                }
                None => match &row.error {
                    Some(e) => (format!(" {e}"), " press p to try again, or d to remove it".to_string()),
                    None => (" getting the torrent's details from other peers...".to_string(), String::new()),
                },
            };
            out.push(first);
            out.push(second);
        }
        let name = self.rows.get(self.selected).map_or("", |r| r.item.name.as_str());
        out.push(match &self.mode {
            Mode::List => format!(" {}", self.note),
            // the end of a long link is what shows that it arrived whole
            Mode::Typing(text) => {
                let skip = text.chars().count().saturating_sub(width.saturating_sub(24));
                format!(" add (Esc cancels): {}_", text.chars().skip(skip).collect::<String>())
            }
            Mode::ConfirmRemove => format!(" remove {name}?  y: keep files   f: delete files too   other: cancel"),
        });
        out.push(KEYS.to_string());
        out.iter().map(|l| fit(l, width.saturating_sub(1))).collect()
    }
}

/// Single keys, read on a thread of their own: it reads the next one only when told to, so that none is being
/// waited for (with the terminal in raw mode) when we leave.
fn keyboard(term: Term) -> (UnboundedReceiver<Key>, std::sync::mpsc::Sender<()>) {
    let (keys, rx) = unbounded_channel();
    let (go, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(key) = term.read_key() {
            if keys.send(key).is_err() || wait.recv().is_err() {
                break;
            }
        }
    });
    (rx, go)
}

fn draw(term: &Term, client: &Client) {
    let (rows, cols) = term.size();
    let lines = client.render(usize::from(cols), usize::from(rows.saturating_sub(1)));
    let mut out = term.clone();
    let _ = term.move_cursor_to(0, 0);
    for l in lines {
        let _ = term.clear_line();
        let _ = writeln!(out, "{l}");
    }
    let _ = term.clear_to_end_of_screen();
    let _ = term.flush();
}

async fn engine(mut cfg: EngineConfig) -> Result<Engine, String> {
    match Engine::start(cfg.clone()).await {
        Ok(e) => Ok(e),
        // the usual port is taken: any other will do
        Err(_) if cfg.listen.is_some() => {
            cfg.listen.iter_mut().for_each(|a| a.set_port(0));
            Engine::start(cfg).await.map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Where downloads go when `-o` does not say.
fn download_dir(o: &Options) -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    match home.map(|h| h.join("Downloads")).filter(|d| !o.output_given && d.is_dir()) {
        Some(d) => d,
        None => o.output.clone(),
    }
}

pub async fn run(o: Options, cfg: EngineConfig, mut stopper: crate::stop::Stopper) -> ExitCode {
    let started = async {
        let home = crate::session::home().ok_or("cannot tell where your home folder is; set RUSTORRENT_HOME")?;
        let session = Session::open(&home)?;
        let dir = download_dir(&o);
        tokio::fs::create_dir_all(&dir).await.map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        Ok::<_, String>((engine(cfg).await?, session, dir))
    };
    let (engine, session, dir) = match started.await {
        Ok(x) => x,
        Err(e) => {
            crate::eline(&format!("rustorrent: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let (mut client, mut added) = Client::new(engine.clone(), session, &o, dir);
    client.restore();
    o.inputs.iter().for_each(|i| client.add(i));

    let term = Term::buffered_stdout();
    let _ = term.hide_cursor();
    let _ = term.clear_screen();
    let (mut keys, go) = keyboard(term.clone());
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        draw(&term, &client);
        tokio::select! {
            _ = tick.tick() => {}
            _ = stopper.next() => break,
            Some(a) = added.recv() => client.finished_adding(a),
            Some(k) = keys.recv() => {
                if !client.key(k).await {
                    break;
                }
                // a pasted link is many keys: take them all before drawing again
                let _ = go.send(());
                while let Ok(Some(k)) = tokio::time::timeout(Duration::from_millis(5), keys.recv()).await {
                    if !client.key(k).await {
                        return leave(&term, &engine, stopper).await;
                    }
                    let _ = go.send(());
                }
            }
        }
    }
    leave(&term, &engine, stopper).await
}

async fn leave(term: &Term, engine: &Engine, mut stopper: crate::stop::Stopper) -> ExitCode {
    let _ = term.clear_screen();
    let _ = term.show_cursor();
    let _ = term.write_line("saving... (Ctrl-C to quit at once)");
    let _ = term.flush();
    tokio::select! {
        _ = engine.shutdown_graceful(Duration::from_secs(5)) => {}
        _ = stopper.next() => {}
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
