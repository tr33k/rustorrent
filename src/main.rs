//! `rustorrent`: the command-line client. Argument parsing is in `cli`, what is drawn is in `display`,
//! the diagnoses are in `insight`, runtime commands are in `command`, `create` and `info` are in `tools`;
//! everything else is the library's
//! [`Engine`](rustorrent::engine::Engine) driven from here.

mod cli;
mod command;
mod display;
mod insight;
mod spark;
mod stop;
mod tools;

use cli::{Command, Options, Ui};
use command::{Cmd, SeedRule, Target};
use display::{Json, Style};
use rustorrent::dht::DhtConfig;
use rustorrent::engine::{
    AddOptions, Engine, EngineConfig, EngineError, PortMapping, State, TorrentHandle, TorrentStats,
};
use rustorrent::ipfilter::IpFilter;
use rustorrent::metainfo::Metainfo;
use rustorrent::peer::PeerConfig;
use rustorrent::picker::Priority;
use rustorrent::storage::Layout;
use rustorrent::upnp::UpnpConfig;
use spark::{Ewma, History};
use std::cell::Cell;
use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::unbounded_channel;

/// Write to stdout, ignoring failures: a closed pipe (`rustorrent x | head`) must not kill a download.
fn emit(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(s.as_bytes());
    let _ = o.flush();
}
fn eline(s: &str) {
    let _ = writeln!(std::io::stderr(), "{s}");
}

/// Where the standing options live: `$RUSTORRENT_HOME`, or `.rustorrent` in the home folder.
fn home() -> Option<PathBuf> {
    let set = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    set("RUSTORRENT_HOME").or_else(|| set("HOME").or_else(|| set("USERPROFILE")).map(|h| h.join(".rustorrent")))
}

fn main() -> ExitCode {
    let terminals = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut given: Vec<String> = std::env::args().skip(1).collect();
    match given.first().map(String::as_str) {
        Some("create") => return tools::create_command(&given[1..]),
        Some("info") => return tools::info(&given[1..]),
        _ => {}
    }
    // at a terminal, ~/.rustorrent/config holds the options one would otherwise type every time
    let config = home().map(|h| h.join("config")).filter(|c| terminals && c.is_file());
    if let Some(c) = config.as_ref().and_then(|c| c.to_str()) {
        given.splice(0..0, ["--config".to_string(), c.to_string()]);
    }
    let args = match cli::expand_config(given, |p| std::fs::read_to_string(p)) {
        Ok(a) => a,
        Err(e) => {
            eline(&format!("rustorrent: {e}"));
            return ExitCode::from(2);
        }
    };
    let opts = match cli::parse_args(args) {
        Ok(Command::Help) => {
            emit(&format!("{}\n", cli::HELP));
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            emit(&format!("rustorrent {}\n", env!("CARGO_PKG_VERSION")));
            return ExitCode::SUCCESS;
        }
        Ok(Command::Run(o)) if o.list_files => return list_files(&o.inputs),
        Ok(Command::Run(o)) => *o,
        Err(e) => {
            eline(&format!("rustorrent: {e}\nTry 'rustorrent --help'."));
            return ExitCode::from(2);
        }
    };
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eline(&format!("rustorrent: cannot start the runtime: {e}"));
            return ExitCode::FAILURE;
        }
    };
    if opts.inputs.is_empty() {
        eline("rustorrent: no torrent given\nTry 'rustorrent --help'.");
        return ExitCode::from(2);
    }
    let code = rt.block_on(run(opts));
    // a thread may still be waiting for a line: do not wait for it
    rt.shutdown_background();
    code
}

// ------------------------------------------------------------------ output

/// Everything that is printed goes through here, so each display mode is decided in one place.
struct Out {
    ui: Ui,
    quiet: bool,
    /// stdout is a terminal (so a `\r` status line makes sense).
    live: bool,
    style: Style,
    t0: Instant,
    /// Lines the dashboard currently occupies on screen.
    frame: Cell<usize>,
}

impl Out {
    fn wipe(&self) {
        let n = self.frame.replace(0);
        if n > 0 {
            emit(&format!("\x1b[{n}A\x1b[J"));
        } else if self.live && self.ui == Ui::Plain {
            emit(&format!("\r{:100}\r", ""));
        }
    }
    /// A permanent line of text (not shown in JSON mode, which has its own records).
    fn line(&self, s: &str) {
        if !self.quiet && self.ui != Ui::Json {
            self.wipe();
            emit(&format!("{s}\n"));
        }
    }
    /// A record for the JSON stream.
    fn json(&self, j: &str) {
        if !self.quiet && self.ui == Ui::Json {
            emit(&format!("{j}\n"));
        }
    }
    /// A human line in the text modes, the given record in JSON mode.
    fn event(&self, human: &str, record: impl FnOnce(&mut Json) -> &mut Json) {
        if self.ui == Ui::Json {
            let mut j = Json::new();
            j.f("t", self.t());
            record(&mut j);
            self.json(&j.done());
        } else {
            self.line(human);
        }
    }
    fn err(&self, s: &str) {
        if self.ui != Ui::Json {
            self.wipe();
        }
        eline(&format!("rustorrent: {s}"));
    }
    fn t(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }
}

// ------------------------------------------------------------------ per-torrent state

struct Track {
    h: TorrentHandle,
    announced: bool,
    stop_said: bool,
    added: Instant,
    down: History,
    up: History,
    eta: Ewma,
    peak_down: u64,
    max_peers: usize,
    /// `bytes_done` and when it last grew, to notice a stall.
    progress: (u64, Instant),
    notes: Vec<insight::Insight>,
    /// Keys of warnings already announced and still true.
    said: HashSet<String>,
}

impl Track {
    fn new(h: TorrentHandle) -> Self {
        Track {
            h,
            announced: false,
            stop_said: false,
            added: Instant::now(),
            down: History::new(60),
            up: History::new(60),
            eta: Ewma::new(0.2),
            peak_down: 0,
            max_peers: 0,
            progress: (0, Instant::now()),
            notes: Vec::new(),
            said: HashSet::new(),
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn tightest(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

/// The speed an ETA should be computed from: the smoothed one, but only while data is actually arriving.
/// A smoothed rate decays slowly after a transfer dies, which would show a confident, growing "ETA 58m"
/// for something that is not moving at all.
fn eta_rate(current: u64, smoothed: f64) -> u64 {
    if current == 0 {
        0
    } else {
        smoothed.max(0.0) as u64
    }
}

fn eta_secs(s: &TorrentStats, rate: u64) -> Option<u64> {
    (s.state == State::Downloading && rate > 0 && s.bytes_total > s.bytes_done)
        .then(|| (s.bytes_total - s.bytes_done).div_ceil(rate))
}

/// Restart the stall clock when the download advances, and while there is nobody to download from: "no progress
/// for 30s with 18 peers" must mean 30 s with peers, not 30 s since the torrent was added.
fn note_progress(progress: &mut (u64, Instant), bytes_done: u64, peers: usize, now: Instant) {
    if bytes_done > progress.0 || peers == 0 {
        *progress = (bytes_done, now);
    }
}

fn level_word(l: insight::Level) -> &'static str {
    match l {
        insight::Level::Good => "ok",
        insight::Level::Info => "info",
        insight::Level::Warn => "warn",
        insight::Level::Bad => "bad",
    }
}

async fn add_input(engine: &Engine, dir: &Path, input: &str, how: AddOptions) -> Result<TorrentHandle, EngineError> {
    if cli::is_magnet(input) {
        engine.add_magnet_with(input, dir, how).await
    } else {
        let bytes = tokio::fs::read(input).await?;
        engine.add_torrent_with(&bytes, dir, how).await
    }
}

fn add_options(o: &Options) -> AddOptions {
    AddOptions {
        only_files: o.only_files.clone(),
        skip_files: o.skip_files.clone(),
        first_files: o.first_files.clone(),
        sequential: o.sequential,
    }
}

/// The numbered list of `--list-files` and the `files` command.
fn file_line(n: usize, size: u64, path: &Path, note: &str) -> String {
    format!("{n:>4}  {:>10}  {}{note}", cli::fmt_bytes(size), path.display())
}

/// `--list-files`: read each `.torrent`, print its files, fetch nothing.
fn list_files(inputs: &[String]) -> ExitCode {
    let mut code = ExitCode::SUCCESS;
    for input in inputs {
        let listed = std::fs::read(input).map_err(|e| e.to_string()).and_then(|bytes| {
            let meta = Metainfo::parse(&bytes).map_err(|e| e.to_string())?;
            emit(&format!("{}\n", meta.name));
            for (i, f) in Layout::from_metainfo(&meta).files.iter().enumerate() {
                emit(&format!("{}\n", file_line(i + 1, f.length, &f.path, "")));
            }
            Ok(())
        });
        if let Err(e) = listed {
            let hint = if cli::is_magnet(input) { " (--list-files needs a .torrent file)" } else { "" };
            eline(&format!("rustorrent: {input}: {e}{hint}"));
            code = ExitCode::FAILURE;
        }
    }
    code
}

/// Waits for a slow future while telling the user we are not stuck.
async fn add_with_heartbeat<F: std::future::Future<Output = Result<TorrentHandle, EngineError>>>(
    out: &Out,
    fut: F,
) -> Result<TorrentHandle, EngineError> {
    tokio::pin!(fut);
    let t0 = Instant::now();
    loop {
        tokio::select! {
            r = &mut fut => return r,
            _ = tokio::time::sleep(Duration::from_secs(10)) => out.line(&format!("  still looking for metadata ({}s)...", t0.elapsed().as_secs())),
        }
    }
}

/// Everything `run` carries between ticks.
struct App {
    engine: Engine,
    out: Out,
    opts: Options,
    tracks: Vec<Track>,
    /// The torrent drawn in the dashboard; `None` = the one with the most left to do.
    focus: Option<usize>,
    peer_rows: usize,
    map_rows: usize,
    /// Keep running after everything is complete (`--seed`, a rule, or `seed on` typed in).
    keep_seeding: bool,
    /// How many times the dashboard has been drawn.
    frame: Cell<u64>,
    pending_adds: usize,
    failed: bool,
    quit: bool,
    /// The signal that told us to stop, if one did.
    interrupted: Option<stop::Stop>,
    width: usize,
}

impl App {
    fn focus_index(&self, stats: &[TorrentStats]) -> usize {
        if let Some(i) = self.focus.filter(|i| *i < self.tracks.len()) {
            return i;
        }
        stats
            .iter()
            .enumerate()
            .filter(|(_, s)| s.state != State::Error)
            .max_by_key(|(_, s)| s.bytes_total - s.bytes_done)
            .map_or(0, |(i, _)| i)
    }

    fn register(&mut self, h: TorrentHandle) {
        let s = h.stats();
        self.out.event(
            &format!("added {} ({}, {} pieces)", s.name, cli::fmt_bytes(s.bytes_total), s.pieces_total),
            |j| {
                j.s("event", "added")
                    .s("name", &s.name)
                    .s("info_hash", &hex(&h.info_hash()))
                    .u("bytes", s.bytes_total)
                    .u("pieces", s.pieces_total as u64)
            },
        );
        for p in &self.opts.peers {
            h.add_peer(*p);
        }
        self.tracks.push(Track::new(h));
    }

    /// The torrent the dashboard shows (the one typed commands about "this torrent" act on).
    fn on_screen(&self) -> Result<(TorrentHandle, String), String> {
        let stats: Vec<_> = self.tracks.iter().map(|t| t.h.stats()).collect();
        let i = self.focus_index(&stats);
        match self.tracks.get(i) {
            Some(t) => Ok((t.h.clone(), stats[i].name.clone())),
            None => Err("there is no torrent yet".into()),
        }
    }

    fn policy_summary(&self) -> String {
        match self.tracks.first() {
            None => String::new(),
            Some(t) => {
                let p = t.h.seed_policy();
                let mut v = Vec::new();
                if let Some(r) = p.ratio {
                    v.push(format!("ratio {r}"));
                }
                if let Some(t) = p.time {
                    v.push(format!("time {}", cli::fmt_duration(t)));
                }
                if let Some(t) = p.idle {
                    v.push(format!("idle {}", cli::fmt_duration(t)));
                }
                if v.is_empty() {
                    "no stop rule".into()
                } else {
                    v.join(", ")
                }
            }
        }
    }

    /// Carry out one typed command; the reply is a line of text (or a JSON record).
    fn command(
        &mut self,
        cmd: Cmd,
        add_tx: &tokio::sync::mpsc::UnboundedSender<(String, Result<TorrentHandle, String>)>,
    ) {
        let rate = |r: Option<u64>| r.map_or("unlimited".to_string(), cli::fmt_rate);
        let pick = |tracks: &[Track], t: Target| -> Result<Vec<usize>, String> {
            match t {
                Target::All => Ok((0..tracks.len()).collect()),
                Target::One(n) if n <= tracks.len() => Ok(vec![n - 1]),
                Target::One(n) => Err(format!("there is no torrent {n} (1..{})", tracks.len())),
            }
        };
        let reply: Result<String, String> = match cmd {
            Cmd::Help => {
                // several lines: print as they are
                self.out.line(command::HELP);
                self.out.json(&Json::new().f("t", self.out.t()).s("event", "command").s("name", "help").done());
                return;
            }
            Cmd::Quit => {
                self.quit = true;
                Ok("quitting".into())
            }
            Cmd::Status => {
                let stats: Vec<_> = self.tracks.iter().map(|t| t.h.stats()).collect();
                for (i, (t, s)) in self.tracks.iter().zip(&stats).enumerate() {
                    self.out.line(&format!(
                        "[{}] {}",
                        i + 1,
                        render(s, 1, self.keep_seeding, eta_rate(s.download_rate, t.eta.get()))
                    ));
                    if self.out.ui == Ui::Json {
                        let rate = eta_rate(s.download_rate, t.eta.get());
                        self.out.json(&display::json_stats(
                            self.out.t(),
                            s,
                            &t.h.availability(),
                            eta_secs(s, rate),
                            &t.notes,
                        ));
                    }
                }
                return;
            }
            Cmd::Pause(t) => pick(&self.tracks, t).map(|ix| {
                ix.iter().for_each(|&i| self.tracks[i].h.pause());
                format!("paused {} torrent(s)", ix.len())
            }),
            Cmd::Resume(t) => pick(&self.tracks, t).map(|ix| {
                for &i in &ix {
                    self.tracks[i].h.resume();
                    self.tracks[i].stop_said = false;
                    self.tracks[i].announced = false;
                }
                format!("resumed {} torrent(s)", ix.len())
            }),
            Cmd::Down(r) => {
                self.engine.set_download_limit(r);
                Ok(format!("download limit: {}", rate(r)))
            }
            Cmd::Up(r) => {
                self.engine.set_upload_limit(r);
                Ok(format!("upload limit: {}", rate(r)))
            }
            Cmd::PeerDown(r) => {
                self.tracks.iter().for_each(|t| t.h.set_peer_download_limit(r));
                Ok(format!("per-peer download limit: {}", rate(r)))
            }
            Cmd::PeerUp(r) => {
                self.tracks.iter().for_each(|t| t.h.set_peer_upload_limit(r));
                Ok(format!("per-peer upload limit: {}", rate(r)))
            }
            Cmd::Add(input) => {
                let (engine, dir, tx) = (self.engine.clone(), self.opts.output.clone(), add_tx.clone());
                self.pending_adds += 1;
                let what = input.clone();
                // the file lists belong to the torrent they were given with, not to later ones
                let how = AddOptions { sequential: self.opts.sequential, ..AddOptions::default() };
                tokio::spawn(async move {
                    let r = add_input(&engine, &dir, &input, how).await.map_err(|e| e.to_string());
                    let _ = tx.send((input, r));
                });
                Ok(format!("adding {what} ..."))
            }
            Cmd::Peer(addr) => {
                let stats: Vec<_> = self.tracks.iter().map(|t| t.h.stats()).collect();
                let i = self.focus_index(&stats);
                match self.tracks.get(i) {
                    Some(t) => {
                        t.h.add_peer(addr);
                        Ok(format!("connecting to {addr} for {}", stats[i].name))
                    }
                    None => Err("no torrent to add the peer to".into()),
                }
            }
            Cmd::Files => self.on_screen().map(|(h, _)| {
                let files = h.files();
                let mut text = String::new();
                for (i, f) in files.iter().enumerate() {
                    let pct = (f.done * 100).checked_div(f.size).unwrap_or(100);
                    let level = match f.priority {
                        Priority::Skip => "skip",
                        Priority::Normal => "normal",
                        Priority::High => "high",
                    };
                    text.push_str(&file_line(i + 1, f.size, &f.path, &format!("  [{level}, {pct}%]")));
                    text.push('\n');
                }
                if h.sequential() {
                    text.push_str("pieces are fetched in order");
                }
                text.trim_end().to_string()
            }),
            Cmd::Priority(files, level) => self.on_screen().and_then(|(h, name)| {
                let mut all: Vec<Priority> = h.files().iter().map(|f| f.priority).collect();
                for &i in &files {
                    let n = all.len();
                    *all.get_mut(i).ok_or_else(|| format!("there is no file {} (1..{n})", i + 1))? = level;
                }
                h.set_file_priorities(&all).map_err(|e| e.to_string())?;
                let wanted = all.iter().filter(|&&p| p != Priority::Skip).count();
                Ok(format!("{name}: {wanted} of {} files wanted", all.len()))
            }),
            Cmd::Sequential(on) => self.on_screen().map(|(h, name)| {
                h.set_sequential(on);
                format!("{name}: fetching {}", if on { "in order" } else { "rarest first" })
            }),
            Cmd::View(n) if n <= self.tracks.len() => {
                self.focus = Some(n - 1);
                Ok(format!("showing torrent {n}"))
            }
            Cmd::View(n) => Err(format!("there is no torrent {n} (1..{})", self.tracks.len())),
            Cmd::Peers(n) => {
                self.peer_rows = n;
                Ok(if n == 0 { "peer table hidden".into() } else { format!("peer table: {n} rows") })
            }
            Cmd::Map(n) => {
                self.map_rows = n;
                Ok(if n == 0 { "piece map hidden".into() } else { format!("piece map: {n} rows") })
            }
            Cmd::Seed(rule) => {
                for t in &self.tracks {
                    let mut p = t.h.seed_policy();
                    match &rule {
                        SeedRule::Ratio(r) => p.ratio = *r,
                        SeedRule::Time(d) => p.time = *d,
                        SeedRule::Idle(d) => p.idle = *d,
                        SeedRule::Off => p = rustorrent::seeding::SeedPolicy::NONE,
                        SeedRule::On => {}
                    }
                    t.h.set_seed_policy(p);
                }
                if rule == SeedRule::On {
                    self.keep_seeding = true;
                } else {
                    self.keep_seeding = self.opts.seed || self.tracks.iter().any(|t| !t.h.seed_policy().is_none());
                }
                Ok(format!(
                    "seeding: {}{}",
                    self.policy_summary(),
                    if self.keep_seeding { ", keeps seeding after completion" } else { ", exits when done" }
                ))
            }
        };
        match reply {
            Ok(m) => {
                self.out.line(&format!("> {m}"));
                self.out.json(
                    &Json::new().f("t", self.out.t()).s("event", "command").b("ok", true).s("message", &m).done(),
                );
            }
            Err(m) => {
                self.out.line(&format!("> {m}"));
                self.out.json(
                    &Json::new().f("t", self.out.t()).s("event", "command").b("ok", false).s("message", &m).done(),
                );
            }
        }
    }

    /// Once a second: histories, diagnoses, JSON records.
    fn sample(&mut self, stats: &[TorrentStats], emit_peers: bool) {
        let listening = self.engine.listen_addr().is_some();
        let dht_nodes = self.engine.dht().map(|d| d.node_count() + self.engine.dht6().map_or(0, |d| d.node_count()));
        let (eng_down, eng_up) = (self.engine.download_limit(), self.engine.upload_limit());
        for (t, s) in self.tracks.iter_mut().zip(stats) {
            t.down.push(s.download_rate);
            t.up.push(s.upload_rate);
            t.peak_down = t.peak_down.max(s.download_rate);
            t.max_peers = t.max_peers.max(s.peers);
            t.eta.push(s.download_rate as f64);
            note_progress(&mut t.progress, s.bytes_done, s.peers, Instant::now());
            let peers = t.h.peers();
            let avail = t.h.availability();
            let obs = insight::Observation {
                stats: s,
                peers: &peers,
                availability: avail,
                elapsed: t.added.elapsed(),
                stalled_for: if s.state == State::Downloading { t.progress.1.elapsed() } else { Duration::ZERO },
                down_cap: tightest(eng_down, t.h.download_limit()),
                up_cap: tightest(eng_up, t.h.upload_limit()),
                listening,
                dht_nodes,
            };
            t.notes = insight::diagnose(&obs);

            // announce a warning once, when it appears (the dashboard shows them continuously instead)
            let now: HashSet<String> =
                t.notes.iter().filter(|i| i.level >= insight::Level::Warn).map(insight::Insight::key).collect();
            for i in t.notes.iter().filter(|i| i.level >= insight::Level::Warn) {
                if t.said.insert(i.key()) && self.out.ui != Ui::Dash {
                    self.out.event(&format!("note [{}] {}: {}", level_word(i.level), s.name, i.text), |j| {
                        j.s("event", "note").s("torrent", &s.name).s("level", level_word(i.level)).s("text", &i.text)
                    });
                }
            }
            t.said.retain(|k| now.contains(k));

            if self.out.ui == Ui::Json {
                let rate = eta_rate(s.download_rate, t.eta.get());
                self.out.json(&display::json_stats(self.out.t(), s, &avail, eta_secs(s, rate), &t.notes));
                if emit_peers {
                    for p in &peers {
                        self.out.json(&display::json_peer(self.out.t(), &s.name, p));
                    }
                }
            }
        }
    }

    /// The live display, redrawn in place (dashboard) or as one rewritten line (plain on a terminal).
    fn draw(&self, stats: &[TorrentStats], last_plain: &mut Instant) {
        if self.out.quiet || self.out.ui == Ui::Json || self.tracks.is_empty() {
            return;
        }
        let fi = self.focus_index(stats);
        let (t, s) = (&self.tracks[fi], &stats[fi]);
        match self.out.ui {
            Ui::Dash => {
                let peers = t.h.peers();
                let states = if self.map_rows > 0 { t.h.piece_states() } else { Vec::new() };
                let secs = t.added.elapsed().as_secs_f64().max(1.0);
                let view = display::View {
                    version: env!("CARGO_PKG_VERSION"),
                    stats: s,
                    peers: &peers,
                    frame: self.frame.replace(self.frame.get() + 1),
                    states: &states,
                    avail: t.h.availability(),
                    down_hist: &t.down,
                    up_hist: &t.up,
                    avg_down: (s.downloaded as f64 / secs) as u64,
                    peak_down: t.peak_down,
                    eta_rate: eta_rate(s.download_rate, t.eta.get()),
                    insights: &t.notes,
                    dht_nodes: self
                        .engine
                        .dht()
                        .map(|d| d.node_count() + self.engine.dht6().map_or(0, |d| d.node_count())),
                    index: fi + 1,
                    count: self.tracks.len(),
                    peer_rows: self.peer_rows,
                    map_rows: self.map_rows,
                    limits: (
                        tightest(self.engine.download_limit(), t.h.download_limit()),
                        tightest(self.engine.upload_limit(), t.h.upload_limit()),
                    ),
                };
                let lines = display::dashboard(&view, self.width, &self.out.style);
                emit(&display::repaint(self.out.frame.get(), &lines));
                self.out.frame.set(lines.len());
            }
            _ => {
                let all_done = stats.iter().all(|s| matches!(s.state, State::Seeding | State::Finished | State::Error));
                let text =
                    render(s, self.tracks.len(), self.keep_seeding && all_done, eta_rate(s.download_rate, t.eta.get()));
                if self.out.live {
                    emit(&format!("\r{text:<100}"));
                } else if last_plain.elapsed() >= Duration::from_secs(5) {
                    *last_plain = Instant::now();
                    emit(&format!("{text}\n"));
                }
            }
        }
    }

    /// Per-torrent announcements that happen once: failures, completion, a policy stop.
    fn announce(&mut self, stats: &[TorrentStats], started: Instant) {
        for (t, s) in self.tracks.iter_mut().zip(stats) {
            if s.state == State::Error && !t.announced {
                t.announced = true;
                self.failed = true;
                self.out.err(&format!("{}: {}", s.name, s.error.as_deref().unwrap_or("unknown error")));
                self.out.json(
                    &Json::new()
                        .f("t", self.out.t())
                        .s("event", "error")
                        .s("name", &s.name)
                        .s("message", s.error.as_deref().unwrap_or("unknown error"))
                        .done(),
                );
            } else if matches!(s.state, State::Seeding | State::Finished) && !t.announced {
                t.announced = true;
                self.out.event(
                    &format!(
                        "finished {} ({} downloaded in {})",
                        s.name,
                        cli::fmt_bytes(s.downloaded),
                        cli::fmt_duration(started.elapsed())
                    ),
                    |j| {
                        j.s("event", "finished")
                            .s("name", &s.name)
                            .u("downloaded", s.downloaded)
                            .f("elapsed", started.elapsed().as_secs_f64())
                    },
                );
            }
            if s.state == State::Finished && !t.stop_said {
                t.stop_said = true;
                let why = s.stop_reason.map_or_else(|| "stopped".to_string(), |r| r.to_string());
                self.out.event(
                    &format!(
                        "stopped seeding {}: {} (ratio {:.2}, uploaded {}, seeded {})",
                        s.name,
                        why,
                        s.share_ratio,
                        cli::fmt_bytes(s.uploaded),
                        cli::fmt_duration(s.seeding_time)
                    ),
                    |j| {
                        j.s("event", "stopped")
                            .s("name", &s.name)
                            .s("reason", &why)
                            .f("share_ratio", s.share_ratio)
                            .u("uploaded", s.uploaded)
                            .f("seeding_secs", s.seeding_time.as_secs_f64())
                    },
                );
            }
        }
    }

    /// One closing record per torrent: what happened over the whole run.
    fn summary(&self) {
        for t in &self.tracks {
            let s = t.h.stats();
            // text mode skips a run that moved no data; the stream always ends with a record per torrent
            if s.downloaded == 0 && s.uploaded == 0 && self.out.ui != Ui::Json {
                continue;
            }
            let secs = t.added.elapsed().as_secs_f64().max(0.001);
            let avg = (s.downloaded as f64 / secs) as u64;
            self.out.event(
                &format!(
                    "summary {}: down {} (avg {}, peak {}), up {} (ratio {:.2}), up to {} peers, {}",
                    s.name,
                    cli::fmt_bytes(s.downloaded),
                    cli::fmt_rate(avg),
                    cli::fmt_rate(t.peak_down),
                    cli::fmt_bytes(s.uploaded),
                    s.share_ratio,
                    t.max_peers,
                    cli::fmt_duration(t.added.elapsed())
                ),
                |j| {
                    j.s("event", "summary")
                        .s("name", &s.name)
                        .s("state", display::state_name(s.state))
                        .u("downloaded", s.downloaded)
                        .u("uploaded", s.uploaded)
                        .u("avg_download_rate", avg)
                        .u("peak_download_rate", t.peak_down)
                        .f("share_ratio", s.share_ratio)
                        .u("max_peers", t.max_peers as u64)
                        .u("wasted", s.wasted)
                        .f("elapsed", secs)
                },
            );
        }
    }
}

// ------------------------------------------------------------------ the run

async fn run(o: Options) -> ExitCode {
    let env = |k: &str| std::env::var(k).ok();
    let is_tty = std::io::stdout().is_terminal();
    let ui = display::resolve_ui(o.ui, is_tty, cfg!(windows), &env);
    let out = Out {
        ui,
        quiet: o.quiet,
        live: is_tty,
        style: Style { color: display::use_color(ui, o.no_color, &env) },
        t0: Instant::now(),
        frame: Cell::new(0),
    };
    // Registered before anything slow starts, so Ctrl-C is ours from the first moment (and never kills us mid-write).
    let mut stopper = stop::Stopper::new();
    let width = o.width.or_else(|| env("COLUMNS").and_then(|c| c.trim().parse().ok())).unwrap_or(100);

    let mut tls = rustorrent::tracker::TlsConfig::default();
    for path in &o.ca_certs {
        match tokio::fs::read(path).await {
            Ok(b) => tls.extra_roots.push(b),
            Err(e) => {
                out.err(&format!("cannot read {}: {e}", path.display()));
                return ExitCode::FAILURE;
            }
        }
    }
    let ip_filter = match &o.ip_filter {
        Some(path) => {
            let read = tokio::fs::read_to_string(path).await.map_err(|e| e.to_string());
            match read.and_then(|t| IpFilter::parse(&t).map_err(|n| format!("line {n} is not an address range"))) {
                Ok(f) => Some(std::sync::Arc::new(f)),
                // running unfiltered when a filter was asked for would be the worst answer
                Err(e) => {
                    out.err(&format!("cannot read {}: {e}", path.display()));
                    return ExitCode::FAILURE;
                }
            }
        }
        None => None,
    };
    let mut cfg = EngineConfig {
        ip_filter,
        proxy: o.proxy.clone(),
        tracker_tls: tls,
        listen: o.port.map(|p| SocketAddr::from(([0, 0, 0, 0], p))),
        peer: PeerConfig {
            pex: o.pex,
            peer_download_limit: o.peer_down_limit,
            peer_upload_limit: o.peer_up_limit,
            ..PeerConfig::default()
        },
        dht: o.dht.then(|| {
            let mut d = DhtConfig::default();
            o.tune.apply_dht(&mut d);
            d
        }),
        utp: o.utp,
        encryption: o.encryption,
        web_seeds: o.web_seeds,
        fast_resume: o.resume,
        lsd: o.lsd.then(Default::default),
        ipv6: o.ipv6,
        upnp: o.upnp.then(UpnpConfig::default),
        seed_policy: o.seed_policy(),
        download_limit: o.down_limit,
        upload_limit: o.up_limit,
        ..EngineConfig::default()
    };
    o.tune.apply(&mut cfg);
    let engine = match Engine::start(cfg).await {
        Ok(e) => e,
        Err(e) => {
            // a busy port is the usual reason: say how to get past it
            out.err(&format!(
                "cannot start: {e}{}",
                if o.port.is_some() { " (is the port in use? try --port 0)" } else { "" }
            ));
            return ExitCode::FAILURE;
        }
    };
    if let Some(a) = engine.listen_addr() {
        out.event(&format!("listening on port {}", a.port()), |j| {
            j.s("event", "listening").u("port", u64::from(a.port()))
        });
    }
    if let Err(e) = tokio::fs::create_dir_all(&o.output).await {
        out.err(&format!("cannot create {}: {e}", o.output.display()));
        return ExitCode::FAILURE;
    }

    let mut app = App {
        engine: engine.clone(),
        out,
        peer_rows: o.peer_rows,
        map_rows: o.map_rows,
        keep_seeding: o.keeps_seeding(),
        frame: Cell::new(0),
        opts: o,
        tracks: Vec::new(),
        focus: None,
        pending_adds: 0,
        failed: false,
        quit: false,
        interrupted: None,
        width,
    };
    let inputs = app.opts.inputs.clone();
    for input in &inputs {
        if cli::is_magnet(input) {
            app.out.line("magnet link: looking for the torrent's metadata...");
        }
        let dir = app.opts.output.clone();
        let added = tokio::select! {
            r = add_with_heartbeat(&app.out, add_input(&engine, &dir, input, add_options(&app.opts))) => r,
            sig = stopper.next() => {
                app.interrupted = Some(sig);
                break;
            }
        };
        match added {
            Ok(h) => app.register(h),
            Err(e) => {
                app.out.err(&format!("{input}: {e}"));
                app.failed = true;
            }
        }
    }
    if app.tracks.is_empty() && app.interrupted.is_none() {
        return ExitCode::FAILURE;
    }

    // commands typed (or piped) on standard input; end of input just means no more commands
    let (cmd_tx, mut cmd_rx) = unbounded_channel::<String>();
    if !app.opts.no_input {
        if std::io::stdin().is_terminal() && app.out.ui != Ui::Json && !app.opts.quiet {
            app.out.line("type 'help' for commands");
        }
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                if cmd_tx.send(line).is_err() {
                    break;
                }
            }
        });
    } else {
        drop(cmd_tx);
    }
    let (add_tx, mut add_rx) = unbounded_channel::<(String, Result<TorrentHandle, String>)>();

    let mut mapping = PortMapping::Off;
    if app.opts.upnp && app.opts.port.is_none() {
        app.out.line("--upnp does nothing with --no-listen: there is no port to forward");
    }
    let started = Instant::now();
    let mut last_plain = Instant::now() - Duration::from_secs(60);
    let mut last_redial = Instant::now();
    let mut last_sample = Instant::now() - Duration::from_secs(60);
    let mut last_peers_json = Instant::now() - Duration::from_secs(60);
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    while app.interrupted.is_none() {
        tokio::select! {
            _ = tick.tick() => {}
            sig = stopper.next() => {
                app.interrupted = Some(sig);
                break;
            }
            Some(line) = cmd_rx.recv() => {
                match command::parse(&line) {
                    Ok(Some(c)) => app.command(c, &add_tx),
                    Ok(None) => {}
                    Err(e) => {
                        app.out.line(&format!("> {e}"));
                        app.out.json(&Json::new().f("t", app.out.t()).s("event", "command").b("ok", false).s("message", &e).done());
                    }
                }
                if app.quit {
                    break;
                }
                continue;
            }
            Some((input, res)) = add_rx.recv() => {
                app.pending_adds -= 1;
                match res {
                    Ok(h) => app.register(h),
                    Err(e) => app.out.line(&format!("> cannot add {input}: {e}")),
                }
                continue;
            }
        }
        let stats: Vec<_> = app.tracks.iter().map(|t| t.h.stats()).collect();
        // A --peer that was not up yet (or refused once) is never retried by the engine, so do it here.
        if !app.opts.peers.is_empty() && last_redial.elapsed() >= Duration::from_secs(5) {
            last_redial = Instant::now();
            for (t, s) in app.tracks.iter().zip(&stats) {
                if s.peers == 0 && matches!(s.state, State::Downloading | State::Seeding) {
                    for p in &app.opts.peers {
                        t.h.add_peer(*p);
                    }
                }
            }
        }
        if last_sample.elapsed() >= Duration::from_secs(1) {
            last_sample = Instant::now();
            let peers_now = last_peers_json.elapsed() >= Duration::from_secs(5);
            if peers_now {
                last_peers_json = Instant::now();
            }
            app.sample(&stats, peers_now);
        }
        app.announce(&stats, started);
        let now = engine.port_mapping();
        if now != mapping {
            if let Some((ok, text)) = mapping_note(&now) {
                app.out.event(&format!("upnp: {text}"), |j| j.s("event", "upnp").b("ok", ok).s("message", &text));
            }
            mapping = now;
        }

        let working = stats.iter().filter(|s| !matches!(s.state, State::Error)).count();
        let all_done = stats.iter().all(|s| matches!(s.state, State::Seeding | State::Finished | State::Error));
        let all_stopped = stats.iter().all(|s| matches!(s.state, State::Finished | State::Error));
        if app.pending_adds == 0 && (working == 0 || all_stopped || (all_done && !app.keep_seeding)) {
            break;
        }
        app.draw(&stats, &mut last_plain);
    }
    app.out.wipe();
    if let Some(sig) = app.interrupted {
        app.out.event(
            &format!("interrupted by {}: telling the trackers we are leaving (signal again to quit at once)", sig.name),
            |j| j.s("event", "interrupted").s("signal", sig.name),
        );
    }
    app.summary();
    // Close down and wait (briefly) for each tracker to hear that we are leaving; a second Ctrl-C skips the wait.
    tokio::select! {
        _ = engine.shutdown_graceful(Duration::from_secs(5)) => {}
        _ = stopper.next() => app.out.line("forced exit"),
    }
    if let Some(sig) = app.interrupted {
        ExitCode::from(sig.code) // 128 + the signal number, as shells expect
    } else if app.failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// What to tell the user when port forwarding changes.
fn mapping_note(m: &PortMapping) -> Option<(bool, String)> {
    match m {
        PortMapping::Off | PortMapping::Searching => None,
        PortMapping::Failed(why) => Some((false, format!("ports not forwarded: {why}"))),
        PortMapping::Mapped { external_ip, ports, permanent } => {
            let list: Vec<String> = ports.iter().map(|(p, n)| format!("{} {n}", p.name())).collect();
            let mut text = format!("router forwards {}", list.join(", "));
            if let Some(ip) = external_ip {
                text.push_str(&format!(" from {ip}"));
                // a private or carrier-grade address: there is another router in front of this one
                if let std::net::IpAddr::V4(v4) = ip {
                    let [a, b, ..] = v4.octets();
                    if v4.is_private() || (a == 100 && (64..128).contains(&b)) {
                        text.push_str(" (itself behind another router, so peers may still not get in)");
                    }
                }
            }
            if *permanent {
                text.push_str("; this router only forwards permanently: if rustorrent is killed, remove it by hand");
            }
            Some((true, text))
        }
    }
}

/// The one-line status used when the dashboard is not.
fn render(s: &TorrentStats, torrents: usize, seeding_on: bool, eta_rate: u64) -> String {
    let name = cli::clip(&s.name, 28);
    match s.state {
        State::Checking => format!("{name}  checking existing files..."),
        State::Paused => format!("{name}  paused"),
        State::Finished => format!("{name}  done, ratio {:.2}", s.share_ratio),
        _ if seeding_on => format!(
            "{name}  seeding  up {}  uploaded {}  ratio {:.2}  peers {} ({} unchoked)",
            cli::fmt_rate(s.upload_rate),
            cli::fmt_bytes(s.uploaded),
            s.share_ratio,
            s.peers,
            s.peers_unchoked
        ),
        _ => {
            let pct = if s.bytes_total == 0 { 100.0 } else { s.bytes_done as f64 * 100.0 / s.bytes_total as f64 };
            let more = if torrents > 1 { format!(" +{}", torrents - 1) } else { String::new() };
            format!(
                "{name}{more} {} {pct:5.1}%  down {}  up {}  peers {}  ETA {}",
                cli::bar(s.bytes_done, s.bytes_total, 20),
                cli::fmt_rate(s.download_rate),
                cli::fmt_rate(s.upload_rate),
                s.peers,
                cli::fmt_eta(s.bytes_total - s.bytes_done, eta_rate),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stall_clock_only_runs_while_there_is_someone_to_download_from() {
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let mut p = (0, t0);
        note_progress(&mut p, 0, 0, at(30)); // no peers yet: not a stall
        assert_eq!(p.1, at(30));
        note_progress(&mut p, 0, 18, at(31)); // peers just arrived: one second without progress, not 31
        assert_eq!(p.1, at(30));
        note_progress(&mut p, 0, 18, at(70)); // peers, and still nothing: the clock keeps running
        assert_eq!(p.1, at(30));
        note_progress(&mut p, 5, 18, at(71));
        assert_eq!(p, (5, at(71)));
    }

    #[test]
    fn the_tightest_of_two_limits_wins_and_none_means_no_limit() {
        assert_eq!(tightest(None, None), None);
        assert_eq!(tightest(Some(5), None), Some(5));
        assert_eq!(tightest(None, Some(7)), Some(7));
        assert_eq!(tightest(Some(5), Some(7)), Some(5));
        assert_eq!(tightest(Some(9), Some(2)), Some(2));
    }

    #[test]
    fn a_stalled_transfer_has_no_eta_instead_of_a_growing_one() {
        assert_eq!(eta_rate(0, 5_000_000.0), 0, "nothing arriving now: no estimate");
        assert_eq!(eta_rate(1, 5_000_000.0), 5_000_000, "while data flows, use the smoothed speed");
        assert_eq!(eta_rate(100, -3.0), 0);
        let mut s = TorrentStats {
            name: String::new(),
            state: State::Downloading,
            pieces_have: 0,
            pieces_total: 1,
            bytes_done: 100,
            bytes_total: 1100,
            torrent_size: 1100,
            downloaded: 0,
            uploaded: 0,
            peers: 0,
            error: None,
            tracker: None,
            dht_peers: 0,
            peers_unchoked: 0,
            peers_snubbed: 0,
            endgame: false,
            wasted: 0,
            peers_from_pex: 0,
            stop_reason: None,
            seeding_time: Duration::ZERO,
            share_ratio: 0.0,
            download_rate: 0,
            upload_rate: 0,
        };
        assert_eq!(eta_secs(&s, 0), None);
        assert_eq!(eta_secs(&s, 500), Some(2));
        assert_eq!(eta_secs(&s, 300), Some(4), "rounds up");
        s.state = State::Seeding;
        assert_eq!(eta_secs(&s, 500), None, "only downloads have an ETA");
        s.state = State::Downloading;
        s.bytes_done = s.bytes_total;
        assert_eq!(eta_secs(&s, 500), None, "nothing left");
    }

    #[test]
    fn hex_is_lowercase_and_two_digits_per_byte() {
        assert_eq!(hex(&[0, 1, 0xab, 0xff]), "0001abff");
        assert_eq!(hex(&[]), "");
    }
}
