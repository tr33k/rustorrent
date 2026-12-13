//! Turns what the engine reports into plain-language diagnoses.
//!
//! This is a rulebook, not a model: each rule looks at numbers the engine already exposes (peers, choke flags,
//! availability, tracker answers, rates) and says what they mean and what to try. Thresholds are constants at the
//! top so the behaviour can be read and argued with.

use rustorrent::engine::{PeerInfo, State, TorrentStats};
use rustorrent::picker::Availability;
use std::time::Duration;

/// How long a fresh torrent gets to find peers before its absence means something.
const SETTLE: Duration = Duration::from_secs(20);
/// Peers that all choke us this long after the start are worth a remark.
const CHOKED_GRACE: Duration = Duration::from_secs(45);
/// A download that has not advanced for this long is "stalled".
const STALL: Duration = Duration::from_secs(30);
/// Listening, yet nobody has ever connected in: after this long, the port is probably unreachable.
const NO_INBOUND: Duration = Duration::from_secs(150);
/// Within this fraction of a configured cap counts as "limited by it".
const AT_CAP: f64 = 0.9;
/// One peer supplying this share of the speed (with at least [`DOMINANT_MIN_PEERS`] peers) is a risk.
const DOMINANT_SHARE: f64 = 0.8;
const DOMINANT_MIN_PEERS: usize = 3;
/// Duplicate bytes above this share of what was downloaded is worth a line.
const WASTE_SHARE: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Everything fine, said once so silence is never ambiguous.
    Good,
    Info,
    Warn,
    Bad,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Insight {
    pub level: Level,
    pub text: String,
}

/// Everything the rules look at.
pub struct Observation<'a> {
    pub stats: &'a TorrentStats,
    pub peers: &'a [PeerInfo],
    pub availability: Availability,
    /// Since the torrent was added.
    pub elapsed: Duration,
    /// Since `bytes_done` last grew.
    pub stalled_for: Duration,
    /// The tightest download / upload cap in force (engine, torrent), if any.
    pub down_cap: Option<u64>,
    pub up_cap: Option<u64>,
    /// We accept incoming connections.
    pub listening: bool,
    /// `Some(nodes in the routing table)` when the DHT is on.
    pub dht_nodes: Option<usize>,
}

impl Insight {
    /// Identifies the diagnosis while its numbers change ("no progress for 31s" and "... 32s" are one thing),
    /// so a message is announced once when it appears rather than every time a figure moves.
    pub fn key(&self) -> String {
        self.text.chars().filter(|c| !c.is_ascii_digit() && *c != '.').collect()
    }
}

fn say(out: &mut Vec<Insight>, level: Level, text: impl Into<String>) {
    out.push(Insight { level, text: text.into() });
}

fn rate(b: u64) -> String {
    crate::cli::fmt_rate(b)
}

/// All diagnoses that apply, most serious first (rule order within a level).
pub fn diagnose(o: &Observation<'_>) -> Vec<Insight> {
    let s = o.stats;
    let mut out = Vec::new();
    let settled = o.elapsed >= SETTLE;
    let downloading = s.state == State::Downloading;
    let seeding = s.state == State::Seeding;

    match s.state {
        State::Checking => {
            say(&mut out, Level::Info, "hashing the files already on disk to see what is left to fetch");
            return out;
        }
        State::Error => {
            say(&mut out, Level::Bad, format!("failed: {}", s.error.as_deref().unwrap_or("unknown error")));
            return out;
        }
        State::Paused => {
            say(&mut out, Level::Info, "paused: no connections, the tracker has been told");
            return out;
        }
        State::Finished => {
            let why = s.stop_reason.map_or_else(|| "stopped".to_string(), |r| r.to_string());
            say(&mut out, Level::Good, format!("done: {why} (ratio {:.2})", s.share_ratio));
            return out;
        }
        State::Downloading | State::Seeding => {}
    }

    // --- finding peers
    if s.peers == 0 && settled {
        match (&s.tracker, o.dht_nodes) {
            (Some(t), _) if t.error.is_some() => say(
                &mut out,
                Level::Bad,
                format!("no peers, and the tracker said: {}. Check the URL and your connection, or add a peer with --peer", t.error.as_deref().unwrap_or("")),
            ),
            (Some(t), _) if t.peers_returned > 0 => say(
                &mut out,
                Level::Bad,
                format!("the tracker returned {} peers but none connected: a firewall, NAT or VPN is likely in the way", t.peers_returned),
            ),
            (Some(t), _) if t.seeders == Some(0) => {
                say(&mut out, Level::Bad, "nobody is sharing this: the tracker reports 0 seeders. It may be dead, or wait for a seeder to appear")
            }
            (Some(_), _) => say(&mut out, Level::Warn, "the tracker knows no peers for this torrent yet"),
            (None, Some(0)) => say(&mut out, Level::Bad, "no tracker answer, and the DHT has no nodes: UDP is probably blocked. Try --peer IP:PORT"),
            (None, Some(_)) => say(&mut out, Level::Warn, "no peers yet: searching the DHT (no tracker has answered)"),
            (None, None) => say(&mut out, Level::Bad, "nowhere to look for peers: no working tracker and the DHT is off. Give it --peer IP:PORT or drop --no-dht"),
        }
    }
    if let Some(0) = o.dht_nodes {
        if settled && s.peers > 0 {
            say(
                &mut out,
                Level::Warn,
                "the DHT has no nodes (UDP blocked?): peers come from the tracker and exchange only",
            );
        }
    }

    // --- being served
    let usable: Vec<&PeerInfo> = o.peers.iter().filter(|p| p.pieces > 0 || p.progress > 0.0).collect();
    if downloading && !o.peers.is_empty() {
        let unchoked = o.peers.iter().filter(|p| !p.they_choke).count();
        if unchoked == 0 && o.elapsed >= CHOKED_GRACE {
            let capped = o.up_cap.is_some_and(|c| c < 32 * 1024);
            say(
                &mut out,
                Level::Warn,
                format!(
                    "all {} peers are choking us: they hand slots to whoever uploads to them, so we wait for an optimistic slot{}",
                    o.peers.len(),
                    if capped { " (your upload cap is very low, which does not help)" } else { "" }
                ),
            );
        }
        if o.peers.iter().all(|p| p.snubbed) {
            say(&mut out, Level::Warn, "every peer that unchoked us has stopped delivering (snubbed); their requests were handed on, waiting for others");
        }
        if usable.is_empty() && o.elapsed >= SETTLE && s.peers >= 1 {
            say(&mut out, Level::Info, "connected peers have announced no pieces yet");
        }
    }

    // --- progress
    if downloading {
        if o.stalled_for >= STALL && s.peers > 0 {
            say(
                &mut out,
                Level::Bad,
                format!("no progress for {}s with {} peers connected", o.stalled_for.as_secs(), s.peers),
            );
        }
        // only once someone has told us what they have, and after the start: a peer that has just connected
        // has not sent its piece list yet, and "nobody has anything" would be a false alarm
        if o.availability.unavailable > 0 && settled && !usable.is_empty() {
            say(
                &mut out,
                if o.availability.copies < 1.0 { Level::Bad } else { Level::Warn },
                format!(
                    "{} pieces ({:.1}%) are held by no connected peer: swarm availability is {:.2} copies, so this cannot finish until a peer with them turns up",
                    o.availability.unavailable,
                    o.availability.unavailable as f64 * 100.0 / s.pieces_total.max(1) as f64,
                    o.availability.copies
                ),
            );
        }
        if let Some(cap) = o.down_cap {
            if s.download_rate as f64 >= cap as f64 * AT_CAP {
                say(
                    &mut out,
                    Level::Info,
                    format!(
                        "download is at its limit ({} of {}): the cap is the bottleneck, not the swarm",
                        rate(s.download_rate),
                        rate(cap)
                    ),
                );
            }
        }
        if s.endgame {
            let left = s.pieces_total - s.pieces_have;
            say(
                &mut out,
                Level::Info,
                format!("endgame: the last {left} pieces are requested from several peers at once{}", waste_note(s)),
            );
        }
        let top = o.peers.iter().map(|p| p.download_rate).max().unwrap_or(0);
        let total: u64 = o.peers.iter().map(|p| p.download_rate).sum();
        if o.peers.len() >= DOMINANT_MIN_PEERS && total > 0 && top as f64 / total as f64 >= DOMINANT_SHARE {
            say(
                &mut out,
                Level::Info,
                format!(
                    "one peer supplies {:.0}% of the speed: if it leaves, so does most of the throughput",
                    top as f64 * 100.0 / total as f64
                ),
            );
        }
        if s.wasted as f64 > s.downloaded.max(1) as f64 * WASTE_SHARE && s.wasted > 1 << 20 {
            say(
                &mut out,
                Level::Info,
                format!(
                    "{} downloaded twice ({:.1}% of the traffic){}",
                    crate::cli::fmt_bytes(s.wasted),
                    s.wasted as f64 * 100.0 / s.downloaded.max(1) as f64,
                    ""
                ),
            );
        }
    }

    // --- being reachable
    if o.listening
        && o.elapsed >= NO_INBOUND
        && !o.peers.is_empty()
        && o.peers.iter().all(|p| !p.incoming)
        && s.peers >= 1
    {
        say(&mut out, Level::Warn, "nobody has connected to us: the listening port is probably unreachable (NAT or firewall). Downloads work, but you will upload less");
    }
    if seeding {
        if o.peers.is_empty() && settled {
            say(
                &mut out,
                Level::Warn,
                "seeding, but nobody is connected: check that the tracker accepts us and the port is reachable",
            );
        } else if s.upload_rate == 0 && !o.peers.is_empty() && o.peers.iter().all(|p| !p.they_interested) {
            say(&mut out, Level::Info, "seeding: connected peers want nothing we have (they are seeds, or complete)");
        }
        if let Some(cap) = o.up_cap {
            if s.upload_rate as f64 >= cap as f64 * AT_CAP {
                say(
                    &mut out,
                    Level::Info,
                    format!("upload is at its limit ({} of {})", rate(s.upload_rate), rate(cap)),
                );
            }
        }
    }

    if out.is_empty() {
        let n = o.peers.len();
        if downloading && s.download_rate > 0 {
            say(
                &mut out,
                Level::Good,
                format!(
                    "healthy: {n} peers, we unchoke {}, swarm holds {:.2} copies",
                    s.peers_unchoked, o.availability.copies
                ),
            );
        } else if seeding && s.upload_rate > 0 {
            say(&mut out, Level::Good, format!("healthy: serving {n} peers at {}", rate(s.upload_rate)));
        } else if !settled {
            say(&mut out, Level::Info, "starting up: looking for peers");
        }
    }
    out.sort_by_key(|i| std::cmp::Reverse(i.level)); // stable: rule order is kept within a level
    out
}

fn waste_note(s: &TorrentStats) -> String {
    if s.wasted == 0 {
        String::new()
    } else {
        format!(" ({} duplicated so far)", crate::cli::fmt_bytes(s.wasted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustorrent::engine::TrackerStatus;
    use rustorrent::seeding::StopReason;

    fn stats() -> TorrentStats {
        TorrentStats {
            name: "x".into(),
            state: State::Downloading,
            pieces_have: 10,
            pieces_total: 100,
            bytes_done: 1 << 20,
            bytes_total: 10 << 20,
            torrent_size: 10 << 20,
            downloaded: 1 << 20,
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
        }
    }
    fn peer(n: u8) -> PeerInfo {
        PeerInfo {
            id: u64::from(n),
            addr: Some(format!("10.0.0.{n}:6881").parse().unwrap()),
            peer_id: [0; 20],
            client: None,
            incoming: false,
            utp: false,
            encrypted: false,
            connected_for: Duration::from_secs(60),
            downloaded: 0,
            uploaded: 0,
            download_rate: 0,
            upload_rate: 0,
            we_choke: true,
            they_choke: false,
            we_interested: true,
            they_interested: false,
            snubbed: false,
            pieces: 50,
            progress: 0.5,
            requests_in_flight: 0,
            requests_queued: 0,
            download_limit: None,
            upload_limit: None,
        }
    }
    fn tracker(error: Option<&str>, returned: usize, seeders: Option<u32>) -> TrackerStatus {
        TrackerStatus {
            url: Some("http://t/a".into()),
            error: error.map(String::from),
            seeders,
            leechers: Some(1),
            peers_returned: returned,
            announces: 1,
        }
    }
    fn healthy_avail() -> Availability {
        Availability { min: 2, max: 5, mean: 3.0, unavailable: 0, copies: 2.4 }
    }
    fn obs<'a>(stats: &'a TorrentStats, peers: &'a [PeerInfo]) -> Observation<'a> {
        Observation {
            stats,
            peers,
            availability: healthy_avail(),
            elapsed: Duration::from_secs(120),
            stalled_for: Duration::ZERO,
            down_cap: None,
            up_cap: None,
            listening: true,
            dht_nodes: Some(40),
        }
    }
    fn texts(v: &[Insight]) -> String {
        v.iter().map(|i| format!("[{:?}] {}", i.level, i.text)).collect::<Vec<_>>().join("\n")
    }
    fn has(v: &[Insight], level: Level, needle: &str) -> bool {
        v.iter().any(|i| i.level == level && i.text.contains(needle))
    }

    #[test]
    fn keys_ignore_the_figures_so_a_changing_number_is_one_message() {
        let a = Insight { level: Level::Bad, text: "no progress for 31s with 4 peers connected".into() };
        let b = Insight { level: Level::Bad, text: "no progress for 125s with 12 peers connected".into() };
        let c = Insight { level: Level::Bad, text: "7 pieces (7.0%) are held by no connected peer".into() };
        let d = Insight { level: Level::Bad, text: "9 pieces (0.5%) are held by no connected peer".into() };
        assert_eq!(a.key(), b.key());
        assert_eq!(c.key(), d.key());
        assert_ne!(a.key(), c.key());
    }

    #[test]
    fn terminal_states_get_one_clear_line() {
        let mut s = stats();
        s.state = State::Checking;
        assert!(has(&diagnose(&obs(&s, &[])), Level::Info, "hashing"));
        s.state = State::Error;
        s.error = Some("disk full".into());
        let d = diagnose(&obs(&s, &[]));
        assert_eq!(d.len(), 1);
        assert!(has(&d, Level::Bad, "failed: disk full"));
        s.state = State::Paused;
        assert!(has(&diagnose(&obs(&s, &[])), Level::Info, "paused"));
        s.state = State::Finished;
        s.stop_reason = Some(StopReason::Ratio);
        s.share_ratio = 2.05;
        assert!(has(&diagnose(&obs(&s, &[])), Level::Good, "share ratio reached (ratio 2.05)"));
    }

    #[test]
    fn no_peers_is_explained_by_what_the_tracker_and_dht_say() {
        let mut s = stats();
        let mut o = obs(&s, &[]);
        o.elapsed = Duration::from_secs(5);
        assert!(diagnose(&o).iter().all(|i| i.level != Level::Bad), "too early to complain");
        assert!(has(&diagnose(&o), Level::Info, "starting up"));

        s.tracker = Some(tracker(Some("connection refused"), 0, None));
        assert!(has(&diagnose(&obs(&s, &[])), Level::Bad, "tracker said: connection refused"));
        s.tracker = Some(tracker(None, 25, Some(10)));
        assert!(has(&diagnose(&obs(&s, &[])), Level::Bad, "returned 25 peers but none connected"));
        s.tracker = Some(tracker(None, 0, Some(0)));
        assert!(has(&diagnose(&obs(&s, &[])), Level::Bad, "0 seeders"));
        s.tracker = Some(tracker(None, 0, Some(3)));
        assert!(has(&diagnose(&obs(&s, &[])), Level::Warn, "knows no peers"));
        s.tracker = None;
        let mut o = obs(&s, &[]);
        o.dht_nodes = Some(0);
        assert!(has(&diagnose(&o), Level::Bad, "DHT has no nodes"));
        o.dht_nodes = Some(12);
        assert!(has(&diagnose(&o), Level::Warn, "searching the DHT"));
        o.dht_nodes = None;
        assert!(has(&diagnose(&o), Level::Bad, "nowhere to look"));
    }

    #[test]
    fn choked_snubbed_and_stalled_are_told_apart() {
        let mut s = stats();
        s.peers = 3;
        let mut peers: Vec<PeerInfo> = (1..=3).map(peer).collect();
        for p in &mut peers {
            p.they_choke = true;
        }
        let mut o = obs(&s, &peers);
        o.elapsed = Duration::from_secs(10);
        assert!(!has(&diagnose(&o), Level::Warn, "choking us"), "give them time");
        o.elapsed = Duration::from_secs(60);
        let d = diagnose(&o);
        assert!(has(&d, Level::Warn, "all 3 peers are choking us"), "{}", texts(&d));
        assert!(!texts(&d).contains("upload cap is very low"));
        o.up_cap = Some(1024);
        assert!(has(&diagnose(&o), Level::Warn, "upload cap is very low"));

        let mut snubbed: Vec<PeerInfo> = (1..=2).map(peer).collect();
        snubbed.iter_mut().for_each(|p| p.snubbed = true);
        s.peers = 2;
        assert!(has(&diagnose(&obs(&s, &snubbed)), Level::Warn, "stopped delivering"));
        snubbed[0].snubbed = false;
        assert!(
            !has(&diagnose(&obs(&s, &snubbed)), Level::Warn, "stopped delivering"),
            "only when every peer is snubbed"
        );

        let ok: Vec<PeerInfo> = (1..=2).map(peer).collect();
        let mut o = obs(&s, &ok);
        o.stalled_for = Duration::from_secs(29);
        assert!(!has(&diagnose(&o), Level::Bad, "no progress"));
        o.stalled_for = Duration::from_secs(95);
        assert!(has(&diagnose(&o), Level::Bad, "no progress for 95s with 2 peers"));
    }

    #[test]
    fn missing_pieces_in_the_swarm_are_called_out_with_the_copy_count() {
        let mut s = stats();
        s.peers = 2;
        let peers: Vec<PeerInfo> = (1..=2).map(peer).collect();
        let mut o = obs(&s, &peers);
        o.availability = Availability { min: 0, max: 2, mean: 0.9, unavailable: 7, copies: 0.93 };
        let d = diagnose(&o);
        assert!(has(&d, Level::Bad, "7 pieces (7.0%) are held by no connected peer"), "{}", texts(&d));
        assert!(texts(&d).contains("0.93 copies"));
    }

    #[test]
    fn missing_pieces_are_not_alleged_before_peers_have_said_what_they_have() {
        let mut s = stats();
        s.peers = 1;
        let peers = vec![peer(1)];
        let none = Availability { min: 0, max: 0, mean: 0.0, unavailable: 100, copies: 0.0 };
        let mut o = obs(&s, &peers);
        o.availability = none;
        o.elapsed = Duration::from_secs(2);
        assert!(!has(&diagnose(&o), Level::Bad, "held by no connected peer"), "too early");
        o.elapsed = Duration::from_secs(120);
        assert!(has(&diagnose(&o), Level::Bad, "held by no connected peer"), "but it is true after the start");
        let mut silent = vec![peer(1)];
        silent[0].pieces = 0;
        silent[0].progress = 0.0;
        let mut o = obs(&s, &silent);
        o.availability = none;
        let d = diagnose(&o);
        assert!(
            !has(&d, Level::Bad, "held by no connected peer"),
            "a peer that announced nothing proves nothing: {}",
            texts(&d)
        );
        assert!(has(&d, Level::Info, "announced no pieces"));
    }

    #[test]
    fn caps_endgame_dominant_peers_and_waste_are_reported_when_they_matter() {
        let mut s = stats();
        s.peers = 4;
        s.download_rate = 950_000;
        s.endgame = true;
        s.pieces_have = 97;
        s.downloaded = 100 << 20;
        s.wasted = 8 << 20;
        let mut peers: Vec<PeerInfo> = (1..=4).map(peer).collect();
        peers[0].download_rate = 900_000;
        peers[1].download_rate = 30_000;
        peers[2].download_rate = 20_000;
        let mut o = obs(&s, &peers);
        o.down_cap = Some(1_000_000);
        let d = diagnose(&o);
        assert!(has(&d, Level::Info, "at its limit"), "{}", texts(&d));
        assert!(has(&d, Level::Info, "endgame: the last 3 pieces"));
        assert!(has(&d, Level::Info, "one peer supplies 95%"));
        assert!(has(&d, Level::Info, "downloaded twice"));
        o.down_cap = Some(2_000_000);
        assert!(!has(&diagnose(&o), Level::Info, "at its limit"), "well under the cap");
        s.wasted = 1 << 10;
        s.endgame = false;
        let d = diagnose(&obs(&s, &peers));
        assert!(!has(&d, Level::Info, "downloaded twice") && !has(&d, Level::Info, "endgame"));
    }

    #[test]
    fn an_unreachable_listening_port_is_noticed_only_after_a_long_quiet_wait() {
        let mut s = stats();
        s.peers = 2;
        let mut peers: Vec<PeerInfo> = (1..=2).map(peer).collect();
        let mut o = obs(&s, &peers);
        o.elapsed = Duration::from_secs(100);
        assert!(!has(&diagnose(&o), Level::Warn, "unreachable"));
        o.elapsed = Duration::from_secs(200);
        assert!(has(&diagnose(&o), Level::Warn, "probably unreachable"));
        o.listening = false;
        assert!(!has(&diagnose(&o), Level::Warn, "unreachable"), "not listening is a choice, not a fault");
        peers[0].incoming = true;
        let mut o = obs(&s, &peers);
        o.elapsed = Duration::from_secs(200);
        assert!(!has(&diagnose(&o), Level::Warn, "unreachable"), "somebody did get in");
    }

    #[test]
    fn seeding_has_its_own_remarks() {
        let mut s = stats();
        s.state = State::Seeding;
        let o = obs(&s, &[]);
        assert!(has(&diagnose(&o), Level::Warn, "nobody is connected"));
        s.peers = 2;
        let peers: Vec<PeerInfo> = (1..=2).map(peer).collect();
        assert!(has(&diagnose(&obs(&s, &peers)), Level::Info, "want nothing we have"));
        s.upload_rate = 500_000;
        let mut o = obs(&s, &peers);
        o.up_cap = Some(500_000);
        assert!(has(&diagnose(&o), Level::Info, "upload is at its limit"));
        o.up_cap = None;
        let d = diagnose(&o);
        assert!(has(&d, Level::Good, "healthy: serving 2 peers"), "{}", texts(&d));
    }

    #[test]
    fn a_healthy_download_says_so_and_serious_things_sort_first() {
        let mut s = stats();
        s.peers = 3;
        s.peers_unchoked = 3;
        s.download_rate = 400_000;
        let peers: Vec<PeerInfo> = (1..=3).map(peer).collect();
        let d = diagnose(&obs(&s, &peers));
        assert_eq!(d.len(), 1, "{}", texts(&d));
        assert!(has(&d, Level::Good, "healthy: 3 peers, we unchoke 3, swarm holds 2.40 copies"));

        s.endgame = true;
        let mut o = obs(&s, &peers);
        o.stalled_for = Duration::from_secs(60);
        let d = diagnose(&o);
        assert_eq!(d[0].level, Level::Bad, "the stall outranks the endgame note: {}", texts(&d));
        assert!(d.windows(2).all(|w| w[0].level >= w[1].level));
        assert!(d.iter().all(|i| i.level != Level::Good), "no 'healthy' next to a problem");
    }
}
