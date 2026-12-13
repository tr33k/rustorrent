//! The interactive client: what `rustorrent` does when run in a terminal. A list of torrents that is remembered
//! between runs, driven by single keys.

use crate::cli::{fmt_bytes, fmt_duration, fmt_rate, Options};
use crate::display::{cell, fit};
use crate::session::{clean, Id, Item, Session, Source};
use console::{Key, Style, Term};
use rustorrent::engine::{AddOptions, Engine, EngineConfig, State, TorrentHandle, TorrentStats};
use std::collections::VecDeque;
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::AbortHandle;

const KEYS: &str = " [a] Add   [p] Pause/Resume   [d] Remove   [↑↓] Select   [q] Quit";
const WELCOME: [&str; 3] = [
    "No torrents yet.",
    "Press a, paste a magnet link or the path of a .torrent file, then press Enter.",
    "Downloads keep going while this window is open, and are remembered when you close it.",
];

type Added = (Id, Result<TorrentHandle, String>);

/// How far back a shown speed looks. Blocks arrive in bursts, so anything much shorter jumps about.
const WINDOW: Duration = Duration::from_secs(5);

/// Download and upload speed, averaged over [`WINDOW`], from the running byte counts.
#[derive(Default)]
struct Meter {
    /// When, downloaded, uploaded.
    seen: VecDeque<(Instant, u64, u64)>,
}

impl Meter {
    fn record(&mut self, now: Instant, down: u64, up: u64) {
        self.seen.push_back((now, down, up));
        while self.seen.front().is_some_and(|s| now.duration_since(s.0) > WINDOW) {
            self.seen.pop_front();
        }
    }

    /// Bytes a second, down and up.
    fn rates(&self) -> (u64, u64) {
        let (Some(first), Some(last)) = (self.seen.front(), self.seen.back()) else { return (0, 0) };
        // over less than a second the figure means little, so it is not scaled up from less
        let span = last.0.duration_since(first.0).max(Duration::from_secs(1)).as_secs_f64();
        let rate = |a: u64, b: u64| (b.saturating_sub(a) as f64 / span) as u64;
        (rate(first.1, last.1), rate(first.2, last.2))
    }
}

struct Row {
    meter: Meter,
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
    /// Draw with colours.
    color: bool,
}

/// Which columns fit, and how wide the elastic ones are.
struct Columns {
    name: usize,
    size: bool,
    bar: usize,
    down: bool,
    up: bool,
    left: bool,
}

impl Columns {
    fn for_width(width: usize) -> Columns {
        let bar = match width {
            120.. => 20,
            95.. => 10,
            _ => 0,
        };
        let (size, down, up, left) = (width >= 50, width >= 70, width >= 80, width >= 110);
        // the marker, the percentage and the status are always there
        let mut used = 2 + 6 + 13;
        used += if size { 12 } else { 0 };
        used += if bar > 0 { bar + 1 } else { 0 };
        used += if down { 13 } else { 0 };
        used += if up { 13 } else { 0 };
        used += if left { 10 } else { 0 };
        let name = width.saturating_sub(used + 1).max(8);
        Columns { name, size, bar, down, up, left }
    }

    /// One row. `status` is styled apart from the rest, so it is returned apart.
    fn row(&self, mark: &str, c: &[&str; 6]) -> String {
        let [name, size, progress, down, up, left] = c;
        let mut out = format!("{mark}{}", cell(name, self.name));
        if self.size {
            out.push_str(&format!("  {size:>10}"));
        }
        let progress_width = if self.bar > 0 { self.bar + 5 } else { 4 };
        out.push_str(&format!("  {progress:>progress_width$}"));
        for (wanted, text, w) in [(self.down, down, 11), (self.up, up, 11), (self.left, left, 8)] {
            if wanted {
                out.push_str(&format!("  {text:>w$}"));
            }
        }
        out.push_str("  ");
        out
    }
}

fn percent(s: &TorrentStats) -> u64 {
    (s.bytes_done * 100).checked_div(s.bytes_total).unwrap_or(100)
}

fn progress(s: &TorrentStats, bar: usize) -> String {
    let p = percent(s);
    if bar == 0 {
        return format!("{p}%");
    }
    let full = (p as usize * bar / 100).min(bar);
    format!("{}{} {p:>3}%", "█".repeat(full), "░".repeat(bar - full))
}

/// A speed, or a dash for none: a column of "0 B/s" is noise.
fn speed(n: u64) -> String {
    if n == 0 {
        "-".into()
    } else {
        fmt_rate(n)
    }
}

fn time_left(s: &TorrentStats) -> String {
    let left = s.bytes_total.saturating_sub(s.bytes_done);
    match (s.state, s.download_rate) {
        (State::Downloading, rate) if rate > 0 => fmt_duration(Duration::from_secs(left.div_ceil(rate))),
        _ => "-".into(),
    }
}

/// The word for a torrent's condition and its colour.
fn status(row: &Row, stats: Option<&TorrentStats>) -> (&'static str, Style) {
    let plain = Style::new();
    match stats.map(|s| s.state) {
        Some(State::Checking) => ("Checking", plain.magenta()),
        Some(State::Downloading) => ("Downloading", plain.cyan()),
        Some(State::Seeding) => ("Seeding", plain.green()),
        Some(State::Paused) => ("Paused", plain.yellow()),
        Some(State::Finished) => ("Finished", plain.green()),
        Some(State::Error) => ("Error", plain.red()),
        None if row.error.is_some() => ("Failed", plain.red()),
        None if row.item.paused => ("Paused", plain.yellow()),
        None => ("Finding", plain.magenta()),
    }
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
            color: !o.no_color && console::colors_enabled(),
        };
        (client, rx)
    }

    /// Bring back what the last run had.
    pub fn restore(&mut self) {
        let (items, bad) = self.session.load();
        for item in items {
            self.rows.push(Row { item, handle: None, adding: None, error: None, meter: Meter::default() });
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
                self.rows.push(Row { item, handle: None, adding: None, error: None, meter: Meter::default() });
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

    /// Note how much each torrent has transferred, for the speeds. Called before drawing.
    fn measure(&mut self, now: Instant) {
        for row in &mut self.rows {
            let Some(s) = row.handle.as_ref().map(TorrentHandle::stats) else { continue };
            match s.state {
                State::Downloading | State::Seeding => row.meter.record(now, s.downloaded, s.uploaded),
                // stopped means stopped, at once
                _ => row.meter = Meter::default(),
            }
        }
    }

    fn paint(&self, text: String, style: Style) -> String {
        if self.color {
            style.force_styling(true).apply_to(text).to_string()
        } else {
            text
        }
    }

    /// The screen, as exactly `height` lines (more only if that is under 11) no wider than `width`.
    pub fn render(&self, width: usize, height: usize) -> Vec<String> {
        let w = width.saturating_sub(1);
        let stats: Vec<Option<TorrentStats>> = self
            .rows
            .iter()
            .map(|r| {
                let mut s = r.handle.as_ref()?.stats();
                (s.download_rate, s.upload_rate) = r.meter.rates();
                Some(s)
            })
            .collect();
        let total = |f: fn(&TorrentStats) -> u64| stats.iter().flatten().map(f).sum::<u64>();
        let strong = Style::new().bold();
        let faint = Style::new().dim();
        let bar_style = Style::new().reverse();
        let rule = self.paint("─".repeat(w), faint.clone());

        let title = format!(" rustorrent {}", env!("CARGO_PKG_VERSION"));
        let speeds = format!("↓ {}   ↑ {} ", fmt_rate(total(|s| s.download_rate)), fmt_rate(total(|s| s.upload_rate)));
        let gap = w.saturating_sub(title.chars().count() + speeds.chars().count()).max(1);
        let mut out = vec![self.paint(cell(&format!("{title}{}{speeds}", " ".repeat(gap)), w), bar_style.clone())];
        out.push(String::new());

        // below the list: a rule, the selected torrent's name and two lines about it, the note, the keys
        let room = height.saturating_sub(4 + 6).max(1);
        let cols = Columns::for_width(width);
        let header = cols.row("  ", &["NAME", "SIZE", "PROGRESS", "DOWN", "UP", "LEFT"]) + "STATUS";
        out.push(self.paint(fit(&header, w), strong.clone()));
        out.push(rule.clone());
        let listed = out.len();
        if self.rows.is_empty() {
            out.push(String::new());
            out.extend(WELCOME.iter().take(room.saturating_sub(1).max(1)).map(|l| fit(&format!("  {l}"), w)));
        }
        let first = self.selected.saturating_sub(room - 1);
        for (i, row) in self.rows.iter().enumerate().skip(first).take(room) {
            let s = stats[i].as_ref();
            let chosen = i == self.selected;
            let mark = if chosen { "► " } else { "  " };
            let cells = match s {
                Some(s) => [
                    fmt_bytes(s.bytes_total),
                    progress(s, cols.bar),
                    speed(s.download_rate),
                    speed(s.upload_rate),
                    time_left(s),
                ],
                None => ["-", "-", "-", "-", "-"].map(String::from),
            };
            let [size, done, down, up, left] = &cells;
            let text = cols.row(mark, &[&row.item.name, size, done, down, up, left]);
            let (word, color) = status(row, s);
            out.push(if chosen {
                self.paint(cell(&format!("{text}{word}"), w), bar_style.clone())
            } else if text.chars().count() + word.len() <= w {
                format!("{text}{}", self.paint(word.to_string(), color))
            } else {
                fit(&format!("{text}{word}"), w)
            });
        }
        out.resize(listed + room, String::new());

        out.push(rule);
        let mut about = [String::new(), String::new(), String::new()];
        if let Some(row) = self.rows.get(self.selected) {
            about[0] = row.item.name.clone();
            match stats.get(self.selected).and_then(Option::as_ref) {
                Some(s) => {
                    let tracker = s.tracker.as_ref().and_then(|t| t.error.as_ref());
                    let trouble = s.error.as_ref().or(tracker).map_or(String::new(), |e| format!("   {}", clean(e)));
                    about[1] = format!(
                        "Peers {}   Downloaded {} of {}   Ratio {:.2}{trouble}",
                        s.peers,
                        fmt_bytes(s.bytes_done),
                        fmt_bytes(s.bytes_total),
                        s.share_ratio
                    );
                    about[2] = format!("Folder {}", row.item.dir.display());
                }
                None => match &row.error {
                    Some(e) => {
                        about[1] = e.clone();
                        about[2] = "Press p to try again, or d to remove it.".into();
                    }
                    None => about[1] = "Getting the torrent's details from other peers...".into(),
                },
            }
        } else {
            about[2] = format!("Saving to {}", self.dir.display());
        }
        let [name, first_line, second_line] = about;
        out.push(self.paint(fit(&format!(" {name}"), w), strong.clone()));
        out.push(fit(&format!(" {first_line}"), w));
        out.push(self.paint(fit(&format!(" {second_line}"), w), faint));

        let name = self.rows.get(self.selected).map_or("", |r| r.item.name.as_str());
        out.push(match &self.mode {
            Mode::List => self.paint(fit(&format!(" {}", self.note), w), Style::new().yellow()),
            // the end of a long link is what shows that it arrived whole
            Mode::Typing(text) => {
                let skip = text.chars().count().saturating_sub(width.saturating_sub(24));
                let shown = text.chars().skip(skip).collect::<String>();
                self.paint(fit(&format!(" Add (Esc cancels): {shown}_"), w), strong)
            }
            Mode::ConfirmRemove => {
                let ask = format!(" Remove {name}?  [y] keep files   [f] delete files too   [other] cancel");
                self.paint(fit(&ask, w), Style::new().red().bold())
            }
        });
        out.push(self.paint(cell(KEYS, w), bar_style));
        out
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
        // write over what was there and then erase the rest of the line: clearing first would flicker
        let _ = writeln!(out, "{l}\x1b[K");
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
        client.measure(Instant::now());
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
