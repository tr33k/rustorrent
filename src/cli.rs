//! Command-line parsing and text formatting for the `rustorrent` binary.
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

pub const HELP: &str = "\
rustorrent - a BitTorrent client

USAGE:
    rustorrent [OPTIONS] <FILE.torrent | magnet:?...>...
    rustorrent create [OPTIONS] <FILE or FOLDER>      make a .torrent (see 'create --help')
    rustorrent info <FILE.torrent | magnet:?...>...   what is inside, and the magnet link

A download that completes keeps seeding until you press Ctrl-C. Options you always want can go in
~/.rustorrent/config, one per line.

TRANSFER
    -o, --output <DIR>         Where to save downloads (default: current directory)
    -d, --down-limit <N>       Total download speed limit; 0 = unlimited
    -u, --up-limit <N>         Total upload speed limit; 0 = unlimited
        --peer-down-limit <N>  Download speed limit for each single peer; 0 = unlimited
        --peer-up-limit <N>    Upload speed limit for each single peer; 0 = unlimited
                               N is bytes per second, with an optional k, m or g
                               suffix (1024-based): 500k, 2m, 1.5m
    -p, --port <PORT>          Port to accept connections on (default: 6881; 0 = any free port)
        --no-listen            Do not accept incoming connections
        --peer <IP:PORT>       Also connect to this peer (repeatable)
        --ca-cert <FILE>       Also trust this certificate authority (PEM or DER) for https://
                               trackers, e.g. a private tracker's own CA (repeatable).
                               Certificates and host names are always verified.
        --upnp                 Ask the router to forward our ports (UPnP) while running, so
                               peers on the internet can connect to us. Off by default
        --no-dht               Do not use the DHT
        --no-pex               Do not exchange peers with other peers
        --proxy <URL>          socks5://[user:password@]host:port for every connection. Turns off
                               what cannot go through it: incoming peers, uTP, DHT, UDP trackers
        --lsd                  Find peers on your own network by announcing there (BEP 14).
                               Off by default
        --ip-filter <FILE>     Never connect to or accept peers in this blocklist (CIDR, ranges,
                               PeerGuardian or eMule format)
        --no-resume            Check every file at start-up, ignoring what the last run recorded
        --no-ipv6              IPv4 only: no IPv6 listener and no IPv6 DHT (BEP 32)
        --no-web-seeds         Do not download from the web servers a torrent lists
        --no-utp               TCP only: no uTP (BEP 29). By default both are used and the one that
                               connects first wins, so peers behind NAT that only take UDP still work
        --utp-only             uTP only: no TCP at all, neither listening nor dialing
        --encryption <MODE>    off, allow (default), prefer or require. allow accepts both and
                               dials plain, then encrypted if refused; prefer dials encrypted
                               first; require talks to nobody unencrypted. This hides the
                               protocol from simple filtering; it is not real security, and
                               trackers and the DHT stay readable

FILES
        --list-files           Print the numbered files of each .torrent and exit
        --files <LIST>         Download only these files, e.g. 1,3-5
        --skip <LIST>          Download everything except these
        --first <LIST>         Fetch these before the other files
        --sequential           Fetch pieces from the start to the end instead of rarest first, to
                               play or read a file while it arrives. Slower for the swarm, so
                               leave it off unless you need it
                               A piece that two files share is downloaded if either is wanted, so
                               the skipped file's part of it is kept in a .parts file.
                               --files, --skip and --first need a single torrent or magnet link.

SEEDING
        --seed                 Keep seeding after the download completes, until interrupted (default)
        --no-seed              Exit as soon as the download completes
        --seed-ratio <R>       Seed until R times the torrent's size has been uploaded (e.g. 2, 1.5), then stop
        --seed-time <T>        Seed for T after completing, then stop (500ms, 30s, 45m, 12h, 2d, 1h30m)
        --seed-idle <T>        Stop after nothing has been uploaded for T
                               The --seed-* options end the seeding; the first one that is reached stops
                               the torrent. With several torrents the program ends when all have stopped.

OUTPUT
        --ui <MODE>            auto (default), dash, plain or json
                                 dash   live dashboard: speed history, piece map, peer table, diagnosis
                                 plain  one status line, plus events as they happen
                                 json   one JSON object per line on stdout (events and a stats record each second)
                               auto = dash on a terminal that understands it, plain otherwise
        --dash, --plain, --json    Shorthand for --ui
        --no-color             No colours (also honoured: the NO_COLOR environment variable)
        --width <N>            Dashboard width in columns (default: $COLUMNS, else 100)
        --peers <N>            Add a table of this many peers to the dashboard (default 0)
        --map-rows <N>         Rows of the piece map (default 2; 0 hides it)
        --no-input             Do not read commands from standard input
    -q, --quiet                Print only errors

TUNING (defaults in brackets)
        --max-peers <N>        Connections per torrent [100]       --max-connections <N>  Connections in all [500]
        --connect-timeout <T>  Dial timeout [10s]                  --handshake-timeout <T> [10s]
        --peer-retry <T>       Wait before dialing a peer again, longer each time it fails [10s]
        --socket-buffer <N>    Kernel socket buffers, 0 = OS default [1m]
        --recheck-threads <N>  Hashing threads when checking files [4]
        --announce-port <P>    Port told to trackers (behind a port forward)
        --tracker-timeout <T> [15s]  --tracker-min-interval <T> [30s]  --tracker-retry <T> [30s]
        --tracker-max-retry <T> [15m]  --num-want <N> peers asked of a tracker [200]
        --dht-bind <ADDR:PORT> UDP address of the DHT node [0.0.0.0:6881]
        --dht-bootstrap <H:P>  Bootstrap node, repeatable; replaces the built-in list
        --dht-timeout <T> [3s]  --dht-interval <T> lookup period [15m]  --dht-retry <T> [20s]
        --metadata-timeout <T> Magnet metadata deadline [2m]       --metadata-fetchers <N> [16]
        --pipeline <N>         Block requests kept in flight per peer, to start with [32]
        --pipeline-max <N>     ... and at most [512]               --active-pieces <N> [4]
        --request-timeout <T> [30s]  --keepalive <T> [1m]  --idle-timeout <T> [2m]
        --unchoke-slots <N>    Peers we upload to at once [4]      --rechoke-interval <T> [10s]
        --optimistic-rounds <N> Rounds between optimistic unchokes, 0 = never [3]
        --snub-timeout <T> [15s]   --no-endgame   --endgame-pieces <N> [2]   --endgame-copies <N> [3]
        --pex-interval <T> [1m]    --max-hash-failures <N> bans a peer after N bad pieces [3]
        --seed-check-interval <T> How often seeding rules are checked [1s]

CONFIG
        --config <FILE>        Read options from FILE: one 'name' or 'name = value' per line, # comments,
                               the same names as the flags without the dashes. 'torrent = x.torrent' adds
                               an input. Command-line options come after the file and win.
    -h, --help                 Show this help
    -V, --version              Show the version

While running, type commands on standard input; 'help' lists them
(pause, resume, down, up, add, peer, view, seed, status, quit ...).

Several torrents may be given; they share the speed limits.
With --no-seed the program exits once everything is downloaded.
Exit status: 0 success, 1 failure, 2 bad usage. Ctrl-C (or SIGTERM/SIGHUP on Unix) stops
cleanly with status 128+signal, telling trackers we left; a second signal quits at once; progress is kept on disk and a later run resumes from it.";

/// How the run is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ui {
    Auto,
    Dash,
    Plain,
    Json,
}

/// Engine and peer settings given on the command line; `None` leaves the library's default alone.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tuning {
    pub max_peers: Option<usize>,
    pub max_connections: Option<usize>,
    pub connect_timeout: Option<Duration>,
    pub peer_retry: Option<Duration>,
    pub handshake_timeout: Option<Duration>,
    pub socket_buffer: Option<u32>,
    pub recheck_threads: Option<usize>,
    pub announce_port: Option<u16>,
    pub tracker_timeout: Option<Duration>,
    pub tracker_min_interval: Option<Duration>,
    pub tracker_retry: Option<Duration>,
    pub tracker_max_retry: Option<Duration>,
    pub num_want: Option<u32>,
    pub dht_bind: Option<SocketAddr>,
    pub dht_bootstrap: Vec<String>,
    pub dht_timeout: Option<Duration>,
    pub dht_interval: Option<Duration>,
    pub dht_retry: Option<Duration>,
    pub metadata_timeout: Option<Duration>,
    pub metadata_fetchers: Option<usize>,
    pub pipeline: Option<usize>,
    pub pipeline_max: Option<usize>,
    pub active_pieces: Option<usize>,
    pub request_timeout: Option<Duration>,
    pub keepalive: Option<Duration>,
    pub idle_timeout: Option<Duration>,
    pub unchoke_slots: Option<usize>,
    pub rechoke_interval: Option<Duration>,
    pub optimistic_rounds: Option<u64>,
    pub snub_timeout: Option<Duration>,
    pub no_endgame: bool,
    pub endgame_pieces: Option<usize>,
    pub endgame_copies: Option<usize>,
    pub pex_interval: Option<Duration>,
    pub max_hash_failures: Option<u32>,
    pub seed_check_interval: Option<Duration>,
}

impl Tuning {
    /// Lay these settings over `c` (which holds the defaults and the other options).
    pub fn apply(&self, c: &mut rustorrent::engine::EngineConfig) {
        macro_rules! set {
            ($dst:expr, $src:expr) => {
                if let Some(v) = $src {
                    $dst = v;
                }
            };
        }
        set!(c.max_peers_per_torrent, self.max_peers);
        set!(c.max_connections, self.max_connections);
        set!(c.connect_timeout, self.connect_timeout);
        set!(c.peer_retry, self.peer_retry);
        set!(c.socket_buffer, self.socket_buffer);
        set!(c.recheck_threads, self.recheck_threads);
        c.announce_port = self.announce_port.or(c.announce_port);
        set!(c.tracker_timeout, self.tracker_timeout);
        set!(c.tracker_min_interval, self.tracker_min_interval);
        set!(c.tracker_retry, self.tracker_retry);
        set!(c.tracker_max_retry, self.tracker_max_retry);
        set!(c.tracker_num_want, self.num_want);
        set!(c.dht_interval, self.dht_interval);
        set!(c.dht_retry, self.dht_retry);
        set!(c.metadata_timeout, self.metadata_timeout);
        set!(c.metadata_fetchers, self.metadata_fetchers);
        set!(c.seed_check_interval, self.seed_check_interval);
        let p = &mut c.peer;
        set!(p.handshake_timeout, self.handshake_timeout);
        set!(p.pipeline, self.pipeline);
        set!(p.pipeline_max, self.pipeline_max);
        set!(p.active_pieces, self.active_pieces);
        set!(p.request_timeout, self.request_timeout);
        set!(p.keepalive, self.keepalive);
        set!(p.idle_timeout, self.idle_timeout);
        set!(p.unchoke_slots, self.unchoke_slots);
        set!(p.rechoke_interval, self.rechoke_interval);
        set!(p.optimistic_rounds, self.optimistic_rounds);
        set!(p.snub_timeout, self.snub_timeout);
        set!(p.endgame_pieces, self.endgame_pieces);
        set!(p.endgame_copies, self.endgame_copies);
        set!(p.pex_interval, self.pex_interval);
        set!(p.max_hash_failures, self.max_hash_failures);
        if self.no_endgame {
            p.endgame = false;
        }
    }

    pub fn apply_dht(&self, d: &mut rustorrent::dht::DhtConfig) {
        if let Some(b) = self.dht_bind {
            d.bind = b;
        }
        if !self.dht_bootstrap.is_empty() {
            d.bootstrap = self.dht_bootstrap.clone();
        }
        if let Some(t) = self.dht_timeout {
            d.query_timeout = t;
        }
    }

    /// Cross-checks that cannot be made one option at a time.
    fn validate(&self) -> Result<(), String> {
        let d = rustorrent::peer::PeerConfig::default();
        let (p, m) = (self.pipeline.unwrap_or(d.pipeline), self.pipeline_max.unwrap_or(d.pipeline_max));
        if p > m {
            return Err(format!("--pipeline ({p}) cannot be larger than --pipeline-max ({m})"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    pub inputs: Vec<String>,
    pub output: PathBuf,
    pub down_limit: Option<u64>,
    pub up_limit: Option<u64>,
    pub peer_down_limit: Option<u64>,
    pub peer_up_limit: Option<u64>,
    /// `None` = do not listen.
    pub port: Option<u16>,
    pub peers: Vec<SocketAddr>,
    pub ca_certs: Vec<PathBuf>,
    pub dht: bool,
    pub utp: rustorrent::engine::UtpMode,
    pub encryption: rustorrent::mse::Encryption,
    pub upnp: bool,
    pub pex: bool,
    pub resume: bool,
    pub lsd: bool,
    pub proxy: Option<rustorrent::proxy::Proxy>,
    pub ip_filter: Option<std::path::PathBuf>,
    pub ipv6: bool,
    pub web_seeds: bool,
    pub seed: bool,
    pub seed_ratio: Option<f64>,
    pub seed_time: Option<Duration>,
    pub seed_idle: Option<Duration>,
    pub quiet: bool,
    pub ui: Ui,
    pub no_color: bool,
    pub width: Option<usize>,
    pub peer_rows: usize,
    pub map_rows: usize,
    pub no_input: bool,
    /// File numbers, 0-based: `--files`, `--skip`, `--first`.
    pub only_files: Vec<usize>,
    pub skip_files: Vec<usize>,
    pub first_files: Vec<usize>,
    pub sequential: bool,
    /// Print the files of each `.torrent` and exit.
    pub list_files: bool,
    /// `-o` was used, so it is not for us to choose where downloads go.
    pub output_given: bool,
    pub tune: Tuning,
}

impl Options {
    /// The stop-seeding rules these options ask for.
    pub fn seed_policy(&self) -> rustorrent::seeding::SeedPolicy {
        rustorrent::seeding::SeedPolicy { ratio: self.seed_ratio, time: self.seed_time, idle: self.seed_idle }
    }
    /// Keep running after the download: unless `--no-seed` was given without any rule that says when to stop.
    pub fn keeps_seeding(&self) -> bool {
        self.seed || !self.seed_policy().is_none()
    }
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Run(Box<Options>),
    Help,
    Version,
}

/// Parse a speed such as `500k`, `2m`, `1.5m`, `65536`. `0` means unlimited (`None`).
pub fn parse_rate(s: &str) -> Result<Option<u64>, String> {
    let t = s.trim().to_ascii_lowercase();
    let (num, mult) = match t.chars().last() {
        Some('k') => (&t[..t.len() - 1], 1024.0),
        Some('m') => (&t[..t.len() - 1], 1024.0 * 1024.0),
        Some('g') => (&t[..t.len() - 1], 1024.0 * 1024.0 * 1024.0),
        _ => (&t[..], 1.0),
    };
    let v: f64 = num.parse().map_err(|_| format!("invalid speed '{s}' (examples: 500k, 2m, 1.5m)"))?;
    if !v.is_finite() || v < 0.0 {
        return Err(format!("invalid speed '{s}'"));
    }
    let bytes = (v * mult).round();
    if bytes >= u64::MAX as f64 {
        return Err(format!("speed '{s}' is too large"));
    }
    Ok(if bytes == 0.0 { None } else { Some(bytes as u64) })
}

/// Parse a share ratio such as `2` or `1.5`: a finite number above zero.
pub fn parse_ratio(s: &str) -> Result<f64, String> {
    match s.trim().parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => Ok(v),
        _ => Err(format!("invalid ratio '{s}' (a number above 0, e.g. 2 or 1.5)")),
    }
}

/// A whole number of at least `min`, for option `name`.
pub fn count(name: &str, v: &str, min: u64) -> Result<u64, String> {
    match v.trim().parse::<u64>() {
        Ok(n) if n >= min => Ok(n),
        Ok(_) => Err(format!("{name} must be at least {min}, got '{v}'")),
        Err(_) => Err(format!("invalid {name} '{v}' (a whole number)")),
    }
}

/// A duration for option `name` (see [`parse_duration`]).
pub fn dur(name: &str, v: &str) -> Result<Duration, String> {
    parse_duration(v).map_err(|e| format!("{name}: {e}"))
}

/// Parse file numbers as `--list-files` shows them, such as `1,4-6`. Returns them 0-based.
pub fn parse_file_list(s: &str) -> Result<Vec<usize>, String> {
    let bad = || format!("'{s}' is not a list of file numbers (such as 1,3-5)");
    let mut out = Vec::new();
    for part in s.split(',') {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let a: usize = a.trim().parse().map_err(|_| bad())?;
        let b: usize = b.trim().parse().map_err(|_| bad())?;
        // the upper bound keeps a typo like 1-4000000000 from eating memory
        if a == 0 || b < a || b > 1_000_000 {
            return Err(bad());
        }
        out.extend(a - 1..b);
    }
    Ok(out)
}

/// Turn the text of a config file into the arguments it stands for. One setting per line: `name`,
/// `name = value` or `name=value`, `#` starts a comment, a value may be wrapped in double quotes.
/// `torrent = FILE` adds an input. Names are the flag names without the dashes.
pub fn config_to_args(text: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split_once('#').map_or(raw, |(a, _)| a).trim();
        if line.is_empty() {
            continue;
        }
        let (key, val) = match line.split_once('=') {
            Some((k, v)) => (k.trim(), Some(v.trim().trim_matches('"'))),
            None => (line, None),
        };
        let key = key.trim_start_matches('-');
        if key.is_empty() || key.contains(char::is_whitespace) {
            return Err(format!("config line {}: '{}' is not a setting name", n + 1, line));
        }
        if matches!(key, "config" | "help" | "version" | "h" | "V") {
            return Err(format!("config line {}: '{key}' cannot be set in a config file", n + 1));
        }
        if key == "torrent" {
            match val {
                Some(v) if !v.is_empty() => out.push(v.to_string()),
                _ => return Err(format!("config line {}: 'torrent' needs a value", n + 1)),
            }
            continue;
        }
        out.push(if key.len() == 1 { format!("-{key}") } else { format!("--{key}") });
        if let Some(v) = val {
            out.push(v.to_string());
        }
    }
    Ok(out)
}

/// Replace every `--config FILE` in `args` by the arguments of that file, placed first so that anything
/// given on the command line comes later and wins.
pub fn expand_config(args: Vec<String>, read: impl Fn(&str) -> std::io::Result<String>) -> Result<Vec<String>, String> {
    let (mut from_files, mut rest) = (Vec::new(), Vec::new());
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let path = if a == "--config" {
            Some(it.next().ok_or("--config needs a file name")?)
        } else {
            a.strip_prefix("--config=").map(String::from)
        };
        match path {
            Some(p) => {
                let text = read(&p).map_err(|e| format!("cannot read config {p}: {e}"))?;
                from_files.extend(config_to_args(&text).map_err(|e| format!("{p}: {e}"))?);
            }
            None => rest.push(a),
        }
    }
    from_files.extend(rest);
    Ok(from_files)
}

/// Parse a time such as `250ms`, `90` (seconds), `45m`, `12h`, `2d`, `1.5h`, `1h30m`. Must be above zero.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let bad = || format!("invalid time '{s}' (examples: 30s, 45m, 12h, 2d, 1h30m)");
    let t = s.trim().to_ascii_lowercase();
    if t.is_empty() {
        return Err(bad());
    }
    let mut total = 0.0f64;
    let mut rest = t.as_str();
    let mut parts = 0;
    while !rest.is_empty() {
        let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        let (num, tail) = rest.split_at(end);
        let v: f64 = num.parse().map_err(|_| bad())?;
        let (unit, after) = match tail.chars().next() {
            None => (1.0, ""), // a bare number is seconds, but only on its own
            Some('m') if tail.starts_with("ms") => (0.001, &tail[2..]),
            Some('s') => (1.0, &tail[1..]),
            Some('m') => (60.0, &tail[1..]),
            Some('h') => (3600.0, &tail[1..]),
            Some('d') => (86_400.0, &tail[1..]),
            Some(_) => return Err(bad()),
        };
        if tail.is_empty() && parts > 0 {
            return Err(bad());
        }
        total += v * unit;
        parts += 1;
        rest = after;
    }
    if !total.is_finite() || total <= 0.0 || total >= 1e10 {
        return Err(bad());
    }
    Ok(Duration::from_secs_f64(total))
}

pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Command, String> {
    let mut o = Options {
        inputs: Vec::new(),
        output: PathBuf::from("."),
        down_limit: None,
        up_limit: None,
        peer_down_limit: None,
        peer_up_limit: None,
        port: Some(6881),
        peers: Vec::new(),
        ca_certs: Vec::new(),
        dht: true,
        utp: rustorrent::engine::UtpMode::Auto,
        encryption: rustorrent::mse::Encryption::Allow,
        upnp: false,
        pex: true,
        resume: true,
        lsd: false,
        proxy: None,
        ip_filter: None,
        ipv6: true,
        web_seeds: true,
        seed: true,
        seed_ratio: None,
        seed_time: None,
        seed_idle: None,
        quiet: false,
        ui: Ui::Auto,
        no_color: false,
        width: None,
        peer_rows: 0,
        map_rows: 2,
        no_input: false,
        only_files: Vec::new(),
        skip_files: Vec::new(),
        first_files: Vec::new(),
        sequential: false,
        list_files: false,
        output_given: false,
        tune: Tuning::default(),
    };
    let mut it = args.into_iter();
    let mut only_inputs = false;
    while let Some(a) = it.next() {
        if only_inputs || !a.starts_with('-') || a == "-" {
            o.inputs.push(a);
            continue;
        }
        // --name=value form
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (a.clone(), None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match inline.clone() {
                Some(v) => Ok(v),
                None => it.next().ok_or_else(|| format!("{name} needs a value")),
            }
        };
        match flag.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--" => only_inputs = true,
            "-o" | "--output" => {
                o.output = PathBuf::from(value("--output")?);
                o.output_given = true;
            }
            "-d" | "--down-limit" => o.down_limit = parse_rate(&value("--down-limit")?)?,
            "-u" | "--up-limit" => o.up_limit = parse_rate(&value("--up-limit")?)?,
            "--peer-down-limit" => o.peer_down_limit = parse_rate(&value("--peer-down-limit")?)?,
            "--peer-up-limit" => o.peer_up_limit = parse_rate(&value("--peer-up-limit")?)?,
            "-p" | "--port" => {
                let v = value("--port")?;
                o.port = Some(v.parse().map_err(|_| format!("invalid port '{v}'"))?);
            }
            "--no-listen" => o.port = None,
            "--peer" => {
                let v = value("--peer")?;
                o.peers.push(v.parse().map_err(|_| format!("invalid peer address '{v}' (expected IP:PORT)"))?);
            }
            "--ca-cert" => o.ca_certs.push(PathBuf::from(value("--ca-cert")?)),
            "--no-dht" => o.dht = false,
            "--no-utp" => o.utp = rustorrent::engine::UtpMode::Off,
            "--utp-only" => o.utp = rustorrent::engine::UtpMode::Only,
            "--encryption" => {
                use rustorrent::mse::Encryption;
                let v = value("--encryption")?;
                o.encryption = match v.as_str() {
                    "off" => Encryption::Off,
                    "allow" => Encryption::Allow,
                    "prefer" => Encryption::Prefer,
                    "require" => Encryption::Require,
                    _ => return Err(format!("invalid --encryption '{v}' (off, allow, prefer or require)")),
                };
            }
            "--no-pex" => o.pex = false,
            "--proxy" => o.proxy = Some(value("--proxy")?.parse().map_err(|e| format!("invalid --proxy: {e}"))?),
            "--lsd" => o.lsd = true,
            "--ip-filter" => o.ip_filter = Some(value("--ip-filter")?.into()),
            "--no-resume" => o.resume = false,
            "--no-ipv6" => o.ipv6 = false,
            "--no-web-seeds" => o.web_seeds = false,
            "--upnp" => o.upnp = true,
            "--seed" => o.seed = true,
            "--no-seed" => o.seed = false,
            "--seed-ratio" => o.seed_ratio = Some(parse_ratio(&value("--seed-ratio")?)?),
            "--seed-time" => o.seed_time = Some(parse_duration(&value("--seed-time")?)?),
            "--seed-idle" => o.seed_idle = Some(parse_duration(&value("--seed-idle")?)?),
            "-q" | "--quiet" => o.quiet = true,
            "--ui" => {
                let v = value("--ui")?;
                o.ui = match v.as_str() {
                    "auto" => Ui::Auto,
                    "dash" | "dashboard" => Ui::Dash,
                    "plain" => Ui::Plain,
                    "json" => Ui::Json,
                    _ => return Err(format!("invalid --ui '{v}' (auto, dash, plain or json)")),
                };
            }
            "--dash" => o.ui = Ui::Dash,
            "--plain" => o.ui = Ui::Plain,
            "--json" => o.ui = Ui::Json,
            "--no-color" | "--no-colour" => o.no_color = true,
            "--width" => o.width = Some(count("--width", &value("--width")?, 40)? as usize),
            "--peers" => o.peer_rows = count("--peers", &value("--peers")?, 0)? as usize,
            "--map-rows" => o.map_rows = count("--map-rows", &value("--map-rows")?, 0)? as usize,
            "--no-input" => o.no_input = true,
            "--files" => o.only_files.extend(parse_file_list(&value("--files")?)?),
            "--skip" => o.skip_files.extend(parse_file_list(&value("--skip")?)?),
            "--first" => o.first_files.extend(parse_file_list(&value("--first")?)?),
            "--sequential" => o.sequential = true,
            "--list-files" => o.list_files = true,
            "--max-peers" => o.tune.max_peers = Some(count("--max-peers", &value("--max-peers")?, 1)? as usize),
            "--max-connections" => {
                o.tune.max_connections = Some(count("--max-connections", &value("--max-connections")?, 1)? as usize)
            }
            "--connect-timeout" => {
                o.tune.connect_timeout = Some(dur("--connect-timeout", &value("--connect-timeout")?)?)
            }
            "--peer-retry" => o.tune.peer_retry = Some(dur("--peer-retry", &value("--peer-retry")?)?),
            "--handshake-timeout" => {
                o.tune.handshake_timeout = Some(dur("--handshake-timeout", &value("--handshake-timeout")?)?)
            }
            "--socket-buffer" => {
                let v = value("--socket-buffer")?;
                let n = parse_rate(&v)?.unwrap_or(0);
                o.tune.socket_buffer =
                    Some(u32::try_from(n).map_err(|_| format!("--socket-buffer '{v}' is too large (max 4g-1)"))?);
            }
            "--recheck-threads" => {
                o.tune.recheck_threads = Some(count("--recheck-threads", &value("--recheck-threads")?, 1)? as usize)
            }
            "--announce-port" => {
                let v = count("--announce-port", &value("--announce-port")?, 1)?;
                o.tune.announce_port =
                    Some(u16::try_from(v).map_err(|_| format!("--announce-port {v} is not a port"))?);
            }
            "--tracker-timeout" => {
                o.tune.tracker_timeout = Some(dur("--tracker-timeout", &value("--tracker-timeout")?)?)
            }
            "--tracker-min-interval" => {
                o.tune.tracker_min_interval = Some(dur("--tracker-min-interval", &value("--tracker-min-interval")?)?)
            }
            "--tracker-retry" => o.tune.tracker_retry = Some(dur("--tracker-retry", &value("--tracker-retry")?)?),
            "--tracker-max-retry" => {
                o.tune.tracker_max_retry = Some(dur("--tracker-max-retry", &value("--tracker-max-retry")?)?)
            }
            "--num-want" => {
                o.tune.num_want = Some(count("--num-want", &value("--num-want")?, 1)?.min(u64::from(u32::MAX)) as u32)
            }
            "--dht-bind" => {
                let v = value("--dht-bind")?;
                o.tune.dht_bind = Some(v.parse().map_err(|_| format!("invalid --dht-bind '{v}' (expected IP:PORT)"))?);
            }
            "--dht-bootstrap" => {
                let v = value("--dht-bootstrap")?;
                if !v.contains(':') {
                    return Err(format!("invalid --dht-bootstrap '{v}' (expected HOST:PORT)"));
                }
                o.tune.dht_bootstrap.push(v);
            }
            "--dht-timeout" => o.tune.dht_timeout = Some(dur("--dht-timeout", &value("--dht-timeout")?)?),
            "--dht-interval" => o.tune.dht_interval = Some(dur("--dht-interval", &value("--dht-interval")?)?),
            "--dht-retry" => o.tune.dht_retry = Some(dur("--dht-retry", &value("--dht-retry")?)?),
            "--metadata-timeout" => {
                o.tune.metadata_timeout = Some(dur("--metadata-timeout", &value("--metadata-timeout")?)?)
            }
            "--metadata-fetchers" => {
                o.tune.metadata_fetchers =
                    Some(count("--metadata-fetchers", &value("--metadata-fetchers")?, 1)? as usize)
            }
            "--pipeline" => o.tune.pipeline = Some(count("--pipeline", &value("--pipeline")?, 1)? as usize),
            "--pipeline-max" => {
                o.tune.pipeline_max = Some(count("--pipeline-max", &value("--pipeline-max")?, 1)? as usize)
            }
            "--active-pieces" => {
                o.tune.active_pieces = Some(count("--active-pieces", &value("--active-pieces")?, 1)? as usize)
            }
            "--request-timeout" => {
                o.tune.request_timeout = Some(dur("--request-timeout", &value("--request-timeout")?)?)
            }
            "--keepalive" => o.tune.keepalive = Some(dur("--keepalive", &value("--keepalive")?)?),
            "--idle-timeout" => o.tune.idle_timeout = Some(dur("--idle-timeout", &value("--idle-timeout")?)?),
            "--unchoke-slots" => {
                o.tune.unchoke_slots = Some(count("--unchoke-slots", &value("--unchoke-slots")?, 1)? as usize)
            }
            "--rechoke-interval" => {
                o.tune.rechoke_interval = Some(dur("--rechoke-interval", &value("--rechoke-interval")?)?)
            }
            "--optimistic-rounds" => {
                o.tune.optimistic_rounds = Some(count("--optimistic-rounds", &value("--optimistic-rounds")?, 0)?)
            }
            "--snub-timeout" => o.tune.snub_timeout = Some(dur("--snub-timeout", &value("--snub-timeout")?)?),
            "--no-endgame" => o.tune.no_endgame = true,
            "--endgame-pieces" => {
                o.tune.endgame_pieces = Some(count("--endgame-pieces", &value("--endgame-pieces")?, 1)? as usize)
            }
            "--endgame-copies" => {
                o.tune.endgame_copies = Some(count("--endgame-copies", &value("--endgame-copies")?, 1)? as usize)
            }
            "--pex-interval" => o.tune.pex_interval = Some(dur("--pex-interval", &value("--pex-interval")?)?),
            "--max-hash-failures" => {
                o.tune.max_hash_failures =
                    Some(count("--max-hash-failures", &value("--max-hash-failures")?, 1)?.min(u64::from(u32::MAX))
                        as u32)
            }
            "--seed-check-interval" => {
                o.tune.seed_check_interval = Some(dur("--seed-check-interval", &value("--seed-check-interval")?)?)
            }
            _ => return Err(format!("unknown option '{a}'")),
        }
        if inline.is_some() && !flag.starts_with("--") {
            return Err(format!("unknown option '{a}'"));
        }
    }
    o.tune.validate()?;
    if o.inputs.len() > 1 && !(o.only_files.is_empty() && o.skip_files.is_empty() && o.first_files.is_empty()) {
        return Err("--files, --skip and --first need a single torrent or magnet link".into());
    }
    Ok(Command::Run(Box::new(o)))
}

pub fn is_magnet(s: &str) -> bool {
    s.len() >= 8 && s[..8].eq_ignore_ascii_case("magnet:?")
}

pub fn fmt_bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

pub fn fmt_rate(n: u64) -> String {
    format!("{}/s", fmt_bytes(n))
}

pub fn fmt_eta(remaining: u64, rate: u64) -> String {
    if remaining == 0 {
        return "done".into();
    }
    if rate == 0 {
        return "--".into();
    }
    let s = remaining.div_ceil(rate);
    fmt_duration(Duration::from_secs(s))
}

pub fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 86_400 * 100 {
        return ">99d".into();
    }
    match (s / 86_400, s / 3600 % 24, s / 60 % 60, s % 60) {
        (0, 0, 0, s) => format!("{s}s"),
        (0, 0, m, s) => format!("{m}m{s:02}s"),
        (0, h, m, _) => format!("{h}h{m:02}m"),
        (d, h, _, _) => format!("{d}d{h:02}h"),
    }
}

pub fn bar(done: u64, total: u64, width: usize) -> String {
    let filled = if total == 0 { 0 } else { ((done as u128 * width as u128) / total as u128) as usize }.min(width);
    format!("[{}{}]", "#".repeat(filled), "-".repeat(width - filled))
}

/// Shorten a name to `max` characters, keeping the end (the extension is the useful part).
pub fn clip(name: &str, max: usize) -> String {
    let n = name.chars().count();
    if n <= max {
        return name.to_string();
    }
    let tail: String = name.chars().skip(n - (max - 1)).collect();
    format!("…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Result<Command, String> {
        parse_args(s.split_whitespace().map(String::from))
    }
    fn opts(s: &str) -> Options {
        match args(s).unwrap() {
            Command::Run(o) => *o,
            c => panic!("expected Run, got {c:?}"),
        }
    }

    #[test]
    fn rates_parse_with_suffixes() {
        assert_eq!(parse_rate("0").unwrap(), None);
        assert_eq!(parse_rate("65536").unwrap(), Some(65536));
        assert_eq!(parse_rate("500k").unwrap(), Some(512_000));
        assert_eq!(parse_rate("2M").unwrap(), Some(2 * 1024 * 1024));
        assert_eq!(parse_rate("1.5m").unwrap(), Some(1_572_864));
        assert_eq!(parse_rate(" 1g ").unwrap(), Some(1 << 30));
        assert_eq!(parse_rate("0k").unwrap(), None);
        for bad in ["", "k", "abc", "-5", "1x", "1.2.3", "nan", "inf", "99999999999999g"] {
            assert!(parse_rate(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn transport_flags_pick_the_utp_mode() {
        use rustorrent::engine::UtpMode;
        assert_eq!(opts("a").utp, UtpMode::Auto, "both transports unless told otherwise");
        assert_eq!(opts("--no-utp a").utp, UtpMode::Off);
        assert_eq!(opts("--utp-only a").utp, UtpMode::Only);
        assert_eq!(opts("--no-utp --utp-only a").utp, UtpMode::Only, "the last one wins, like every flag");
        assert_eq!(opts("--utp-only --no-utp a").utp, UtpMode::Off);
        // and from a config file
        let args = config_to_args("utp-only\ntorrent = a.torrent").unwrap();
        assert_eq!(args, ["--utp-only", "a.torrent"]);
    }

    #[test]
    fn defaults() {
        let o = opts("a.torrent");
        assert_eq!(o.inputs, vec!["a.torrent"]);
        assert_eq!((o.port, o.dht, o.pex, o.seed, o.quiet), (Some(6881), true, true, true, false));
        assert_eq!((o.down_limit, o.up_limit), (None, None));
        assert_eq!(o.output, PathBuf::from("."));
    }

    #[test]
    fn every_option() {
        let o = opts("-o out -d 1m --up-limit=200k --peer-down-limit 64k --peer-up-limit=0 -p 7000 --peer 1.2.3.4:5 --peer [::1]:6 --ca-cert one.pem --ca-cert=two.der --no-dht --no-pex --seed -q a.torrent magnet:?xt=urn:btih:00");
        assert_eq!(o.ca_certs, vec![PathBuf::from("one.pem"), PathBuf::from("two.der")]);
        assert_eq!(o.output, PathBuf::from("out"));
        assert_eq!((o.down_limit, o.up_limit), (Some(1 << 20), Some(204_800)));
        assert_eq!((o.peer_down_limit, o.peer_up_limit), (Some(65_536), None));
        assert_eq!(o.port, Some(7000));
        assert_eq!(o.peers.len(), 2);
        assert!(!o.dht && !o.pex && o.seed && o.quiet);
        assert_eq!(o.inputs.len(), 2);
        assert!(opts("--no-listen a").port.is_none());
        assert_eq!(opts("--output=x a").output, PathBuf::from("x"));
    }

    #[test]
    fn help_version_and_errors() {
        assert_eq!(args("-h").unwrap(), Command::Help);
        assert_eq!(args("a.torrent --help").unwrap(), Command::Help);
        assert_eq!(args("--version").unwrap(), Command::Version);
        for bad in [
            "--bogus a",
            "-o",
            "a --down-limit",
            "-p x a",
            "-p 99999 a",
            "--peer nope a",
            "--ca-cert",
            "-d zz a",
            "-q=1 a",
        ] {
            assert!(args(bad).is_err(), "{bad:?} should fail");
        }
        // `main` refuses a run with no torrent, after the config file has had its say
        assert!(args("").is_ok());
    }

    #[test]
    fn double_dash_ends_options() {
        let o = opts("-q -- -weird.torrent");
        assert_eq!(o.inputs, vec!["-weird.torrent"]);
    }

    #[test]
    fn magnets_are_recognised() {
        assert!(is_magnet("magnet:?xt=urn:btih:abc"));
        assert!(is_magnet("MAGNET:?xt=1"));
        assert!(!is_magnet("magnet.torrent"));
        assert!(!is_magnet("magnet:"));
        assert!(!is_magnet("é"));
    }

    #[test]
    fn formatting() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(1023), "1023 B");
        assert_eq!(fmt_bytes(1024), "1.0 KiB");
        assert_eq!(fmt_bytes(1536 * 1024), "1.5 MiB");
        assert_eq!(fmt_bytes(u64::MAX), "16777216.0 TiB");
        assert_eq!(fmt_rate(2048), "2.0 KiB/s");
        assert_eq!(fmt_eta(0, 0), "done");
        assert_eq!(fmt_eta(10, 0), "--");
        assert_eq!(fmt_eta(100, 100), "1s");
        assert_eq!(fmt_eta(101, 100), "2s");
        assert_eq!(fmt_eta(90 * 100, 100), "1m30s");
        assert_eq!(fmt_eta(3700, 1), "1h01m");
        assert_eq!(fmt_eta(90_000, 1), "1d01h");
        assert_eq!(fmt_eta(u64::MAX, 1), ">99d");
    }

    #[test]
    fn bars_never_overflow() {
        assert_eq!(bar(0, 100, 10), "[----------]");
        assert_eq!(bar(50, 100, 10), "[#####-----]");
        assert_eq!(bar(100, 100, 10), "[##########]");
        assert_eq!(bar(5, 0, 4), "[----]");
        assert_eq!(bar(200, 100, 4), "[####]");
        assert_eq!(bar(u64::MAX, u64::MAX, 8), "[########]");
    }

    #[test]
    fn long_names_are_clipped_on_the_left() {
        assert_eq!(clip("short", 10), "short");
        let c = clip("a-very-long-file-name.iso", 10);
        assert_eq!(c, "…-name.iso");
        assert_eq!(c.chars().count(), 10);
        assert_eq!(clip("ééééé", 3).chars().count(), 3);
    }

    #[test]
    fn durations_parse_in_every_unit_and_compound() {
        let secs = |s: &str| parse_duration(s).map(|d| d.as_secs_f64());
        assert_eq!(secs("90"), Ok(90.0));
        assert_eq!(secs("90s"), Ok(90.0));
        assert_eq!(secs("45m"), Ok(2700.0));
        assert_eq!(secs("12h"), Ok(43_200.0));
        assert_eq!(secs("2d"), Ok(172_800.0));
        assert_eq!(secs("1.5h"), Ok(5400.0));
        assert_eq!(secs("1h30m"), Ok(5400.0));
        assert_eq!(secs("1d2h3m4s"), Ok(93_784.0));
        assert_eq!(secs(" 10M "), Ok(600.0), "case and spaces are forgiven");
        for bad in ["", "0", "0s", "-5", "5x", "m", "1h30", "h1", "1..5h", "1h 30m", "nan", "inf", "99999999999d"] {
            assert!(parse_duration(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn ratios_must_be_positive_and_finite() {
        assert_eq!(parse_ratio("2"), Ok(2.0));
        assert_eq!(parse_ratio("1.5"), Ok(1.5));
        assert_eq!(parse_ratio(" 0.25 "), Ok(0.25));
        for bad in ["", "0", "-1", "nan", "inf", "two", "1x"] {
            assert!(parse_ratio(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn seed_options_build_the_policy_and_imply_seeding() {
        let o = opts("a.torrent");
        assert!(o.seed_policy().is_none() && o.keeps_seeding(), "seeding is the default");
        assert!(!opts("--no-seed a.torrent").keeps_seeding());
        let o = opts("--seed a.torrent");
        assert!(o.seed_policy().is_none() && o.keeps_seeding(), "--seed alone seeds until interrupted");
        let o = opts("--seed-ratio 2 --seed-time=1h30m --seed-idle 10m a.torrent");
        let p = o.seed_policy();
        assert_eq!(
            (p.ratio, p.time, p.idle),
            (Some(2.0), Some(Duration::from_secs(5400)), Some(Duration::from_secs(600)))
        );
        let o = opts("--no-seed --seed-time 1m a.torrent");
        assert!(o.keeps_seeding() && !o.seed, "a rule seeds even after --no-seed");
        assert!(parse_args("--seed-ratio a.torrent".split(' ').map(String::from)).is_err(), "a ratio needs a value");
        assert!(parse_args("--seed-time 0 a.torrent".split(' ').map(String::from)).is_err());
    }

    #[test]
    fn durations_accept_milliseconds() {
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert_eq!(parse_duration("1m30s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120), "m alone is still minutes");
        assert_eq!(parse_duration("1s500ms").unwrap(), Duration::from_millis(1500));
        assert!(parse_duration("ms").is_err() && parse_duration("5mss").is_err());
    }

    #[test]
    fn output_options_parse_and_reject_nonsense() {
        let o = opts("x.torrent");
        assert_eq!(
            (o.ui, o.peer_rows, o.map_rows, o.no_color, o.no_input, o.width),
            (Ui::Auto, 0, 2, false, false, None)
        );
        assert_eq!(opts("--ui json x").ui, Ui::Json);
        assert_eq!(opts("--ui=plain x").ui, Ui::Plain);
        assert_eq!(opts("--dash x").ui, Ui::Dash);
        assert_eq!(opts("--json x").ui, Ui::Json);
        assert!(args("--ui fancy x").unwrap_err().contains("invalid --ui 'fancy'"));
        let o = opts("--no-color --width 120 --peers 0 --map-rows 3 --no-input x");
        assert_eq!((o.no_color, o.width, o.peer_rows, o.map_rows, o.no_input), (true, Some(120), 0, 3, true));
        assert!(args("--width 10 x").unwrap_err().contains("at least 40"));
        assert!(args("--peers many x").unwrap_err().contains("invalid --peers"));
    }

    #[test]
    fn every_tunable_reaches_the_engine_config() {
        let o = opts(
            "--max-peers 80 --max-connections 300 --connect-timeout 4s --handshake-timeout 2s --socket-buffer 256k \
             --recheck-threads 2 --announce-port 51413 --tracker-timeout 5s --tracker-min-interval 1m --tracker-retry 7s \
             --tracker-max-retry 9m --num-want 25 --dht-timeout 500ms --dht-interval 5m --dht-retry 9s \
             --metadata-timeout 30s --metadata-fetchers 2 --pipeline 16 --pipeline-max 64 --active-pieces 8 \
             --request-timeout 20s --keepalive 45s --idle-timeout 90s --unchoke-slots 6 --rechoke-interval 5s \
             --optimistic-rounds 0 --snub-timeout 8s --no-endgame --endgame-pieces 5 --endgame-copies 2 \
             --pex-interval 30s --max-hash-failures 7 --seed-check-interval 250ms --peer-retry 3s x",
        );
        let mut c = rustorrent::engine::EngineConfig::default();
        o.tune.apply(&mut c);
        let s = Duration::from_secs;
        assert_eq!(
            (c.max_peers_per_torrent, c.max_connections, c.recheck_threads, c.socket_buffer),
            (80, 300, 2, 256 * 1024)
        );
        assert_eq!((c.connect_timeout, c.announce_port, c.tracker_num_want), (s(4), Some(51413), 25));
        assert_eq!(c.peer_retry, s(3));
        assert_eq!(
            (c.tracker_timeout, c.tracker_min_interval, c.tracker_retry, c.tracker_max_retry),
            (s(5), s(60), s(7), s(540))
        );
        assert_eq!((c.dht_interval, c.dht_retry, c.metadata_timeout, c.metadata_fetchers), (s(300), s(9), s(30), 2));
        assert_eq!(c.seed_check_interval, Duration::from_millis(250));
        let p = &c.peer;
        assert_eq!((p.pipeline, p.pipeline_max, p.active_pieces), (16, 64, 8));
        assert_eq!((p.handshake_timeout, p.request_timeout, p.keepalive, p.idle_timeout), (s(2), s(20), s(45), s(90)));
        assert_eq!((p.unchoke_slots, p.rechoke_interval, p.optimistic_rounds, p.snub_timeout), (6, s(5), 0, s(8)));
        assert_eq!((p.endgame, p.endgame_pieces, p.endgame_copies), (false, 5, 2));
        assert_eq!((p.pex_interval, p.max_hash_failures), (s(30), 7));
        let mut d = rustorrent::dht::DhtConfig::default();
        o.tune.apply_dht(&mut d);
        assert_eq!(d.query_timeout, Duration::from_millis(500));
    }

    #[test]
    fn untouched_options_leave_the_library_defaults_alone() {
        let mut c = rustorrent::engine::EngineConfig::default();
        opts("x").tune.apply(&mut c);
        let d = rustorrent::engine::EngineConfig::default();
        assert_eq!(format!("{:?}", c.peer), format!("{:?}", d.peer));
        assert_eq!(
            (c.max_connections, c.socket_buffer, c.announce_port),
            (d.max_connections, d.socket_buffer, d.announce_port)
        );
        let mut dc = rustorrent::dht::DhtConfig::default();
        opts("x").tune.apply_dht(&mut dc);
        assert_eq!(dc.bootstrap.len(), 3, "the built-in bootstrap nodes stay");
    }

    #[test]
    fn dht_options_replace_the_bootstrap_list_and_bind() {
        let o = opts("--dht-bind 127.0.0.1:7000 --dht-bootstrap a.example:6881 --dht-bootstrap 10.0.0.1:6881 x");
        let mut d = rustorrent::dht::DhtConfig::default();
        o.tune.apply_dht(&mut d);
        assert_eq!(d.bind, "127.0.0.1:7000".parse().unwrap());
        assert_eq!(d.bootstrap, ["a.example:6881", "10.0.0.1:6881"]);
        assert!(args("--dht-bootstrap nocolon x").unwrap_err().contains("HOST:PORT"));
        assert!(args("--dht-bind nope x").unwrap_err().contains("IP:PORT"));
    }

    #[test]
    fn tunables_are_range_checked_with_the_option_named() {
        for (bad, needle) in [
            ("--max-peers 0", "--max-peers must be at least 1"),
            ("--pipeline 0", "--pipeline must be at least 1"),
            ("--unchoke-slots 0", "--unchoke-slots must be at least 1"),
            ("--max-peers lots", "invalid --max-peers 'lots'"),
            ("--max-peers -3", "invalid --max-peers"),
            ("--connect-timeout 0", "--connect-timeout: invalid time"),
            ("--keepalive soon", "--keepalive: invalid time"),
            ("--announce-port 70000", "not a port"),
            ("--announce-port 0", "at least 1"),
            ("--socket-buffer 9g", "too large"),
            ("--pipeline 100 --pipeline-max 50", "--pipeline (100) cannot be larger than --pipeline-max (50)"),
            ("--pipeline 600", "cannot be larger than --pipeline-max (512)"),
            ("--pipeline-max 8", "cannot be larger than --pipeline-max (8)"),
        ] {
            let e = args(&format!("{bad} x")).unwrap_err();
            assert!(e.contains(needle), "{bad}: got {e:?}");
        }
        assert_eq!(opts("--optimistic-rounds 0 x").tune.optimistic_rounds, Some(0), "0 is meaningful here");
        assert_eq!(opts("--socket-buffer 0 x").tune.socket_buffer, Some(0), "0 = the OS default");
        assert!(args("--pipeline 8 --pipeline-max 8 x").is_ok());
    }

    #[test]
    fn file_lists_and_selection_flags() {
        assert_eq!(parse_file_list("1").unwrap(), [0]);
        assert_eq!(parse_file_list("2,4-6, 9").unwrap(), [1, 3, 4, 5, 8]);
        for bad in ["", "0", "3-1", "a", "1,", "1-4000000000"] {
            assert!(parse_file_list(bad).is_err(), "{bad}");
        }
        let run = |a: &[&str]| parse_args(a.iter().map(|s| s.to_string()));
        let Ok(Command::Run(o)) = run(&["--files", "1-2", "--skip=2", "--first", "1", "--sequential", "x.torrent"])
        else {
            panic!("did not parse")
        };
        assert_eq!((o.only_files, o.skip_files, o.first_files), (vec![0, 1], vec![1], vec![0]));
        assert!(o.sequential && !o.list_files);
        assert!(run(&["--files", "1", "a.torrent", "b.torrent"]).unwrap_err().contains("single torrent"));
        assert!(run(&["--sequential", "a.torrent", "b.torrent"]).is_ok());
    }

    #[test]
    fn config_files_become_arguments() {
        let text = "# my usual settings\n\
                    output = /data/dl   # where\n\
                    down-limit=2m\n\
                    seed\n\
                    no-dht\n\
                    peer = 10.0.0.5:51413\n\
                    peer = 10.0.0.6:51413\n\
                    --seed-ratio = 1.5\n\
                    o = \"/quoted dir\"\n\
                    torrent = a.torrent\n\
                    \n   \n";
        assert_eq!(
            config_to_args(text).unwrap(),
            [
                "--output",
                "/data/dl",
                "--down-limit",
                "2m",
                "--seed",
                "--no-dht",
                "--peer",
                "10.0.0.5:51413",
                "--peer",
                "10.0.0.6:51413",
                "--seed-ratio",
                "1.5",
                "-o",
                "/quoted dir",
                "a.torrent"
            ]
        );
        assert!(config_to_args("two words").unwrap_err().contains("line 1"));
        assert!(config_to_args("seed\n= 5").unwrap_err().contains("line 2"));
        assert!(config_to_args("config = other").unwrap_err().contains("cannot be set"));
        assert!(config_to_args("help").unwrap_err().contains("cannot be set"));
        assert!(config_to_args("torrent").unwrap_err().contains("needs a value"));
        assert_eq!(config_to_args("# nothing\n").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn expanding_config_puts_file_settings_first_so_the_command_line_wins() {
        let read = |p: &str| match p {
            "a.conf" => Ok("down-limit = 1m\nseed\n".to_string()),
            "b.conf" => Ok("up-limit = 64k\n".to_string()),
            _ => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no such file")),
        };
        let v = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        let out = expand_config(v("--config a.conf -d 5m x.torrent --config=b.conf"), read).unwrap();
        assert_eq!(out, v("--down-limit 1m --seed --up-limit 64k -d 5m x.torrent"));
        let Command::Run(o) = parse_args(out).unwrap() else { panic!() };
        assert_eq!(
            (o.down_limit, o.up_limit, o.seed),
            (Some(5 << 20), Some(65_536), true),
            "the later -d beat the file's"
        );
        assert!(expand_config(v("--config nope.conf"), read).unwrap_err().contains("cannot read config nope.conf"));
        assert!(expand_config(v("x --config"), read).unwrap_err().contains("needs a file name"));
        assert_eq!(expand_config(v("x y"), read).unwrap(), v("x y"));
    }
}
