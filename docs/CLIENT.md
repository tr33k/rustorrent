# Client Reference

[README](../README.md) · [Wiki](https://github.com/tr33k/rustorrent/wiki)

rustorrent downloads the torrents it is given, shows their progress, and then seeds them.

## Contents

- [Command line](#command-line)
- [Making and inspecting torrents](#making-and-inspecting-torrents)
- [Options](#options)
- [Configuration file](#configuration-file)
- [Display modes](#display-modes)
- [Runtime commands](#runtime-commands)
- [JSON output](#json-output)
- [Resume, proxy and IP filter](#resume-proxy-and-ip-filter)

## Command line

```text
rustorrent [OPTIONS] <FILE.torrent | magnet:?...>...
rustorrent create [OPTIONS] <FILE or FOLDER>
rustorrent info <FILE.torrent | magnet:?...>...
```

```sh
rustorrent "magnet:?xt=urn:btih:..."                             # download a magnet link, then seed
rustorrent --list-files x.torrent                                # show the files
rustorrent --ui plain --files 2,4-6 --first 2 x.torrent          # selected files, file 2 first
rustorrent --ui plain --sequential -o ~/video x.torrent          # in order, for playback
rustorrent --ui plain -d 2m --peer-down-limit 500k a.torrent     # speed limits
rustorrent --ui plain --seed-ratio 2 --seed-time 48h x.torrent   # seed until either rule is met
```

A download that completes keeps seeding until you quit (type `quit` and press Enter, or press
Ctrl-C). Use `--no-seed` in scripts that expect the program to exit, or a seeding rule to stop later.

Several torrents share the speed limits. Closed output pipes do not stop a download.

### Exit status

| Code | Meaning |
|---|---|
| 0 | Everything completed |
| 1 | Something failed |
| 2 | Wrong usage |
| 128 + n | Stopped by signal n: 130 (Ctrl-C), 143 (`SIGTERM`), 129 (`SIGHUP`) |

A stop signal (Ctrl-C and Ctrl-Break everywhere, `SIGTERM` and `SIGHUP` on Unix) stops cleanly: the client prints a
summary, tells each tracker that it is leaving (at most 5 seconds) and exits. A second signal quits at once. Closing a
Windows console window, logging off and shutting down are not covered, because Windows ends the process immediately.

## Making and inspecting torrents

```sh
rustorrent create -t udp://tracker.example:6969 -t https://other.example/announce my-folder
rustorrent info my-folder.torrent
```

`create` hashes a file or a folder and writes `<name>.torrent` in the current directory, then prints the info hash, the
magnet link and the command that seeds it. An existing file is never overwritten. Links inside the folder are not
followed.

| Option | Description |
|---|---|
| `-t`, `--tracker URL` | `http`, `https` or `udp` tracker (repeatable; each gets a tier of its own) |
| `-w`, `--web-seed URL` | A web server that has the files (repeatable) |
| `-o`, `--output FILE` | Where to write the torrent |
| `--comment TEXT` | A note carried in the torrent |
| `--private` | Peers come from the trackers only (BEP 27) |
| `--piece-size N` | A power of two from `16k` to `128m`; chosen from the size by default |

`info` shows a torrent's name, hashes, size, trackers, files and magnet link without joining the swarm. Given a magnet
link, it shows what the link says.

## Options

`rustorrent --help` lists every option, including engine tuning. The common ones:

### Transfer

| Option | Description |
|---|---|
| `-o`, `--output DIR` | Where to save |
| `-d`, `--down-limit N`, `-u`, `--up-limit N` | Total speed limits in bytes per second, with `k`, `m` or `g`; `0` is unlimited |
| `--peer-down-limit N`, `--peer-up-limit N` | The same, for each connection |

### Network

| Option | Description |
|---|---|
| `-p`, `--port PORT`, `--no-listen` | Incoming peers (default 6881; `0` picks a free port) |
| `--peer IP:PORT` | Also connect to this peer (repeatable) |
| `--no-dht`, `--no-pex`, `--no-web-seeds` | Disable a source of peers or data |
| `--lsd` | Find peers on the local network |
| `--no-utp`, `--utp-only`, `--no-ipv6` | Restrict transports |
| `--upnp` | Ask the router to forward the ports |
| `--max-peers N`, `--max-connections N` | Connections for one torrent (100) and in all (500) |
| `--peer-retry T` | Wait before dialing a peer again (`10s`), longer after each failure |

Every address heard of is kept, and connections are filled from that list as places free up. A peer that cannot be
reached waits longer each time; one that traded is asked back soon. When a torrent is full and others are waiting,
connections that have moved nothing lately make way, and a seeding torrent lets other seeds go. Every tracker tier is
announced to, except for private torrents, which use one tracker at a time (BEP 27).

### Privacy and security

| Option | Description |
|---|---|
| `--encryption MODE` | `off`, `allow` (default), `prefer` or `require` |
| `--proxy URL` | `socks5://[user:password@]host:port` for every connection |
| `--ip-filter FILE` | Refuse peers in a blocklist |
| `--ca-cert FILE` | Also trust this certificate authority for HTTPS trackers (repeatable) |

### Files

| Option | Description |
|---|---|
| `--list-files` | Print the numbered files of a `.torrent` and exit (`info` shows more) |
| `--files LIST`, `--skip LIST` | Download only these, or all but these (for example `1,3-5`) |
| `--first LIST` | Fetch these files first |
| `--sequential` | Fetch pieces in order |
| `--no-resume` | Check every file at start-up |

### Seeding

| Option | Description |
|---|---|
| `--seed` | Keep seeding after completion (default) |
| `--no-seed` | Exit as soon as the download completes |
| `--seed-ratio R` | Stop after uploading R times the torrent's size |
| `--seed-time T` | Stop after seeding for T (`30s`, `45m`, `12h`, `2d`, `1h30m`) |
| `--seed-idle T` | Stop after nothing has been uploaded for T |

## Configuration file

`--config FILE` reads one `name` or `name = value` per line, using the option names without dashes. `#` starts a comment,
and `torrent = x.torrent` adds an input. Command-line options come after the file and take precedence. In a terminal,
`~/.rustorrent/config` is read automatically.

```ini
output = /data/downloads
down-limit = 8m
seed-ratio = 2
no-dht
peer = 10.0.0.5:51413
```

## Display modes

`--ui` (or `--dash`, `--plain`, `--json`) selects the output.

| Mode | Output | Chosen by `auto` |
|---|---|---|
| `dash` | Live dashboard: progress, speed history, swarm health, piece map, peer table, diagnosis | On a terminal that understands ANSI (on Windows: Windows Terminal, ConEmu, VS Code, or when `TERM` is set) |
| `plain` | One status line, plus events as they happen | Otherwise |
| `json` | One JSON object per line | Never |

`--no-color` (or the `NO_COLOR` variable) removes colours. `--width`, `--peers N` and `--map-rows N` shape the dashboard.

### Reading the dashboard

The swarm is drawn as dots: `●` a connected seeder (it jumps), `○` another connected peer, `·` a peer the tracker knows
of that is not connected. Only warnings are listed under it. `--peers N` adds a peer table.

The peer table's flag column has six positions:

| Flag | Meaning |
|---|---|
| `D` / `d` | Downloading from the peer / we want data but it is choking us |
| `U` / `u` | Uploading to the peer / it wants data and we are choking it |
| `S` | Snubbed |
| `I` / `O` | Incoming / outgoing connection |
| `P` | uTP |
| `E` | Encrypted |

In the piece map each cell stands for a run of pieces: `█` complete, `▓` at least half, `▒` some, `░` being fetched,
`·` nothing, `-` not wanted. *Swarm copies* is the number of whole copies held by connected peers, plus the fraction of
pieces held one more time. Below 1.00, some piece is currently unavailable.

### Diagnosis

The messages below the dashboard come from a fixed set of rules in [`src/insight.rs`](../src/insight.rs).

| Message | Condition |
|---|---|
| No peers, with a reason | None after 20 seconds: tracker error, peers returned but none connected, no seeders, or an empty DHT |
| All peers are choking us | Every peer still chokes us after 45 seconds |
| Every peer is snubbed | All stopped delivering after unchoking us |
| No progress | No new data for 30 seconds while connected |
| Pieces held by no peer | After 20 seconds, once peers have announced their pieces |
| At its limit | Speed within 10% of a configured limit |
| Endgame, dominant peer, duplicate data | Endgame active; one peer supplies 80% or more; over 5% fetched twice |
| Port probably unreachable | No incoming connection after 150 seconds |
| Seeding with nobody to serve | No peers, or none wants anything we have |

Each warning is printed once when it appears, and as a `note` record in JSON mode.

## Runtime commands

Commands can be typed or piped on standard input. `--no-input` disables this.

| Command | Action |
|---|---|
| `help`, `status`, `quit` | List commands, summarise, stop |
| `pause [N\|all]`, `resume [N\|all]` | Stop or start torrents |
| `down RATE\|off`, `up RATE\|off`, `peer-down RATE\|off`, `peer-up RATE\|off` | Change speed limits |
| `add FILE\|magnet:?...`, `peer IP:PORT` | Add a torrent or a peer |
| `view N`, `peers N\|off`, `map N\|off` | Change what the dashboard shows |
| `files`, `priority LIST skip\|normal\|high`, `sequential on\|off` | Manage files |
| `seed ratio\|time\|idle VALUE\|off`, `seed on`, `seed off` | Change seeding rules |

## JSON output

Every record has `t` (seconds since start) and `event`.

| Event | Fields |
|---|---|
| `listening` | `port` |
| `added` | `name`, `info_hash`, `bytes`, `pieces` |
| `stats` | Once a second per torrent: `state`, `pieces_have`, `pieces_total`, `bytes_done`, `bytes_total`, `torrent_size`, `downloaded`, `uploaded`, `download_rate`, `upload_rate`, `peers`, `peers_unchoked`, `peers_snubbed`, `share_ratio`, `copies`, `unavailable_pieces`, `endgame`, `wasted`, `eta_secs`, `insights` |
| `peer` | Every 5 seconds per peer: `torrent`, `addr`, `client`, `flags`, rates, totals, `progress`, `in_flight` |
| `note` | `torrent`, `level`, `text` |
| `finished`, `stopped`, `error` | Completion, a seeding rule being met, or a failure |
| `command` | Reply to a command: `ok`, `message` |
| `summary` | At exit: totals, average and peak speed, peak peers, `wasted` |

`copies` and `unavailable_pieces` describe what connected peers hold, not whether your own copy is complete.

## Resume, proxy and IP filter

**Fast resume.** A clean stop writes `.<info hash>.resume` beside the download. The next start trusts it if every file
still has the same size and modification time. It is used once: after a crash, every file is checked. `--no-resume`
always checks.

**Proxy.** With `--proxy`, peers, HTTP(S) trackers and web seeds are reached through the SOCKS5 proxy, which also resolves
their names. What cannot go through it is disabled: incoming connections, uTP, the DHT, UDP trackers, local discovery and
UPnP. A magnet link therefore needs an HTTP(S) tracker. A password on the command line is visible to other programs; use
the configuration file instead.

**IP filter.** One entry per line: an address, `address/bits`, `from-to`, or a PeerGuardian or eMule blocklist line. The
client does not start if a line cannot be read.
