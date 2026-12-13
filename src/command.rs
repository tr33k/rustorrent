//! The commands you can type while `rustorrent` runs (one per line on standard input).
//!
//! Parsing is separate from doing: this module only turns a line into a [`Cmd`], so every spelling and every
//! error message is covered by unit tests, and `main` just carries the command out.

use crate::cli::{parse_duration, parse_file_list, parse_rate, parse_ratio};
use rustorrent::picker::Priority;
use std::net::SocketAddr;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    All,
    /// 1-based, as shown in the dashboard header.
    One(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SeedRule {
    Ratio(Option<f64>),
    Time(Option<Duration>),
    Idle(Option<Duration>),
    /// Remove all three rules.
    Off,
    /// Keep seeding after completion even with no rule (as `--seed`).
    On,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Help,
    Quit,
    Status,
    Pause(Target),
    Resume(Target),
    /// `None` = unlimited.
    Down(Option<u64>),
    Up(Option<u64>),
    PeerDown(Option<u64>),
    PeerUp(Option<u64>),
    Add(String),
    Peer(SocketAddr),
    View(usize),
    /// Rows of the peer table / piece map; 0 hides it.
    Peers(usize),
    Map(usize),
    Seed(SeedRule),
    /// List the files of the torrent on screen.
    Files,
    /// File numbers (0-based) and what to do with them.
    Priority(Vec<usize>, Priority),
    Sequential(bool),
}

pub const HELP: &str = "\
commands (one per line; names may be shortened where marked):
  help, ?                  this list
  status                   print a one-line summary of every torrent
  pause [N|all]            stop transferring (N is the torrent's number in the header)
  resume [N|all]           start again (a policy-stopped torrent starts a fresh seeding period)
  down <RATE|off>          total download limit, e.g. down 2m   (rates as on the command line)
  up <RATE|off>            total upload limit
  peer-down <RATE|off>     limit for each single peer, downloads (peer-up for uploads)
  add <FILE|magnet:?...>   start another torrent
  peer <IP:PORT>           connect to a peer now (for the torrent on screen)
  view <N>                 show torrent number N
  peers <N|off>            rows of the peer table      map <N|off>   rows of the piece map
  seed ratio <R|off>       change a seeding rule for every torrent (also: seed time, seed idle, seed on, seed off)
  files                    list the files of the torrent on screen, numbered
  priority <LIST> <P>      set files (e.g. 2 or 1,3-5) to skip, normal or high
  sequential <on|off>      fetch in order (for the torrent on screen) instead of rarest first
  quit, q                  stop (progress is kept; the files are re-checked on the next run)";

fn rate(arg: Option<&&str>, what: &str) -> Result<Option<u64>, String> {
    let a = arg.ok_or_else(|| format!("{what} needs a rate, e.g. 500k, 2m, or off"))?;
    if matches!(a.to_ascii_lowercase().as_str(), "off" | "none" | "unlimited") {
        return Ok(None);
    }
    parse_rate(a)
}

fn target(arg: Option<&&str>) -> Result<Target, String> {
    match arg {
        None => Ok(Target::All),
        Some(a) if a.eq_ignore_ascii_case("all") => Ok(Target::All),
        Some(a) => match a.parse::<usize>() {
            Ok(n) if n >= 1 => Ok(Target::One(n)),
            _ => Err(format!("'{a}' is not a torrent number (1, 2, ... or all)")),
        },
    }
}

fn rows(arg: Option<&&str>, what: &str) -> Result<usize, String> {
    match arg {
        None => Ok(8),
        Some(a) if a.eq_ignore_ascii_case("off") => Ok(0),
        Some(a) if a.eq_ignore_ascii_case("on") => Ok(8),
        Some(a) => a.parse().map_err(|_| format!("{what}: '{a}' is not a number of rows (or off)")),
    }
}

fn no_extra(w: &[&str], used: usize, name: &str) -> Result<(), String> {
    if w.len() > used {
        Err(format!("{name}: unexpected '{}'", w[used]))
    } else {
        Ok(())
    }
}

/// `Ok(None)` for a blank line.
pub fn parse(line: &str) -> Result<Option<Cmd>, String> {
    let w: Vec<&str> = line.split_whitespace().collect();
    let Some(first) = w.first() else { return Ok(None) };
    let name = first.to_ascii_lowercase();
    let c = match name.as_str() {
        "help" | "?" | "h" => {
            no_extra(&w, 1, "help")?;
            Cmd::Help
        }
        "quit" | "q" | "exit" => {
            no_extra(&w, 1, "quit")?;
            Cmd::Quit
        }
        "status" | "s" => {
            no_extra(&w, 1, "status")?;
            Cmd::Status
        }
        "pause" | "p" => {
            no_extra(&w, 2, "pause")?;
            Cmd::Pause(target(w.get(1))?)
        }
        "resume" | "r" => {
            no_extra(&w, 2, "resume")?;
            Cmd::Resume(target(w.get(1))?)
        }
        "down" => {
            no_extra(&w, 2, "down")?;
            Cmd::Down(rate(w.get(1), "down")?)
        }
        "up" => {
            no_extra(&w, 2, "up")?;
            Cmd::Up(rate(w.get(1), "up")?)
        }
        "peer-down" => {
            no_extra(&w, 2, "peer-down")?;
            Cmd::PeerDown(rate(w.get(1), "peer-down")?)
        }
        "peer-up" => {
            no_extra(&w, 2, "peer-up")?;
            Cmd::PeerUp(rate(w.get(1), "peer-up")?)
        }
        "add" => {
            // everything after the word, so a path with spaces works
            let rest = line.trim_start()[first.len()..].trim();
            if rest.is_empty() {
                return Err("add needs a .torrent file or a magnet link".into());
            }
            Cmd::Add(rest.trim_matches('"').to_string())
        }
        "peer" => {
            no_extra(&w, 2, "peer")?;
            let a = w.get(1).ok_or("peer needs an address, e.g. peer 10.0.0.5:6881")?;
            Cmd::Peer(a.parse().map_err(|_| format!("'{a}' is not an IP:PORT address"))?)
        }
        "view" | "v" => {
            no_extra(&w, 2, "view")?;
            match w.get(1).map(|a| a.parse::<usize>()) {
                Some(Ok(n)) if n >= 1 => Cmd::View(n),
                _ => return Err("view needs a torrent number (1, 2, ...)".into()),
            }
        }
        "peers" => {
            no_extra(&w, 2, "peers")?;
            Cmd::Peers(rows(w.get(1), "peers")?)
        }
        "map" => {
            no_extra(&w, 2, "map")?;
            Cmd::Map(rows(w.get(1), "map")?)
        }
        "seed" => {
            let kind = w.get(1).map(|k| k.to_ascii_lowercase()).ok_or("seed needs ratio, time, idle, on or off")?;
            let off = |a: Option<&&str>| a.is_some_and(|a| a.eq_ignore_ascii_case("off"));
            match kind.as_str() {
                "off" => {
                    no_extra(&w, 2, "seed off")?;
                    Cmd::Seed(SeedRule::Off)
                }
                "on" => {
                    no_extra(&w, 2, "seed on")?;
                    Cmd::Seed(SeedRule::On)
                }
                "ratio" | "time" | "idle" => {
                    no_extra(&w, 3, "seed")?;
                    let v = w.get(2);
                    if v.is_none() {
                        return Err(format!("seed {kind} needs a value or off"));
                    }
                    Cmd::Seed(match kind.as_str() {
                        "ratio" => SeedRule::Ratio(if off(v) { None } else { Some(parse_ratio(v.unwrap())?) }),
                        "time" => SeedRule::Time(if off(v) { None } else { Some(parse_duration(v.unwrap())?) }),
                        _ => SeedRule::Idle(if off(v) { None } else { Some(parse_duration(v.unwrap())?) }),
                    })
                }
                other => return Err(format!("seed: '{other}' is not ratio, time, idle, on or off")),
            }
        }
        "files" => {
            no_extra(&w, 1, "files")?;
            Cmd::Files
        }
        "priority" | "prio" => {
            no_extra(&w, 3, "priority")?;
            let (Some(list), Some(level)) = (w.get(1), w.get(2)) else {
                return Err("priority needs file numbers and skip, normal or high".into());
            };
            let level = match level.to_ascii_lowercase().as_str() {
                "skip" => Priority::Skip,
                "normal" => Priority::Normal,
                "high" => Priority::High,
                other => return Err(format!("priority: '{other}' is not skip, normal or high")),
            };
            Cmd::Priority(parse_file_list(list)?, level)
        }
        "sequential" => {
            no_extra(&w, 2, "sequential")?;
            match w.get(1).map(|a| a.to_ascii_lowercase()).as_deref() {
                Some("on") => Cmd::Sequential(true),
                Some("off") => Cmd::Sequential(false),
                _ => return Err("sequential needs on or off".into()),
            }
        }
        other => return Err(format!("unknown command '{other}' (type help)")),
    };
    Ok(Some(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> Cmd {
        parse(s).unwrap_or_else(|e| panic!("{s:?}: {e}")).unwrap()
    }
    fn err(s: &str) -> String {
        parse(s).unwrap_err()
    }

    #[test]
    fn blank_lines_are_nothing_and_names_are_case_blind() {
        assert_eq!(parse("").unwrap(), None);
        assert_eq!(parse("   \t ").unwrap(), None);
        assert_eq!(ok("HELP"), Cmd::Help);
        assert_eq!(ok("  Quit  "), Cmd::Quit);
        for q in ["q", "exit", "quit"] {
            assert_eq!(ok(q), Cmd::Quit);
        }
        assert_eq!(ok("?"), Cmd::Help);
        assert_eq!(ok("s"), Cmd::Status);
    }

    #[test]
    fn pause_and_resume_take_a_torrent_number_or_all() {
        assert_eq!(ok("pause"), Cmd::Pause(Target::All));
        assert_eq!(ok("pause all"), Cmd::Pause(Target::All));
        assert_eq!(ok("files"), Cmd::Files);
        assert_eq!(ok("priority 1,3-4 high"), Cmd::Priority(vec![0, 2, 3], Priority::High));
        assert_eq!(ok("prio 2 SKIP"), Cmd::Priority(vec![1], Priority::Skip));
        assert_eq!(ok("sequential on"), Cmd::Sequential(true));
        for bad in ["priority", "priority 1", "priority 0 skip", "priority 1 urgent", "sequential", "files 1"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(ok("p 2"), Cmd::Pause(Target::One(2)));
        assert_eq!(ok("resume ALL"), Cmd::Resume(Target::All));
        assert_eq!(ok("r 1"), Cmd::Resume(Target::One(1)));
        assert!(err("pause 0").contains("not a torrent number"));
        assert!(err("pause x").contains("'x'"));
        assert!(err("pause 1 2").contains("unexpected '2'"));
    }

    #[test]
    fn limits_take_rates_or_off() {
        assert_eq!(ok("down 2m"), Cmd::Down(Some(2 << 20)));
        assert_eq!(ok("down 500k"), Cmd::Down(Some(512_000)));
        assert_eq!(ok("up off"), Cmd::Up(None));
        assert_eq!(ok("up 0"), Cmd::Up(None), "0 means unlimited here as on the command line");
        assert_eq!(ok("peer-down unlimited"), Cmd::PeerDown(None));
        assert_eq!(ok("peer-up 64k"), Cmd::PeerUp(Some(65_536)));
        assert!(err("down").contains("needs a rate"));
        assert!(err("down fast").contains("invalid speed"));
        assert!(err("down -5").contains("invalid speed"));
        assert!(err("down 1m 2m").contains("unexpected '2m'"));
    }

    #[test]
    fn add_keeps_the_whole_rest_of_the_line() {
        assert_eq!(ok("add x.torrent"), Cmd::Add("x.torrent".into()));
        assert_eq!(ok("add C:\\My Files\\a b.torrent"), Cmd::Add("C:\\My Files\\a b.torrent".into()));
        assert_eq!(ok("add \"quoted path.torrent\""), Cmd::Add("quoted path.torrent".into()));
        assert_eq!(ok("ADD magnet:?xt=urn:btih:abc&dn=x"), Cmd::Add("magnet:?xt=urn:btih:abc&dn=x".into()));
        assert!(err("add").contains("needs a .torrent"));
        assert!(err("add   ").contains("needs a .torrent"));
    }

    #[test]
    fn peer_view_and_rows() {
        assert_eq!(ok("peer 10.0.0.5:6881"), Cmd::Peer("10.0.0.5:6881".parse().unwrap()));
        assert_eq!(ok("peer [::1]:7000"), Cmd::Peer("[::1]:7000".parse().unwrap()));
        assert!(err("peer 10.0.0.5").contains("not an IP:PORT"));
        assert!(err("peer").contains("needs an address"));
        assert_eq!(ok("view 3"), Cmd::View(3));
        assert!(err("view 0").contains("torrent number"));
        assert!(err("view").contains("torrent number"));
        assert_eq!(ok("peers 12"), Cmd::Peers(12));
        assert_eq!(ok("peers off"), Cmd::Peers(0));
        assert_eq!(ok("peers on"), Cmd::Peers(8));
        assert_eq!(ok("peers"), Cmd::Peers(8));
        assert_eq!(ok("map 0"), Cmd::Map(0));
        assert_eq!(ok("map off"), Cmd::Map(0));
        assert!(err("map wide").contains("number of rows"));
    }

    #[test]
    fn seed_rules_can_be_set_cleared_and_are_validated_like_the_flags() {
        assert_eq!(ok("seed ratio 2"), Cmd::Seed(SeedRule::Ratio(Some(2.0))));
        assert_eq!(ok("seed ratio off"), Cmd::Seed(SeedRule::Ratio(None)));
        assert_eq!(ok("seed time 1h30m"), Cmd::Seed(SeedRule::Time(Some(Duration::from_secs(5400)))));
        assert_eq!(ok("seed idle 10m"), Cmd::Seed(SeedRule::Idle(Some(Duration::from_secs(600)))));
        assert_eq!(ok("seed idle OFF"), Cmd::Seed(SeedRule::Idle(None)));
        assert_eq!(ok("seed off"), Cmd::Seed(SeedRule::Off));
        assert_eq!(ok("seed ON"), Cmd::Seed(SeedRule::On));
        assert!(err("seed").contains("needs ratio, time, idle, on or off"));
        assert!(err("seed ratio").contains("needs a value"));
        assert!(err("seed ratio 0").contains("invalid ratio"));
        assert!(err("seed time 0").contains("invalid time"));
        assert!(err("seed forever").contains("not ratio, time, idle, on or off"));
        assert!(err("seed off now").contains("unexpected 'now'"));
    }

    #[test]
    fn unknown_commands_point_at_help_and_the_help_text_names_every_command() {
        assert!(err("dance").contains("unknown command 'dance' (type help)"));
        for word in [
            "help",
            "status",
            "pause",
            "resume",
            "down",
            "up",
            "peer-down",
            "peer-up",
            "add",
            "peer",
            "view",
            "peers",
            "map",
            "seed",
            "quit",
        ] {
            assert!(HELP.contains(word), "{word} is not in the help text");
        }
    }
}
