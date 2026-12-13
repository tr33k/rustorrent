# rustorrent

A BitTorrent engine in Rust, built on Tokio. Library first, with a CLI on top.
No `unsafe`, no C dependencies, no bundled crypto.

```text
$ rustorrent --dash -d 3m --peer 127.0.0.1:7001 demo.torrent
rustorrent 0.1.0  ·  demo.bin  ·  24.0 MiB
DOWNLOADING ██████████████▎                        38.5%  9.2 MiB / 24.0 MiB  pieces 37/96
down   2.8 MiB/s        ██  avg 3.1 MiB/s peak 3.3 MiB/s  ETA 13s (cap 3.0 MiB/s)
up         0 B/s            sent 0 B  ratio 0.00
swarm copies 1.00 (min 1 max 1, 0 unavailable)  ·  tracker -  ·  dht off
peers 1 (we unchoke 0, 0 snubbed)  ·  found via pex 0, dht 0
[·█····█·█···█·█······██·█·····███·███··█░··█·····█·█·███··█░··██····█·████·█··█···█·██·····█··██]
peer                   client             flag        down          up  have  req
127.0.0.1:7001         rustorrent 0.0.0… D--O   3.0 MiB/s       0 B/s  100%   32
flags: D downloading  d choked by it  U uploading  u we choke it  S snubbed  I incoming  O outgoing
· download is at its limit (3.2 MiB/s of 3.0 MiB/s): the cap is the bottleneck, not the swarm
```
A real capture (24 MiB over loopback from one local peer, capped at 3 MiB/s so it lasts a few seconds, `--no-color`).
The piece map fills in rarest-first order, not left to right.

> **Status: pre-1.0.** Every layer is covered by tests that talk to scripted peers and to itself over loopback.
> Real-world testing is limited to [a few short download runs](#on-a-real-swarm) of two public torrents, and it has no
> IPv6 listener.
> Read [Limitations](#limitations) before pointing it at anything you care about.

## What it does

| area | support |
|---|---|
| core | BEP 3 (peer wire, v1 metainfo, rarest-first), resume by recheck, verify-then-write, path-traversal rejection |
| transports | TCP and **uTP (BEP 29)**: LEDBAT congestion control, selective acks, on the same UDP port as the DHT. Dialed together, the first to connect wins |
| reachability | **UPnP** port forwarding on request (`--upnp`): renewed while running, removed on exit |
| encryption | MSE/PE (protocol encryption), accepted by default; prefer or require it with `--encryption` |
| peer wire extras | BEP 6 fast-extension messages (`HaveAll`/`HaveNone`/`RejectRequest`), BEP 10 extension protocol |
| trackers | BEP 3 HTTP, BEP 15 UDP, BEP 23 compact peers, BEP 12 multi-tracker tiers, **HTTPS** through the OS TLS stack |
| files | download a chosen subset, put some files first, change the choice while running, **sequential** order |
| discovery | BEP 5 DHT (IPv4), BEP 11 PEX, BEP 9 magnet links + `ut_metadata` fetch, BEP 27 private torrents |
| scheduling | adaptive per-peer request window, endgame mode, anti-snubbing, tit-for-tat choker + optimistic slot, **seed ratio / time / idle policies** |
| limits | token buckets: **per engine, per torrent, per peer**, in both directions; the tightest wins |
| observability | `TorrentStats`, per-peer `PeerInfo` (rates, flags, piece counts, client name), swarm availability, piece map; optional hot-path counters |
| client | live dashboard, JSON-lines stream, runtime commands, config file, rule-based diagnosis, a flag for every tunable |
| storage | single/multi-file on disk, RAM backend, pooled piece buffers, threaded recheck |

## Install and run

```sh
cargo build --release            # -> target/release/rustorrent
cargo install --path .           # or put it on your PATH
rustorrent --help
```

```text
rustorrent [OPTIONS] <FILE.torrent | magnet:?...>...

  -o, --output DIR                 where to save (default .)
  -d, --down-limit N   -u, --up-limit N              total speed limits; N = bytes/s, k/m/g suffix, 0 = off
      --peer-down-limit N  --peer-up-limit N         the same, per connection
  -p, --port PORT | --no-listen    incoming peers (default 6881, 0 = any free port)
      --peer IP:PORT               also dial this peer (repeatable)
      --ca-cert FILE               trust this CA for https:// trackers (repeatable; adds to system roots)
      --no-dht  --no-pex           switch those off
      --no-utp  --utp-only         TCP only / uTP only (default: both; peers that only take UDP still work)
      --list-files                 print a .torrent's numbered files and exit
      --files LIST  --skip LIST    download only these / all but these (e.g. 1,3-5)
      --first LIST                 fetch these files before the others
      --sequential                 fetch pieces in order instead of rarest first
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

**Diagnosis.** The lines under the dashboard come from `src/insight.rs`: a rulebook, not a model. Every rule looks at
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

## As a library

```rust
use rustorrent::engine::{Engine, EngineConfig};

let engine = Engine::start(EngineConfig {
    listen: Some("0.0.0.0:6881".parse()?),
    download_limit: Some(2 << 20),
    ..Default::default()
}).await?;

let t = engine.add_torrent_file("x.torrent", "downloads").await?;   // or add_magnet(uri, dir)
t.set_peer_upload_limit(Some(100 << 10));                            // every peer, now and later
t.wait_complete().await;

for p in t.peers() {                                                 // poll ~1/s for rates
    println!("{:?} {:?} {} B/s down, snubbed={}", p.addr, p.client, p.download_rate, p.snubbed);
}
```

Every layer is public and usable alone: a peer session runs over any `AsyncRead + AsyncWrite`, the picker and the disk
layer have no network in them, `bencode`/`metainfo`/`wire` are pure functions over byte slices. API docs: `cargo doc --open`.

## Choosing files

```rust
use rustorrent::engine::AddOptions;
use rustorrent::picker::Priority;

// file numbers are 0-based here (the command line counts from 1)
let how = AddOptions { only_files: vec![0, 2], first_files: vec![2], sequential: true, ..Default::default() };
let t = engine.add_torrent_with(&bytes, "downloads", how).await?;   // or add_magnet_with
for f in t.files() {
    println!("{:?} {}/{} {:?}", f.path, f.done, f.size, f.priority);
}
t.set_file_priorities(&[Priority::Normal, Priority::Skip, Priority::High])?;   // any time
t.set_sequential(false);
```

* A torrent is **complete** when every wanted file is. `bytes_total` and `bytes_done` count the wanted pieces,
  `torrent_size` the whole torrent. Wanting more puts it back to downloading. Trackers are only told `completed`
  once the whole torrent is here.
* Pieces do not line up with files. A piece that holds part of a wanted file is downloaded whole. The part that
  belongs to a skipped file is kept in a side file, `.<info hash>.parts` in the download directory, so the skipped file
  is not created. Want it later and that data moves into it; deleting the torrent with its files removes the side
  file. A skipped file that is already on disk is used as it is.
* The choice is not saved: give the same flags on the next run.
* Sequential order is for reading a file while it arrives. It is worse for the swarm than rarest first.

## Seeding policies

`SeedPolicy { ratio, time, idle }` says when a *completed* torrent stops by itself; the first rule that holds wins.
`ratio` is uploaded bytes over the size of the wanted pieces (the torrent's size when every file is wanted) (so it means the same for a torrent that was complete when added),
`time` is running time since completion, `idle` is running time since anything was last uploaded. Both clocks stand still
while the torrent is paused, and nothing applies while it is still downloading.

```rust
use rustorrent::seeding::SeedPolicy;
use std::time::Duration;

t.set_seed_policy(SeedPolicy { ratio: Some(2.0), time: Some(Duration::from_secs(48 * 3600)), idle: None });
// ... later: t.stats().state == State::Finished, stop_reason == Some(StopReason::Ratio), share_ratio, seeding_time
```

A stop is a pause that records why: sessions close, the tracker is told `stopped`, incoming peers are refused. `resume()`
starts a fresh period, so if the rule still holds (the ratio is already met) it stops again at once: relax the policy first.
Set the default for every torrent in `EngineConfig::seed_policy`; checks run every `seed_check_interval` (1 s). On the
command line any `--seed-*` option implies `--seed`, and the program exits 0 once every torrent has stopped.

## Design, in one screen

```text
                ┌────────────────────── Engine ───────────────────────┐
  .torrent ───▶ │ listener · tracker loop · DHT · PEX dialer · limits │
  magnet   ───▶ └───────┬──────────────────────────────┬──────────────┘
                        │ per torrent                  │ per connection
                ┌───────▼────────┐  shared    ┌────────▼─────────┐
                │ Torrent        │◀──────────▶│ Session (1 task) │──▶ socket
                │  Picker  (Mutex)│  atomics   │  window · snub   │
                │  Choker         │            │  endgame · limits│
                │  Disk (buffers) │            └────────┬─────────┘
                └───────┬─────────┘                     │ spawn_blocking
                        │                       ┌───────▼────────┐
                        └──────────────────────▶│ hash + write   │
                                                └────────────────┘
```

* **One task per peer, shared state behind small locks.** The picker is a `Mutex` held only for the pick itself,
  never across I/O. Everything a statistics reader or the choker needs from a session is an atomic the session stores to *when it
  changes*, so observing the swarm never blocks a transfer.
* **O(1) rarest-first.** Pieces live in availability buckets; a `Have` or a disconnect moves a piece between buckets
  without scanning. Each bucket is kept in random order so two clients behind one seed fetch *different* pieces.
* **The request window follows the link.** Per peer, a BBR-flavoured estimator (windowed-max bandwidth × min RTT)
  sizes the number of outstanding blocks. On a simulated 100 ms RTT link that was ~10× a fixed 32-block window.
* **Hash and write off the I/O thread.** Completed pieces go to `spawn_blocking` while the socket keeps being read;
  uploads are batched straight into the output buffer; piece buffers are pooled.
* **Rate limiting by back-pressure.** Uploads are paced by deferring queued requests; downloads by *not reading the
  socket*, so TCP slows the sender. Buckets may go into debt, which keeps the long-run average exact with a small burst.
* **Failure is routine.** A peer that stops answering is snubbed (requests cancelled, pieces released, one probe piece
  left), then timed out. Released pieces wake idle sessions. Endgame duplicates the last pieces across ≤ 3 peers and
  cancels the losers; a shared piece is only freed when its last holder lets go.

More in [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).

## Performance

Loopback, one seeder → one leecher, 128 MiB, RAM storage (no disk in the loop), SHA-1 verified, 8-core Windows box,
`opt-level=3` + fat LTO. Median of ≥ 9 runs; the spread is wide on a desktop OS, so read ±15 %.

| piece size | engine | raw TCP loopback (`examples/tcpceiling`, no torrent code) |
|---|---|---|
| 256 KiB | ~1.0 GB/s | 1.2 – 2.3 GB/s depending on chunk size |
| 16 KiB | ~0.57 GB/s | ~1.2 GB/s (16 KiB chunks) |

What this does and does not show: it measures protocol overhead, framing, hashing and scheduling cost in-process. It does
**not** say anything about disks, real RTTs, lossy links or swarm behaviour, and it is a different thing from beating
another client on the internet. Reproduce and compare your own before/after:

```sh
scripts/bench.sh                                   # median MB/s, both piece sizes
RUNS=21 scripts/bench.sh "128 256 1 32 4"
DELAY_MS=20 BUF_KB=2048 cargo run --release --example loopback -- 128 256 1   # 40 ms RTT
cargo run --release --features stats --example loopback -- 128 256 1          # hot-path counters
```

Socket buffer sizes are the caller's job (≈ 1 MiB gave tighter, higher throughput with deep windows; use more on long fat links).

### On a real swarm

The Debian 13.8.0 netinst torrent (758 MiB, 3032 pieces) on one Windows machine and home connection, default settings,
one run of each build, stopped part way:

| | TCP only | with uTP | with uTP and the DHT startup fix |
|---|---|---|---|
| run length | 120 s | 120 s | 30 s |
| first data after | 28 s | 32 s | about 5 s |
| peers once settled | 5 | 7 | 12 |
| most peers at once | 8 | 18, briefly | 13 |
| downloaded | 231 MiB | 226 MiB | 86 MiB |
| average speed | 1.92 MiB/s | 1.89 MiB/s | 2.85 MiB/s |
| peak speed | 4.5 MiB/s | 5.4 MiB/s | 4.8 MiB/s |
| wasted data | 0 | 0 | 0 |
| peers over uTP | (not built) | 1 (about 6 MiB) | 0 |

Read it with care:

* These are single runs at different times of day against a changing swarm. A difference of a few peers can be chance.
* The runs differ in length, so the averages are not directly comparable. A 30 s average is also shaped by how fast it
  starts. The peaks are similar; there is no evidence that the transfer itself became faster.
* uTP did not noticeably raise the peer count or the speed here. It did interoperate with another client.
* The torrent's tracker timed out in the two 120 s runs, so peers came from the DHT and, possibly, peer exchange.
* Nothing was uploaded in any of these runs (see **Seeding** below).

Lookups alone against the public DHT (six tries, no download) returned the first peer address after 2.4 – 4.7 s.

**File selection and sequential order** (one run each, later and on different code from the table above):

* *Sintel* (11 files, 123 MiB, nearly all of it the film). With the film skipped, the other ten files arrived in about
  6 s and the film was not created; its 136 kB share of the pieces it has in common with its neighbours sat in the
  `.parts` file. Adding it mid-run moved that data into the film, removed the side file and finished the torrent about
  48 s later. A fresh engine with no peers then rechecked all 987 pieces from disk.
* Debian netinst, sequential, stopped after 60 s (184 MiB): 735 pieces held, the furthest of them number 771. The
  gaps behind the furthest piece never exceeded a few dozen pieces in the samples (every 2 s).

**Encryption** (one run): Debian netinst with `--encryption require`, stopped after 60 s (182 MiB). All connections
were encrypted, and 10 peers sent data: qBittorrent 4.5.5 to 5.3.1 and Deluge 2.1.1. All were connections we opened.

**Seeding**: a local qBittorrent 5.1.4 downloaded two generated 200 MiB files from this client, one with default
settings and one with `--encryption require`; both copies matched byte for byte. That was over loopback only. In the one
internet run, seeding *Sintel* for 10 minutes, no peer asked for anything.

**Robustness** (on this Windows machine, loopback only):

* Every reader of outside data is fuzzed by mutating valid input (`tests/fuzz.rs`, plus tests beside the private
  readers). This is random mutation, not coverage-guided fuzzing, and there has been no security review.
* `tests/hostile.rs` throws junk connections, junk packets and lying trackers at a running engine, then checks that it
  still serves an honest peer.
* A 10-minute run of 25,134 small downloads against one seeder held about 128 MB and 412 handles throughout, with no
  corrupt or stuck download.

## Tests

```sh
cargo test                       # the whole suite, about a minute
cargo test --no-default-features # without HTTPS
scripts/check.sh                 # exactly what CI runs
```

Unit tests cover the parsers and the data structures (the picker is checked against a brute-force reference model under
random churn). Integration tests run real engines against each other over loopback and against **scripted raw-wire peers**
that can go quiet, corrupt data, hang up or answer slowly on command, which is how snubbing, endgame and
hash-failure recovery are exercised deterministically. HTTPS tests use throw-away certificates in `tests/fixtures`.

Behavioural tests are *mutation-checked by hand*: before a feature is called done, the guarded line is deliberately broken
and the suite must go red. Some of those checks found weak tests; two found real bugs. See
[CONTRIBUTING.md](CONTRIBUTING.md).

## Security

The client reads data chosen by strangers. It has had one internal review and the tests described under **Tests**,
but **no independent audit**. Known and accepted for now:

* A torrent writes to the names it declares inside the download folder, replacing files already there, and
  "remove with files" deletes them. Use a folder of its own.
* Peers, trackers and the DHT can make the client connect to any address, including ones on your local network.
  Only tracker requests to this machine and its link are restricted.
* uTP and the DHT use UDP, where the source address can be forged: forged uTP openings can occupy connection slots
  for a few seconds, and DHT replies are larger than the queries, with no rate limit.
* Encryption hides the protocol and authenticates nobody. Peers see your IP address.
* Downloaded files are not marked as coming from the internet, so Windows will not warn before running them.

## Limitations

* **uTP** is new. It is tested over loopback through a lossy/reordering/delaying UDP proxy, and has downloaded from
  one other client on the [real swarm](#on-a-real-swarm), nothing more. It does not
  pace its packets (a window-sized burst can overflow a small OS buffer, which is why the socket asks for a big OS buffer, `socket_buffer`, 1 MiB by default), has no
  path-MTU discovery (fixed 1400-byte packets), and stalls at 20% loss or worse (15% works, slowly). Its UDP socket is
  IPv4 only, so IPv6 peers are TCP. In the dashboard a `P` flag marks a uTP peer.
* **No IPv6 listener** and **no BEP 32** DHT. DHT node ids are not IP-bound (no BEP 42), the routing
  table is 160 fixed buckets (no splitting) and is not persisted (`Dht::nodes()` lets you save it).
* **v1 metainfo only** (no BitTorrent v2 / hybrid hashes). No web seeds.
* **UPnP** has worked against a pretend router only: the one real router tried never answered, so no mapping has been
  made on real hardware. There is no NAT-PMP or PCP, and it searches from the
  interface that holds the default route, which with a full-tunnel VPN is not the one facing your router. If the client is killed, a mapping
  expires after an hour, or stays on a router that only grants permanent ones. Stopping it normally removes it.
* **Encryption is obfuscation, not privacy.** MSE/PE uses RC4 and authenticates nobody. It gets past simple protocol
  filtering and lets you talk to peers that insist on it; your address stays visible to peers, trackers and the DHT,
  and tracker and DHT traffic is not covered (trackers are not told that we support it). Connections we
  open have [worked against other clients](#on-a-real-swarm); connections other clients open to us have only been
  tested against ourselves and a test peer.
* Fast-extension `SuggestPiece` / `AllowedFast` are parsed and ignored. A `Cancel` from a peer is ignored too: uploads
  already queued are still sent.
* A snubbed peer still pins one probe piece until the request timeout; endgame covers the *last* pieces, not the middle.
* The Linux (OpenSSL) and macOS (Security.framework) HTTPS paths have not been compiled or run by the author; CI is
  there to find out. The author's development toolchain is `windows-gnu`.
* The diagnosis is a rulebook with fixed thresholds, not a model: it can miss a problem and its wording is only as good
  as the numbers behind it. Dashboard rendering on Windows depends on the terminal (see the table); `--dash` forces it.
* Seeding rules stop a torrent; they do not schedule, queue or rotate torrents. Ratio is uploaded bytes over the wanted size,
  not over bytes downloaded, and counts payload only (no protocol overhead).
* Controlled throughput figures are loopback; the [real-swarm runs](#on-a-real-swarm) are too few to be a benchmark.

Roadmap: DHT hardening (BEP 42), IPv6, uTP pacing and MTU discovery, v2 hashes, io_uring/IOCP file I/O.

## Build notes

* `tokio` is pinned (`=1.43.1`) and `schannel` to `=0.1.27` because newer releases need `dlltool` and an assembler on the
  `windows-gnu` toolchain. On MSVC, Linux or macOS you can drop both pins.
* No MSRV is established: it is developed and tested on current stable only, and uses recent std APIs (`Option::is_none_or`,
  `is_multiple_of`). Use a current toolchain.
* The `stats` feature counts hot-path events; off by default so release builds pay nothing.
* `https` (default) uses the OS TLS stack; `--no-default-features` removes it and `https://` trackers are reported as unsupported.

## Contributing, security, license

Patches welcome: read [CONTRIBUTING.md](CONTRIBUTING.md) first. Security reports: [SECURITY.md](SECURITY.md).
Changes by version: [CHANGELOG.md](CHANGELOG.md).

Licensed under either of [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option. Unless you state otherwise,
any contribution you submit is dual-licensed as above, with no additional terms.
