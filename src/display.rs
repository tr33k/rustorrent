//! Everything the live display and the JSON stream are made of, as pure functions of plain data.
//!
//! Nothing here touches a terminal: each function returns text, so the layout can be unit-tested and
//! `main` only decides when to print it.

use crate::insight::{Insight, Level};
use crate::spark::{self, History};
use rustorrent::engine::{PeerInfo, State, TorrentStats};
use rustorrent::picker::{Availability, PieceState};

// ---------------------------------------------------------------- styling

#[derive(Debug, Clone, Copy)]
pub struct Style {
    pub color: bool,
}

impl Style {
    pub fn paint(&self, code: &str, s: &str) -> String {
        if self.color && !s.is_empty() {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    pub fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }
    pub fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }
    fn level(&self, l: Level) -> String {
        match l {
            Level::Good => self.paint("32", "✓"),
            Level::Info => self.paint("36", "·"),
            Level::Warn => self.paint("33", "!"),
            Level::Bad => self.paint("31", "✗"),
        }
    }
}

/// Cut `s` to at most `width` characters, ending in `…` when something was dropped.
pub fn fit(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut t: String = s.chars().take(width - 1).collect();
    t.push('…');
    t
}

/// `s` cut or padded with spaces to exactly `width` characters.
pub fn cell(s: &str, width: usize) -> String {
    let t = fit(s, width);
    let pad = width - t.chars().count();
    format!("{t}{}", " ".repeat(pad))
}

// ---------------------------------------------------------------- terminal capability

/// Does this environment understand ANSI escape codes well enough for the dashboard?
/// Unix terminals do unless `TERM=dumb`. On Windows only the terminals known to (Windows Terminal, ConEmu, VS Code,
/// anything that sets `TERM`) are trusted, because a legacy console would print the codes as garbage; `--dash` overrides.
pub fn ansi_ok(windows: bool, env: &dyn Fn(&str) -> Option<String>) -> bool {
    let term = env("TERM");
    if term.as_deref() == Some("dumb") {
        return false;
    }
    if !windows {
        return true;
    }
    term.is_some()
        || env("WT_SESSION").is_some()
        || env("ANSICON").is_some()
        || env("TERM_PROGRAM").is_some()
        || env("ConEmuANSI").as_deref() == Some("ON")
}

/// Which display to use. `auto` is the dashboard on a capable terminal and the plain output otherwise.
pub fn resolve_ui(
    want: crate::cli::Ui,
    stdout_is_tty: bool,
    windows: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> crate::cli::Ui {
    use crate::cli::Ui;
    match want {
        Ui::Auto if stdout_is_tty && ansi_ok(windows, env) => Ui::Dash,
        Ui::Auto => Ui::Plain,
        other => other,
    }
}

/// Colour only on the dashboard, and not if switched off by `--no-color` or the `NO_COLOR` convention
/// (any non-empty value).
pub fn use_color(ui: crate::cli::Ui, no_color_flag: bool, env: &dyn Fn(&str) -> Option<String>) -> bool {
    ui == crate::cli::Ui::Dash && !no_color_flag && env("NO_COLOR").is_none_or(|v| v.is_empty())
}

// ---------------------------------------------------------------- peers

/// Four columns, one character each:
/// 1. `D` we are downloading from it (it unchoked us), `d` we want data but it chokes us, `-` nothing wanted
/// 2. `U` we are uploading to it, `u` it wants data but we choke it, `-` nothing wanted
/// 3. `S` it is snubbed (unchoked us but delivers nothing)
/// 4. `I` it connected to us, `O` we connected to it
/// 5. `P` the connection is uTP
/// 6. `E` the traffic is encrypted
pub fn peer_flags(p: &PeerInfo) -> String {
    let down = match (p.we_interested, p.they_choke) {
        (true, false) => 'D',
        (true, true) => 'd',
        _ => '-',
    };
    let up = match (p.they_interested, p.we_choke) {
        (true, false) => 'U',
        (true, true) => 'u',
        _ => '-',
    };
    let transport = if p.utp { 'P' } else { '-' };
    let secrecy = if p.encrypted { 'E' } else { '-' };
    [down, up, if p.snubbed { 'S' } else { '-' }, if p.incoming { 'I' } else { 'O' }, transport, secrecy]
        .iter()
        .collect()
}

pub const FLAG_LEGEND: &str =
    "flags: D downloading  d choked by it  U uploading  u we choke it  S snubbed  I incoming  O outgoing  P uTP  E encrypted";

/// Busiest first: by download speed, then upload speed, then address (so the order is stable).
pub fn sort_peers(peers: &[PeerInfo]) -> Vec<&PeerInfo> {
    let mut v: Vec<&PeerInfo> = peers.iter().collect();
    v.sort_by(|a, b| {
        b.download_rate
            .cmp(&a.download_rate)
            .then(b.upload_rate.cmp(&a.upload_rate))
            .then(a.addr.map(|x| x.to_string()).cmp(&b.addr.map(|x| x.to_string())))
            .then(a.id.cmp(&b.id))
    });
    v
}

// ---------------------------------------------------------------- piece map

/// The torrent drawn in `rows` lines of `width` cells; each cell stands for a run of pieces.
/// `█` all there, `▓` at least half, `▒` some, `░` none yet but being fetched, `·` nothing,
/// `-` not wanted.
pub fn piece_map(states: &[PieceState], width: usize, rows: usize) -> Vec<String> {
    let n = states.len();
    if n == 0 || width == 0 || rows == 0 {
        return Vec::new();
    }
    let cells = n.min(width * rows);
    let (mut have, mut pending, mut total) = (vec![0usize; cells], vec![0usize; cells], vec![0usize; cells]);
    for (i, s) in states.iter().enumerate() {
        let c = i * cells / n;
        if *s == PieceState::Skipped {
            continue; // a cell shows how far along its wanted pieces are
        }
        total[c] += 1;
        match s {
            PieceState::Have => have[c] += 1,
            PieceState::Pending => pending[c] += 1,
            PieceState::Missing | PieceState::Skipped => {}
        }
    }
    let glyphs: Vec<char> = (0..cells)
        .map(|c| {
            if total[c] == 0 {
                '-'
            } else if have[c] == total[c] {
                '█'
            } else if have[c] * 2 >= total[c] {
                '▓'
            } else if have[c] > 0 {
                '▒'
            } else if pending[c] > 0 {
                '░'
            } else {
                '·'
            }
        })
        .collect();
    glyphs.chunks(width).map(|r| r.iter().collect()).collect()
}

// ---------------------------------------------------------------- JSON lines

/// Builds one JSON object, key by key. Numbers that are not finite become `null`.
#[derive(Default)]
pub struct Json {
    body: String,
}

pub fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

impl Json {
    pub fn new() -> Self {
        Json::default()
    }
    fn key(&mut self, k: &str) -> &mut Self {
        if !self.body.is_empty() {
            self.body.push(',');
        }
        self.body.push_str(&json_str(k));
        self.body.push(':');
        self
    }
    pub fn s(&mut self, k: &str, v: &str) -> &mut Self {
        self.key(k);
        self.body.push_str(&json_str(v));
        self
    }
    pub fn u(&mut self, k: &str, v: u64) -> &mut Self {
        self.key(k);
        self.body.push_str(&v.to_string());
        self
    }
    pub fn f(&mut self, k: &str, v: f64) -> &mut Self {
        self.key(k);
        if v.is_finite() {
            let t = format!("{v:.4}");
            self.body.push_str(t.trim_end_matches('0').trim_end_matches('.'));
        } else {
            self.body.push_str("null");
        }
        self
    }
    pub fn b(&mut self, k: &str, v: bool) -> &mut Self {
        self.key(k);
        self.body.push_str(if v { "true" } else { "false" });
        self
    }
    pub fn opt_s(&mut self, k: &str, v: Option<&str>) -> &mut Self {
        match v {
            Some(v) => self.s(k, v),
            None => self.raw(k, "null"),
        }
    }
    pub fn opt_u(&mut self, k: &str, v: Option<u64>) -> &mut Self {
        match v {
            Some(v) => self.u(k, v),
            None => self.raw(k, "null"),
        }
    }
    /// A value that is already JSON (a nested object or array).
    pub fn raw(&mut self, k: &str, v: &str) -> &mut Self {
        self.key(k);
        self.body.push_str(v);
        self
    }
    pub fn done(&self) -> String {
        format!("{{{}}}", self.body)
    }
}

pub fn state_name(s: State) -> &'static str {
    match s {
        State::Checking => "checking",
        State::Downloading => "downloading",
        State::Seeding => "seeding",
        State::Paused => "paused",
        State::Finished => "finished",
        State::Error => "error",
    }
}

fn level_name(l: Level) -> &'static str {
    match l {
        Level::Good => "good",
        Level::Info => "info",
        Level::Warn => "warn",
        Level::Bad => "bad",
    }
}

/// One `stats` record: a snapshot of a torrent, meant to be one line of a stream.
pub fn json_stats(
    t_secs: f64,
    s: &TorrentStats,
    a: &Availability,
    eta_secs: Option<u64>,
    insights: &[Insight],
) -> String {
    let notes: Vec<String> =
        insights.iter().map(|i| Json::new().s("level", level_name(i.level)).s("text", &i.text).done()).collect();
    Json::new()
        .f("t", t_secs)
        .s("event", "stats")
        .s("name", &s.name)
        .s("state", state_name(s.state))
        .u("pieces_have", s.pieces_have as u64)
        .u("pieces_total", s.pieces_total as u64)
        .u("bytes_done", s.bytes_done)
        .u("bytes_total", s.bytes_total)
        .u("torrent_size", s.torrent_size)
        .u("downloaded", s.downloaded)
        .u("uploaded", s.uploaded)
        .u("download_rate", s.download_rate)
        .u("upload_rate", s.upload_rate)
        .u("peers", s.peers as u64)
        .u("peers_unchoked", s.peers_unchoked as u64)
        .u("peers_snubbed", s.peers_snubbed as u64)
        .f("share_ratio", s.share_ratio)
        .f("copies", a.copies)
        .u("unavailable_pieces", a.unavailable as u64)
        .b("endgame", s.endgame)
        .u("wasted", s.wasted)
        .opt_u("eta_secs", eta_secs)
        .raw("insights", &format!("[{}]", notes.join(",")))
        .done()
}

pub fn json_peer(t_secs: f64, torrent: &str, p: &PeerInfo) -> String {
    Json::new()
        .f("t", t_secs)
        .s("event", "peer")
        .s("torrent", torrent)
        .opt_s("addr", p.addr.map(|a| a.to_string()).as_deref())
        .opt_s("client", p.client.as_deref())
        .s("flags", &peer_flags(p))
        .s("transport", if p.utp { "utp" } else { "tcp" })
        .b("encrypted", p.encrypted)
        .u("download_rate", p.download_rate)
        .u("upload_rate", p.upload_rate)
        .u("downloaded", p.downloaded)
        .u("uploaded", p.uploaded)
        .f("progress", p.progress)
        .u("in_flight", p.requests_in_flight as u64)
        .done()
}

// ---------------------------------------------------------------- the dashboard

pub struct View<'a> {
    pub version: &'a str,
    pub stats: &'a TorrentStats,
    pub peers: &'a [PeerInfo],
    /// Counts up as the screen is redrawn: what makes the seeders jump.
    pub frame: u64,
    pub states: &'a [PieceState],
    pub avail: Availability,
    pub down_hist: &'a History,
    pub up_hist: &'a History,
    pub avg_down: u64,
    pub peak_down: u64,
    /// Smoothed download speed the ETA is computed from.
    pub eta_rate: u64,
    pub insights: &'a [Insight],
    pub dht_nodes: Option<usize>,
    /// Which torrent this is, 1-based, of how many.
    pub index: usize,
    pub count: usize,
    /// Peer rows to show (0 hides the table) and whether to draw the piece map.
    pub peer_rows: usize,
    pub map_rows: usize,
    pub limits: (Option<u64>, Option<u64>),
}

fn limit_note(l: Option<u64>) -> String {
    l.map_or(String::new(), |l| format!(" (cap {})", crate::cli::fmt_rate(l)))
}

/// `text` broken at spaces into lines of at most `width` characters; a longer word is cut.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(l) if l.chars().count() + 1 + word.chars().count() <= width => {
                l.push(' ');
                l.push_str(word);
            }
            _ => lines.push(fit(word, width)),
        }
    }
    lines
}

/// The flag legend on as few lines as hold it, breaking only between entries.
fn legend(width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for entry in FLAG_LEGEND.split("  ") {
        match lines.last_mut() {
            Some(l) if l.chars().count() + 2 + entry.chars().count() <= width => {
                l.push_str("  ");
                l.push_str(entry);
            }
            _ => lines.push(fit(entry, width)),
        }
    }
    lines
}

/// The swarm as dots: `●` a seeder we are connected to, which hops between the two lines, `○` any other
/// connected peer, `·` one the tracker knows of and we are not connected to.
fn swarm(v: &View<'_>, width: usize, st: &Style) -> Vec<String> {
    let seeders = v.peers.iter().filter(|p| p.progress >= 1.0).count();
    let known =
        v.stats.tracker.as_ref().map_or(0, |t| t.seeders.unwrap_or(0) as usize + t.leechers.unwrap_or(0) as usize);
    // the tracker counts us as well
    let others = known.saturating_sub(v.peers.len() + 1);
    let total = v.peers.len() + others;
    if total == 0 {
        return Vec::new();
    }
    let per_line = width / 2;
    // two bands at most; what does not fit is counted at the end
    let shown = total.min(per_line * 2 - 4);
    let mut out = Vec::new();
    for start in (0..shown).step_by(per_line) {
        let (mut air, mut ground) = (String::new(), String::new());
        for i in start..shown.min(start + per_line) {
            let (up, dot) = if i < seeders {
                // every other one is in the air, so that they ripple
                ((v.frame + i as u64).is_multiple_of(2), st.paint("32", "●"))
            } else if i < v.peers.len() {
                (false, "○".to_string())
            } else {
                (false, st.dim("·"))
            };
            air.push_str(if up { &dot } else { " " });
            ground.push_str(if up { " " } else { &dot });
            air.push(' ');
            ground.push(' ');
        }
        out.push(air);
        out.push(ground);
    }
    if total > shown {
        if let Some(last) = out.last_mut() {
            last.push_str(&st.dim(&format!("+{}", total - shown)));
        }
    }
    out.push(st.dim(&fit("● seeder  ○ peer  · not connected", width)));
    out
}

/// A section heading drawn as a ruled line.
fn rule(title: &str, width: usize) -> String {
    let t = if title.is_empty() { String::new() } else { format!("── {title} ") };
    let pad = width.saturating_sub(t.chars().count());
    fit(&format!("{t}{}", "─".repeat(pad)), width)
}

/// The status block, one `String` per line, each at most `width - 1` characters wide once colour codes
/// are ignored: a title, the progress, a table of figures, then the piece map, the peers and the messages.
pub fn dashboard(v: &View<'_>, width: usize, st: &Style) -> Vec<String> {
    // wider than this and the columns drift too far apart to read
    let width = (width.clamp(40, 400) - 1).min(110);
    let s = v.stats;
    let mut out = Vec::new();
    let more = if v.count > 1 { format!("  [{}/{}]", v.index, v.count) } else { String::new() };
    let size = if s.bytes_total == s.torrent_size {
        crate::cli::fmt_bytes(s.bytes_total)
    } else {
        format!("{} chosen of {}", crate::cli::fmt_bytes(s.bytes_total), crate::cli::fmt_bytes(s.torrent_size))
    };
    let head = format!("rustorrent {}  ·  {}  ·  {size}{more}", v.version, s.name);
    out.push(st.bold(&fit(&head, width)));
    out.push(st.dim(&rule("", width)));

    let (label, code) = match s.state {
        State::Checking => ("CHECKING", "35"),
        State::Downloading => ("DOWNLOADING", "32"),
        State::Seeding => ("SEEDING", "36"),
        State::Paused => ("PAUSED", "33"),
        State::Finished => ("FINISHED", "34"),
        State::Error => ("ERROR", "31"),
    };
    let pct = if s.bytes_total == 0 { 100.0 } else { s.bytes_done as f64 * 100.0 / s.bytes_total as f64 };
    let barw = width.saturating_sub(60).clamp(10, 40);
    let eta = if s.state == State::Downloading {
        format!("  ETA {}", crate::cli::fmt_eta(s.bytes_total.saturating_sub(s.bytes_done), v.eta_rate))
    } else {
        String::new()
    };
    let tail = format!(
        "{} {pct:5.1}%  {} of {}{eta}",
        // the unfilled part is drawn too, so that an almost empty bar can still be seen
        spark::bar(s.bytes_done, s.bytes_total, barw).replace(' ', "░"),
        crate::cli::fmt_bytes(s.bytes_done),
        crate::cli::fmt_bytes(s.bytes_total),
    );
    out.push(format!("{} {}", st.paint(code, &cell(label, 11)), fit(&tail, width - 12)));
    out.push(String::new());

    let row = |name: &str, value: String| fit(&format!("{}{value}", cell(name, 12)), width);
    let spw = width.saturating_sub(80).clamp(8, 16);
    let top = v.down_hist.max().max(v.up_hist.max());
    out.push(row(
        "Download",
        format!(
            "{:>12}  {}  avg {} · peak {}{}",
            crate::cli::fmt_rate(s.download_rate),
            spark::sparkline(v.down_hist.samples(), spw, top),
            crate::cli::fmt_rate(v.avg_down),
            crate::cli::fmt_rate(v.peak_down),
            limit_note(v.limits.0),
        ),
    ));
    out.push(row(
        "Upload",
        format!(
            "{:>12}  {}  sent {} · ratio {:.2}{}",
            crate::cli::fmt_rate(s.upload_rate),
            spark::sparkline(v.up_hist.samples(), spw, top),
            crate::cli::fmt_bytes(s.uploaded),
            s.share_ratio,
            limit_note(v.limits.1),
        ),
    ));
    let mut pieces = format!("{} of {}", s.pieces_have, s.pieces_total);
    if s.endgame || s.wasted > 0 {
        let endgame = if s.endgame { "  ·  endgame" } else { "" };
        pieces.push_str(&format!("{endgame}  ·  {} fetched twice", crate::cli::fmt_bytes(s.wasted)));
    }
    out.push(row("Pieces", pieces));
    // "nobody has it" only means something while we still need pieces
    let unavailable =
        if s.state == State::Downloading { format!(", {} unavailable", v.avail.unavailable) } else { String::new() };
    out.push(row(
        "Copies",
        format!("{:.2} in the swarm (min {}, max {}{unavailable})", v.avail.copies, v.avail.min, v.avail.max),
    ));
    out.push(row(
        "Peers",
        format!(
            "{} connected  ·  we unchoke {}  ·  {} snubbed  ·  via PEX {}, DHT {}",
            s.peers, s.peers_unchoked, s.peers_snubbed, s.peers_from_pex, s.dht_peers
        ),
    ));
    let tracker = match &s.tracker {
        None => "none yet".to_string(),
        Some(t) if t.error.is_some() => "FAILED".to_string(),
        Some(t) => format!(
            "ok, {} seeders, {} leechers",
            t.seeders.map_or("?".into(), |x| x.to_string()),
            t.leechers.map_or("?".into(), |x| x.to_string())
        ),
    };
    let dht = v.dht_nodes.map_or("off".to_string(), |n| format!("{n} nodes"));
    out.push(row("Tracker", format!("{tracker}  ·  DHT {dht}")));

    if v.map_rows > 0 && !v.states.is_empty() {
        out.push(st.dim(&rule("Piece map", width)));
        out.extend(piece_map(v.states, width, v.map_rows));
    }
    let dots = swarm(v, width, st);
    if !dots.is_empty() {
        out.push(st.dim(&rule("Swarm", width)));
        out.extend(dots);
    }
    if v.peer_rows > 0 && !v.peers.is_empty() {
        let shown = v.peers.len().min(v.peer_rows);
        let title = if shown < v.peers.len() {
            format!("Peers ({shown} of {} shown)", v.peers.len())
        } else {
            "Peers".to_string()
        };
        out.push(st.dim(&rule(&title, width)));
        let wide = width >= 80;
        let client = |c: &str| if wide { format!("{} ", cell(c, 18)) } else { String::new() };
        let line = |addr: &str, name: &str, flags: &str, down: &str, up: &str, have: &str, req: &str| {
            fit(&format!("{} {}{flags:<6} {down:>12} {up:>12} {have:>5} {req:>4}", cell(addr, 22), client(name)), width)
        };
        out.push(st.dim(&line("ADDRESS", "CLIENT", "FLAGS", "DOWN", "UP", "HAVE", "REQ")));
        for p in sort_peers(v.peers).into_iter().take(v.peer_rows) {
            out.push(line(
                &p.addr.map_or("?".to_string(), |a| a.to_string()),
                p.client.as_deref().unwrap_or("?"),
                &peer_flags(p),
                &crate::cli::fmt_rate(p.download_rate),
                &crate::cli::fmt_rate(p.upload_rate),
                &format!("{:.0}%", p.progress * 100.0),
                &p.requests_in_flight.to_string(),
            ));
        }
        out.extend(legend(width).iter().map(|l| st.dim(l)));
    }
    // only problems: remarks on how things are going would be noise here
    let problems: Vec<&Insight> = v.insights.iter().filter(|i| matches!(i.level, Level::Warn | Level::Bad)).collect();
    if !problems.is_empty() {
        out.push(st.dim(&rule("Messages", width)));
        for i in problems.into_iter().take(3) {
            for (n, l) in wrap(&i.text, width.saturating_sub(2)).iter().take(3).enumerate() {
                let mark = if n == 0 { st.level(i.level) } else { " ".to_string() };
                out.push(format!("{mark} {l}"));
            }
        }
    }
    out
}

/// The bytes that replace the previous frame (`prev` lines tall) with `lines`, leaving the cursor under the
/// new frame. Lines are cleared to their end, and a shorter frame blanks what the taller one left behind.
pub fn repaint(prev: usize, lines: &[String]) -> String {
    let mut s = String::new();
    if prev > 0 {
        s.push_str(&format!("\x1b[{prev}A"));
    }
    for l in lines {
        s.push('\r');
        s.push_str(l);
        s.push_str("\x1b[K\n");
    }
    if lines.len() < prev {
        for _ in lines.len()..prev {
            s.push_str("\x1b[K\n");
        }
        s.push_str(&format!("\x1b[{}A", prev - lines.len()));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustorrent::engine::TrackerStatus;
    use std::time::Duration;

    fn peer() -> PeerInfo {
        PeerInfo {
            id: 1,
            addr: Some("10.0.0.1:6881".parse().unwrap()),
            peer_id: [0; 20],
            client: Some("qBittorrent 4.6.2".into()),
            incoming: false,
            utp: false,
            encrypted: false,
            connected_for: Duration::from_secs(5),
            downloaded: 0,
            uploaded: 0,
            download_rate: 0,
            upload_rate: 0,
            we_choke: true,
            they_choke: true,
            we_interested: false,
            they_interested: false,
            snubbed: false,
            pieces: 0,
            progress: 0.0,
            requests_in_flight: 0,
            requests_queued: 0,
            download_limit: None,
            upload_limit: None,
        }
    }

    #[test]
    fn the_display_choice_follows_the_terminal_and_the_environment() {
        use crate::cli::Ui;
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        };
        let none = env(&[]);
        let wt = env(&[("WT_SESSION", "x")]);
        let dumb = env(&[("TERM", "dumb")]);
        let xterm = env(&[("TERM", "xterm-256color")]);
        assert!(ansi_ok(false, &none), "a unix terminal is assumed capable");
        assert!(!ansi_ok(false, &dumb));
        assert!(!ansi_ok(true, &none), "a bare windows console is not trusted");
        assert!(ansi_ok(true, &wt) && ansi_ok(true, &xterm));
        assert!(!ansi_ok(true, &env(&[("WT_SESSION", "x"), ("TERM", "dumb")])), "dumb wins");
        assert_eq!(resolve_ui(Ui::Auto, true, false, &none), Ui::Dash);
        assert_eq!(resolve_ui(Ui::Auto, false, false, &none), Ui::Plain, "piped output gets plain text");
        assert_eq!(resolve_ui(Ui::Auto, true, true, &none), Ui::Plain);
        assert_eq!(resolve_ui(Ui::Auto, true, false, &dumb), Ui::Plain);
        assert_eq!(resolve_ui(Ui::Dash, false, true, &none), Ui::Dash, "an explicit choice is obeyed");
        assert_eq!(resolve_ui(Ui::Json, true, false, &none), Ui::Json);
        assert_eq!(resolve_ui(Ui::Plain, true, false, &none), Ui::Plain);
        assert!(use_color(Ui::Dash, false, &none));
        assert!(!use_color(Ui::Dash, true, &none));
        assert!(!use_color(Ui::Dash, false, &env(&[("NO_COLOR", "1")])));
        assert!(use_color(Ui::Dash, false, &env(&[("NO_COLOR", "")])), "an empty NO_COLOR does not count");
        assert!(!use_color(Ui::Plain, false, &none) && !use_color(Ui::Json, false, &none));
    }

    #[test]
    fn fit_and_cell_cut_pad_and_count_characters_not_bytes() {
        assert_eq!(fit("hello", 5), "hello");
        assert_eq!(fit("hello", 4), "hel…");
        assert_eq!(fit("héllo wörld", 6), "héllo…");
        assert_eq!(fit("x", 0), "");
        assert_eq!(cell("ab", 4), "ab  ");
        assert_eq!(cell("abcdef", 4), "abc…");
        assert_eq!(cell("ünï", 5).chars().count(), 5);
    }

    #[test]
    fn peer_flags_read_like_a_status_word() {
        let mut p = peer();
        assert_eq!(peer_flags(&p), "---O--");
        p.we_interested = true;
        assert_eq!(peer_flags(&p), "d--O--", "we want data, it chokes us");
        p.they_choke = false;
        assert_eq!(peer_flags(&p), "D--O--", "now we are downloading");
        p.they_interested = true;
        assert_eq!(peer_flags(&p), "Du-O--", "it wants data and we choke it");
        p.we_choke = false;
        p.snubbed = true;
        p.incoming = true;
        assert_eq!(peer_flags(&p), "DUSI--");
        let mut q = peer();
        q.they_interested = true;
        q.we_choke = false;
        assert_eq!(peer_flags(&q), "-U-O--", "interest alone is not downloading");
        q.utp = true;
        assert_eq!(peer_flags(&q), "-U-OP-", "the last letter says the connection is uTP");
        let l = json_peer(1.0, "t", &q);
        assert!(l.contains(r#""transport":"utp""#), "{l}");
        q.utp = false;
        assert!(json_peer(1.0, "t", &q).contains(r#""transport":"tcp""#));
    }

    #[test]
    fn peers_sort_busiest_first_with_a_stable_tiebreak() {
        let mut a = peer();
        a.id = 1;
        a.download_rate = 5;
        let mut b = peer();
        b.id = 2;
        b.download_rate = 50;
        b.addr = Some("10.0.0.2:1".parse().unwrap());
        let mut c = peer();
        c.id = 3;
        c.download_rate = 5;
        c.upload_rate = 9;
        c.addr = Some("10.0.0.3:1".parse().unwrap());
        let v = [a, b, c];
        let ids: Vec<u64> = sort_peers(&v).iter().map(|p| p.id).collect();
        assert_eq!(ids, [2, 3, 1]);
    }

    #[test]
    fn the_piece_map_condenses_runs_of_pieces_into_cells() {
        use PieceState::*;
        // 10 pieces into 5 cells of 2: all / all / none / one pending / half
        let s = [Have, Have, Have, Have, Missing, Missing, Pending, Missing, Have, Missing];
        assert_eq!(piece_map(&s, 5, 1), ["██·░▓"]);
        // the same, spread over 6 cells in two rows of 3
        assert_eq!(piece_map(&s, 3, 2), ["██·", "░▓·"]);
        // fewer pieces than cells: one cell each, no padding
        assert_eq!(piece_map(&[Have, Missing], 10, 1), ["█·"]);
        // a cell with a third of its pieces is "some"
        let t = [Have, Missing, Missing];
        assert_eq!(piece_map(&t, 1, 1), ["▒"]);
        assert!(piece_map(&[], 5, 1).is_empty() && piece_map(&s, 0, 1).is_empty() && piece_map(&s, 5, 0).is_empty());
        // rows split evenly and every row but the last is full width
        let many = vec![PieceState::Have; 1000];
        let m = piece_map(&many, 20, 3);
        assert_eq!(m.len(), 3);
        assert!(m.iter().all(|r| r.chars().count() == 20 && r.chars().all(|c| c == '█')));
    }

    #[test]
    fn json_is_escaped_and_never_contains_nan() {
        assert_eq!(json_str("a\"b\\c\n\t\u{1}é"), "\"a\\\"b\\\\c\\n\\t\\u0001é\"");
        let j = Json::new()
            .s("k", "v")
            .u("n", 7)
            .f("x", 1.5)
            .f("bad", f64::NAN)
            .f("inf", f64::INFINITY)
            .b("t", true)
            .opt_u("none", None)
            .opt_s("s", Some("q"))
            .raw("a", "[1,2]")
            .done();
        assert_eq!(j, r#"{"k":"v","n":7,"x":1.5,"bad":null,"inf":null,"t":true,"none":null,"s":"q","a":[1,2]}"#);
        assert_eq!(Json::new().done(), "{}");
        assert_eq!(Json::new().f("z", 0.0).f("w", 2.0).f("p", 0.123456).done(), r#"{"z":0,"w":2,"p":0.1235}"#);
    }

    fn stats() -> TorrentStats {
        TorrentStats {
            name: "ubuntu \"24.04\".iso".into(),
            state: State::Downloading,
            pieces_have: 25,
            pieces_total: 100,
            bytes_done: 250,
            bytes_total: 1000,
            torrent_size: 1000,
            downloaded: 250,
            uploaded: 100,
            peers: 2,
            error: None,
            tracker: Some(TrackerStatus {
                url: None,
                error: None,
                seeders: Some(9),
                leechers: Some(3),
                peers_returned: 2,
                announces: 1,
            }),
            dht_peers: 1,
            peers_unchoked: 1,
            peers_snubbed: 0,
            endgame: false,
            wasted: 0,
            peers_from_pex: 1,
            stop_reason: None,
            seeding_time: Duration::ZERO,
            share_ratio: 0.1,
            download_rate: 2048,
            upload_rate: 1024,
        }
    }

    #[test]
    fn stats_records_are_one_line_of_valid_looking_json() {
        let a = Availability { min: 1, max: 3, mean: 2.0, unavailable: 0, copies: 1.25 };
        let line =
            json_stats(12.5, &stats(), &a, Some(90), &[Insight { level: Level::Warn, text: "say \"hi\"".into() }]);
        assert!(!line.contains('\n') && line.starts_with('{') && line.ends_with('}'));
        for needle in [
            r#""event":"stats""#,
            r#""state":"downloading""#,
            r#""name":"ubuntu \"24.04\".iso""#,
            r#""copies":1.25"#,
            r#""eta_secs":90"#,
            r#""insights":[{"level":"warn","text":"say \"hi\""}]"#,
            r#""t":12.5"#,
        ] {
            assert!(line.contains(needle), "{needle} missing from {line}");
        }
        assert!(json_stats(0.0, &stats(), &a, None, &[]).contains(r#""eta_secs":null,"insights":[]"#));
        let mut p = peer();
        p.addr = None;
        p.client = None;
        let l = json_peer(1.0, "x", &p);
        assert!(
            l.contains(r#""addr":null"#) && l.contains(r#""client":null"#) && l.contains(r#""flags":"---O--""#),
            "{l}"
        );
    }

    fn view<'a>(
        s: &'a TorrentStats,
        peers: &'a [PeerInfo],
        h: &'a History,
        states: &'a [PieceState],
        notes: &'a [Insight],
    ) -> View<'a> {
        View {
            version: "0.1.0",
            stats: s,
            peers,
            frame: 0,
            states,
            avail: Availability { min: 1, max: 3, mean: 2.0, unavailable: 0, copies: 2.5 },
            down_hist: h,
            up_hist: h,
            avg_down: 1500,
            peak_down: 4096,
            eta_rate: 2048,
            insights: notes,
            dht_nodes: Some(80),
            index: 1,
            count: 1,
            peer_rows: 5,
            map_rows: 1,
            limits: (Some(1 << 20), None),
        }
    }

    #[test]
    fn the_dashboard_shows_every_section_and_respects_the_width() {
        let s = stats();
        let mut h = History::new(30);
        for x in [0, 1000, 2000, 4000, 2048] {
            h.push(x);
        }
        let mut p1 = peer();
        p1.download_rate = 3000;
        p1.we_interested = true;
        p1.they_choke = false;
        p1.progress = 0.5;
        p1.requests_in_flight = 7;
        let mut p2 = peer();
        p2.id = 2;
        p2.addr = Some("10.0.0.2:6881".parse().unwrap());
        let peers = [p2, p1];
        let states = vec![PieceState::Have; 25].into_iter().chain(vec![PieceState::Missing; 75]).collect::<Vec<_>>();
        let notes = [Insight { level: Level::Warn, text: "something is slow".into() }];
        let text = {
            let v = view(&s, &peers, &h, &states, &notes);
            dashboard(&v, 120, &Style { color: false }).join("\n")
        };
        for needle in [
            "ubuntu \"24.04\".iso",
            "DOWNLOADING",
            "25.0%",
            "25 of 100",
            "Download",
            "2.0 KiB/s",
            "peak 4.0 KiB/s",
            "(cap 1.0 MiB/s)",
            "ETA 1s",
            "2.50 in the swarm",
            "2 connected  ·  we unchoke 1  ·  0 snubbed",
            "via PEX 1, DHT 1",
            "ok, 9 seeders, 3 leechers",
            "DHT 80 nodes",
            "D--O--",
            "7",
            "! something is slow",
            "flags: D downloading",
        ] {
            assert!(text.contains(needle), "{needle:?} missing from\n{text}");
        }
        assert!(!text.contains('\x1b'), "no colour codes without colour");
        // the busiest peer is listed first
        assert!(text.find("10.0.0.1").unwrap() < text.find("10.0.0.2").unwrap());
        for w in [40, 60, 80, 100, 200] {
            let v = view(&s, &peers, &h, &states, &notes);
            for l in dashboard(&v, w, &Style { color: false }) {
                assert!(l.chars().count() < w, "width {w}: {} chars in {l:?}", l.chars().count());
            }
        }
    }

    #[test]
    fn colour_adds_codes_but_not_width_and_peers_can_be_hidden_or_truncated() {
        let s = stats();
        let h = History::new(10);
        let peers: Vec<PeerInfo> = (1..=9)
            .map(|i| PeerInfo { id: i, addr: Some(format!("10.0.0.{i}:1").parse().unwrap()), ..peer() })
            .collect();
        let mut v = view(&s, &peers, &h, &[], &[]);
        v.peer_rows = 3;
        let plain = dashboard(&v, 100, &Style { color: false });
        let colour = dashboard(&v, 100, &Style { color: true });
        assert_eq!(plain.len(), colour.len());
        assert!(colour.iter().any(|l| l.contains("\x1b[32mDOWNLOADING")));
        assert!(plain.join("\n").contains("Peers (3 of 9 shown)"));
        v.peer_rows = 0;
        let none = dashboard(&v, 100, &Style { color: false }).join("\n");
        assert!(!none.contains("10.0.0.1") && !none.contains("flags:"));
        // non-downloading states have no ETA, and an error is labelled
        let mut e = stats();
        e.state = State::Error;
        let d = dashboard(&view(&e, &[], &h, &[], &[]), 100, &Style { color: false }).join("\n");
        assert!(d.contains("ERROR") && !d.contains("ETA") && !d.contains("unavailable"));
        assert!(text_of(&s).contains("0 unavailable"), "a download shows how many pieces nobody has");
    }

    fn text_of(s: &TorrentStats) -> String {
        let h = History::new(10);
        dashboard(&view(s, &[], &h, &[], &[]), 100, &Style { color: false }).join("\n")
    }

    #[test]
    fn the_peer_columns_line_up_under_their_headings() {
        let s = stats();
        let h = History::new(10);
        let mut p = peer();
        p.we_interested = true;
        let peers = [p];
        let lines = dashboard(&view(&s, &peers, &h, &[], &[]), 100, &Style { color: false });
        let at = lines.iter().position(|l| l.starts_with("ADDRESS")).unwrap();
        let col = |l: &str, needle: &str| l[..l.find(needle).unwrap()].chars().count();
        assert_eq!(col(&lines[at], "CLIENT"), col(&lines[at + 1], "qBittorrent"));
        assert_eq!(col(&lines[at], "FLAGS"), col(&lines[at + 1], "d--O--"));
        assert_eq!(lines[at].chars().count(), lines[at + 1].chars().count());
    }

    #[test]
    fn connected_seeders_jump_and_everyone_else_stays_put() {
        let s = stats(); // the tracker knows 9 seeders and 3 leechers
        let h = History::new(10);
        let mut seeder = peer();
        seeder.progress = 1.0;
        let peers = [peer(), seeder];
        let mut v = view(&s, &peers, &h, &[], &[]);
        let plain = Style { color: false };
        let first = swarm(&v, 60, &plain);
        assert_eq!(first[0].trim_end(), "●", "the seeder starts in the air");
        assert_eq!(first[1].trim_end(), "  ○ · · · · · · · · ·", "one other peer, nine not connected");
        v.frame = 1;
        let next = swarm(&v, 60, &plain);
        assert_eq!(next[0].trim_end(), "");
        assert_eq!(next[1].trim_end(), "● ○ · · · · · · · · ·", "and lands");
        // a crowd is counted rather than drawn
        let many: Vec<PeerInfo> = (0..200).map(|_| peer()).collect();
        let v = view(&s, &many, &h, &[], &[]);
        let lines = swarm(&v, 40, &plain);
        assert!(lines.iter().all(|l| l.chars().count() <= 45), "{lines:?}");
        assert!(lines[lines.len() - 2].ends_with("+164"), "{lines:?}");
    }

    #[test]
    fn long_messages_are_wrapped_not_cut() {
        let text = "5488 pieces (96.4%) are held by no connected peer, so this cannot finish until someone else joins";
        let lines = wrap(text, 30);
        assert!(lines.iter().all(|l| l.chars().count() <= 30), "{lines:?}");
        assert_eq!(lines.join(" "), text);
        assert_eq!(wrap("abcdefgh", 4), ["abc…"]);
    }

    #[test]
    fn repaint_rewinds_overwrites_and_blanks_leftovers() {
        let a = ["one".to_string(), "two".to_string()];
        assert_eq!(repaint(0, &a), "\rone\x1b[K\n\rtwo\x1b[K\n");
        assert!(repaint(2, &a).starts_with("\x1b[2A\rone"), "a second frame starts by moving back up");
        let shorter = repaint(4, &a);
        assert!(shorter.starts_with("\x1b[4A"));
        assert_eq!(shorter.matches("\x1b[K\n").count(), 4, "two lines of text plus two blanked");
        assert!(shorter.ends_with("\x1b[2A"), "the cursor ends under the new frame: {shorter:?}");
        assert_eq!(repaint(2, &["x".to_string(), "y".to_string(), "z".to_string()]).matches('\n').count(), 3);
    }
}
