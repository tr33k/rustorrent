# The command-line client

[← README](../README.md)

## The interactive client

Run `rustorrent` in a terminal. Nothing needs setting up.

| key | does |
|---|---|
| `a` or Enter | add: paste a magnet link, or type or drag in the path of a `.torrent`, then Enter (Esc cancels) |
| `↑` `↓` or `k` `j` | select |
| `p` or space | pause or resume; retries a torrent that failed |
| `d` | remove: then `y` keeps the files, `f` deletes them |
| `q` | quit |

Downloads go to your Downloads folder (`-o` changes that) and keep seeding while the client is open. Torrents are
remembered in `~/.rustorrent/session` (`RUSTORRENT_HOME` moves it). Options you always want go in
`~/.rustorrent/config`, one per line, for example `down-limit = 2m`. Only one client runs per home folder.

Piped, or with `--ui`, `--quiet` or `--no-input`, it behaves as a one-off command: download what it is given, then exit.

## Options

```text
rustorrent [OPTIONS] <FILE.torrent | magnet:?...>...

  -o, --output DIR                 where to save (default .)
  -d, --down-limit N   -u, --up-limit N              total speed limits; N = bytes/s, k/m/g suffix, 0 = off
      --peer-down-limit N  --peer-up-limit N         the same, per connection
  -p, --port PORT | --no-listen    incoming peers (default 6881, 0 = any free port)
      --peer IP:PORT               also dial this peer (repeatable)
      --ca-cert FILE               trust this CA for https:// trackers (repeatable; adds to system roots)
      --no-dht  --no-pex           switch those off
      --no-ipv6                    IPv4 only: no IPv6 listener or DHT
      --no-web-seeds               ignore the web servers a torrent lists
      --no-utp  --utp-only         TCP only / uTP only (default: both; peers that only take UDP still work)
      --list-files                 print a .torrent's numbered files and exit
      --files LIST  --skip LIST    download only these / all but these (e.g. 1,3-5)
      --first LIST                 fetch these files before the others
      --sequential                 fetch pieces in order instead of rarest first
      --lsd                        find peers on your own network (off by default)
      --proxy <URL>                socks5://[user:password@]host:port for every connection
      --ip-filter <FILE>           refuse peers listed in a blocklist
      --no-resume                  check every file at start-up
      --upnp                       ask the router to forward our ports (off by default)
      --encryption MODE            off, allow (default), prefer, require
      --seed                       keep seeding after completion, until interrupted
      --seed-ratio R               stop after uploading R x the torrent's size (2, 1.5, ...)
      --seed-time T                stop after seeding for T (30s, 45m, 12h, 2d, 1h30m)
      --seed-idle T                stop after nothing was uploaded for T
  -q, --quiet                      errors only
      --ui auto|dash|plain|json    how to show it (see below)       --config FILE   read options from a file
```

Exit status `0` all done, `1` something failed, `2` bad usage, `128 + n` when stopped by signal `n` (`130` Ctrl-C, `143` `SIGTERM`, `129` `SIGHUP`). Several torrents share the limits. Output errors (closed
pipe) never stop a download. A stop signal (Ctrl-C and Ctrl-Break everywhere, plus `SIGTERM` and `SIGHUP` on Unix) stops cleanly: it prints the summary, tells each tracker we are leaving (`stopped`, at most 5 s), then exits;
a second signal quits at once. Closing a Windows console window, logging off and shutting down are not covered: Windows ends the process the instant those handlers return, so there is no time to talk to trackers. Only verified pieces are ever kept, so the next run rechecks and resumes. The options above are the common ones; `--help` lists the rest (tuning, output, config) and
[The client](#the-client) explains the displays, commands and JSON stream.

```sh
rustorrent magnet:?xt=urn:btih:...                         # metadata from the swarm (DHT, tr=, x.pe=)
rustorrent --list-files x.torrent                          # what is in it?
rustorrent --files 2,4-6 --first 2 x.torrent               # only those, file 2 before the rest
rustorrent --sequential -o ~/video x.torrent               # play it while it arrives
rustorrent -d 2m --peer-down-limit 500k a.torrent b.torrent
rustorrent --no-dht --no-pex --peer 10.0.0.5:51413 x.torrent    # a private, hand-fed swarm
rustorrent --seed-ratio 2 --seed-time 48h x.torrent             # seed to 2.0 or two days, whichever comes first
rustorrent --ca-cert myca.pem https://tracker.internal/...      # the tracker's own CA
```

## Restarting, proxies and blocklists

**Fast resume.** A clean stop writes `.<info hash>.resume` beside the download. The next start trusts it if every file
still has the same size and modification time, so nothing is hashed again. It is used once: after a crash or a kill,
everything is checked. `--no-resume` always checks.

**`--proxy`.** Peers, HTTP(S) trackers and web seeds are reached through the SOCKS5 proxy, which also resolves their
names. What cannot go through it is switched off: incoming connections, uTP, the DHT, UDP trackers, local discovery and
UPnP. A magnet link therefore needs an HTTP(S) tracker. A password given on the command line is visible to other
programs on this machine; the config file avoids that.

**`--ip-filter`.** One entry per line: an address, `address/bits`, `from-to`, or a PeerGuardian or eMule blocklist
line. The client does not start if a line cannot be read.

## The client

Three displays, chosen with `--ui` (or `--dash`, `--plain`, `--json`):

| mode | what you get | when |
|---|---|---|
| `dash` | a live dashboard: progress, speed history sparklines, swarm health, piece map, peer table, diagnosis | `auto` picks it on a terminal that understands ANSI (Unix terminals; on Windows only Windows Terminal, ConEmu, VS Code or anything that sets `TERM`) |
| `plain` | one rewritten status line on a terminal (a line every 5 s when piped) plus events as they happen: `added`, `finished`, `stopped seeding`, warnings | everything else |
| `json` | one JSON object per line, nothing else on stdout | scripts, dashboards, `jq` |

Colours follow `--no-color` and the `NO_COLOR` convention. `--width`, `--peers N` and `--map-rows N` shape the dashboard.

**Reading the dashboard.** The peer table's `flag` column is six characters: `D` we are downloading from it, `d` we want
data but it chokes us; `U` we are uploading to it, `u` it wants data and we choke it; `S` snubbed; `I`/`O` it connected to
us / we dialled it; `P` uTP; `E` encrypted. The piece map draws the torrent in cells, each standing for a run of pieces: `█` all there, `▓` at
least half, `▒` some, `░` none yet but being fetched, `·` nothing, `-` not wanted. `swarm copies` is *distributed copies*: the whole copies
of the torrent that the **connected** peers hold between them, plus the fraction of pieces held one more time
(3.40 = every piece has three holders and 40 % have a fourth). Below 1.00 some piece is currently nowhere to be had.
The ETA uses a smoothed speed (so it does not jump) and shows `--` when nothing is arriving.

**Diagnosis.** The lines under the dashboard come from [`src/insight.rs`](../src/insight.rs): a rulebook, not a model. Every rule looks at
numbers the engine already reports and says what they mean and what to try. Thresholds are constants at the top of the file.

| says | when |
|---|---|
| no peers, and why | after 20 s with none: the tracker's error, "returned N peers but none connected" (firewall/NAT/VPN), 0 seeders, DHT empty (UDP blocked), or nowhere left to look |
| all peers are choking us | 45 s in, every peer chokes us (notes a very low upload cap, since peers reward uploaders) |
| every peer is snubbed | all of them stopped delivering after unchoking us |
| no progress for Ns | 30 s without a new byte while peers are connected |
| N pieces held by no connected peer | after 20 s, once peers have announced pieces; shows the copy count |
| at its limit | the speed is within 10 % of the tightest configured cap |
| endgame / one peer supplies N % / N fetched twice | endgame active; one peer ≥ 80 % of the speed with ≥ 3 peers; duplicates over 5 % of the traffic and over 1 MiB |
| port probably unreachable | 150 s in, we listen, peers are connected, none ever connected to us |
| seeding but nobody connected / nobody wants anything | seeding with no peers after 20 s; or nothing uploading because no connected peer wants anything we have |

A warning is printed once when it appears (not once a second), and appears in the `json` stream as a `note` event.

**Commands.** While it runs, type on standard input (or pipe them in): `help`, `status`, `pause [N|all]`, `resume [N|all]`,
`down RATE|off`, `up RATE|off`, `peer-down RATE|off`, `peer-up RATE|off`, `add FILE|magnet:?...`, `peer IP:PORT`, `view N`,
`peers N|off`, `map N|off`, `files`, `priority LIST skip|normal|high`, `sequential on|off`, `seed ratio|time|idle VALUE|off`, `seed on`, `seed off`, `quit`. `--no-input` turns this off.
A `seed ...` rule typed while downloading also keeps the client running after completion.

**Config file.** `--config FILE` reads one `name` or `name = value` per line (the flag names without dashes, `#` comments,
`torrent = x.torrent` adds an input). Command-line options come after the file and win.

```text
# ~/.config/rustorrent.conf
output = /data/dl
down-limit = 8m
seed-ratio = 2
no-dht
peer = 10.0.0.5:51413
```

**JSON events.** Every record has `t` (seconds since start) and `event`:

| event | fields |
|---|---|
| `listening` | `port` |
| `added` | `name`, `info_hash`, `bytes`, `pieces` |
| `stats` | once a second per torrent: `state`, `pieces_have/total`, `bytes_done/total`, `torrent_size`, `downloaded`, `uploaded`, `download_rate`, `upload_rate`, `peers`, `peers_unchoked`, `peers_snubbed`, `share_ratio`, `copies`, `unavailable_pieces`, `endgame`, `wasted`, `eta_secs` (or `null`), `insights` |
| `peer` | every 5 s per connected peer: `torrent`, `addr`, `client`, `flags`, rates, totals, `progress`, `in_flight` |
| `note` | `torrent`, `level`, `text`: a warning, when it first appears |
| `finished`, `stopped`, `error` | completion, a seeding rule firing (`reason`, `share_ratio`, `uploaded`, `seeding_secs`), a failed torrent |
| `command` | the reply to something typed: `ok`, `message` |
| `summary` | at exit, per torrent: totals, average and peak speed, peak peers, `wasted` |

`copies` and `unavailable_pieces` describe what *connected peers* hold, so on a seeding torrent they say how much of it
the peers have, not whether it is complete.

**Tuning.** Every engine and peer setting that matters has a flag (`--max-peers`, `--pipeline`, `--unchoke-slots`,
`--snub-timeout`, `--no-endgame`, `--dht-bootstrap`, ... see `--help`); durations take `500ms`, `30s`, `45m`, `12h`, `2d`.
Only a handful of internals are library-only: the DHT node id, the DHT's stored-hash cap and maintenance period, and the
peer tick.
