# Changelog

Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow [SemVer](https://semver.org/) once
1.0 is out. Until then, minor versions may break the API.

## [Unreleased]

### Added
- `rustorrent create` makes a `.torrent` from a file or folder, and `rustorrent info` shows what is in a torrent or magnet
  link. Library: `rustorrent::create`, `magnet::Magnet::{of, to_uri}`.
- `--peer-retry`, `EngineConfig::peer_retry`. **Breaking:** new field on `EngineConfig`.
- `~/.rustorrent/config` is read when run in a terminal.
- **Fast resume:** a clean stop is recorded and the next start skips the full check. `EngineConfig::fast_resume`; on in
  the client (`--no-resume` disables it).
- **SOCKS5 proxy:** `EngineConfig::proxy`, `TlsConfig::proxy`, `rustorrent::proxy`, `--proxy`.
- **IP filter:** `EngineConfig::ip_filter`, `rustorrent::ipfilter`, `--ip-filter`.
- **Local peer discovery** (BEP 14), off by default: `EngineConfig::lsd`, `rustorrent::lsd`, `--lsd`.
- **BitTorrent v2** (BEP 52): v2-only torrents and `btmh` magnet links, piece layers fetched and served, hybrid torrents
  downloaded as v1. `Metainfo::{v2, info_hash_v2}`, `rustorrent::merkle`.
- **Web seeds** (BEP 19), on by default: `EngineConfig::{web_seeds, web_seeds_local}`, `--no-web-seeds`.
- **IPv6** (BEP 32), on by default: listener, uTP socket and DHT node. `EngineConfig::ipv6`,
  `Engine::{dht6, listen_addr6}`, `--no-ipv6`. Inbound connections are limited per /64.
- **Fast extension** (BEP 6) completed: allowed-fast pieces, rejected requests and `HaveNone`.
- **UPnP port mapping**, `rustorrent::upnp`, off unless asked for: `EngineConfig::upnp`, `Engine::port_mapping()`,
  CLI `--upnp`. Forwards the TCP and UDP listen ports, renews them, and removes them on a graceful shutdown.
  **Breaking:** new field on `EngineConfig`.
- **Protocol encryption (MSE/PE)**, `rustorrent::mse`, over TCP and uTP, for downloads, uploads and magnet metadata.
  `EngineConfig::encryption` and CLI `--encryption off|allow|prefer|require` (default `allow`), `PeerInfo::encrypted`,
  an `E` peer flag. No new dependency. **Breaking:** new fields on `EngineConfig` and `PeerInfo`. With encryption
  accepted, junk sent to the listening port is dropped at the handshake timeout rather than at once.
- File selection and sequential download. CLI `--list-files`, `--files`, `--skip`, `--first`, `--sequential`, and the
  commands `files`, `priority`, `sequential`. Library: `AddOptions`, `Engine::{add_torrent_with, add_magnet_with}`,
  `TorrentHandle::{files, set_file_priorities, set_sequential}`, `picker::Priority`. **Breaking:** `TorrentStats` has a new
  `torrent_size`; `bytes_total` now counts the wanted pieces; `PieceState` has a new `Skipped`; `EngineError` a new
  `Selection`.
  A skipped file is not created: its share of a piece it has in common with a wanted file is kept in
  `.<info hash>.parts` (`FileStorage::with_part_file`).
- **uTP (BEP 29)**, `rustorrent::utp`: a user-space reliable stream over UDP with LEDBAT congestion control, selective acks,
  early retransmit and a bounded receive buffer. The engine listens on it (same number as the TCP port, shared with the DHT),
  and dials TCP and uTP together, TCP getting a 750 ms head start; the first to connect wins. `EngineConfig::{utp, utp_config}`,
  `UtpMode::{Off, Auto, Only}`, `Engine::{utp_addr, utp_connections}`, `PeerInfo::utp`, `Dht::start_shared`;
  CLI `--no-utp`, `--utp-only`, a `P` peer flag and a `transport` field in the JSON peer records. New direct dependency: `socket2`
  (already in the tree through tokio) for the UDP buffer sizes.
- Graceful stop on Ctrl-C, Ctrl-Break, and on Unix `SIGTERM` and `SIGHUP`: the client prints its summary, sends each tracker
  the `stopped` announce and exits with status 128 + the signal number; a second signal quits at once. Library: `Engine::shutdown_graceful(grace)` waits (up to `grace`) for those announces,
  which plain `shutdown()` never did. Needs tokio's `signal` feature, which adds the `signal-hook-registry` crate on Unix.
- A command-line client: live dashboard (speed history, piece map, per-peer table with status flags, swarm
  availability, diagnosis), `--json` event stream, commands on standard input (pause, resume, limits, add, seed rules, ...),
  `--config FILE`, and a flag for every engine and peer setting.
- Library: `TorrentHandle::{piece_states, availability}`, `picker::{PieceState, Availability}` (distributed copies).
- Seeding policies: stop a completed torrent after a share ratio, a seeding time or an idle time (`SeedPolicy`,
  `EngineConfig::seed_policy`, `TorrentHandle::set_seed_policy`, `State::Finished`, `TorrentStats::{stop_reason, seeding_time, share_ratio}`;
  CLI `--seed-ratio`, `--seed-time`, `--seed-idle`).
- Project files: licences, contributing and security notes, architecture doc, CI workflow, task runner, bench and check scripts.

### Changed
- Connections are kept full: every address heard of is remembered and dialed as places free up, failing ones ever more
  rarely, and in a full torrent connections that move nothing make way.
- Defaults: 100 connections per torrent (was 50), 500 in all (was 200), 200 peers asked of a tracker (was 50) and 16
  magnet metadata fetchers (was 4).
- Every tracker tier is announced to, not only the first that answers; private torrents still use one at a time (BEP 27).
  `TorrentStats::tracker` sums up what the tiers said.
- The dashboard is laid out in aligned sections, wraps long messages, and shows the swarm as dots with connected seeders jumping. The peer table is now
  opt-in (`--peers N`), and only warnings are listed.
- **Breaking:** new fields on `EngineConfig`, `TlsConfig`, `Metainfo`, `FileEntry`, `Magnet`, `FileSpan` and `Layout`,
  and new `wire::Message` variants.
- **Breaking:** a completed download now keeps seeding. `--no-seed` restores exiting on completion.

### Fixed
- In endgame, a block could be asked for from more peers than `endgame_copies` while its piece was being hashed.
- The queue of requests to a peer kept growing on a slow or busy link, to a minute or more of data, because the
  round-trip time it was sized by included the wait in that queue. It is now sized to about three seconds of the
  peer's speed.
- Peers found while a torrent was full were forgotten, and a dropped one was not dialed again until a tracker or the
  DHT returned it.
- What had arrived of a piece was thrown away when its peer choked us or left.
- A magnet link gave up on a peer after one failed connection, and timed out when that was the only peer.
- With no port specified, the engine could run without uTP when the chosen TCP port was not free for UDP.
- Startup through the DHT took about 30 seconds to find the first peer.
- The "no progress" warning counted time before any peer had connected.
- A torrent was never freed after an outgoing connection, so a long-running client grew without limit.
- A torrent declaring a very large piece size could exhaust memory. Sizes above 128 MiB are refused, as are two files
  with the same path.
- Windows: names such as `NUL`, or ending in a dot or space, lost data or collided.

### Security
Found by internal review; each has a test in `tests/security.rs`.
- A peer that requested blocks without reading them could make the engine buffer hundreds of MiB.
- One address could take every connection slot. New `EngineConfig::max_inbound_per_ip` (16).
- A torrent or tracker URL could send a chosen request to a service on the local machine. Such trackers are now asked
  only when the path ends in `/announce`.
- Torrent names and tracker, DHT and router messages could carry terminal control codes or direction overrides.
- A torrent could name a file like the engine's side file for another torrent.

## [0.1.0]

Initial version, not published.

### Added
- Core: bencode, v1 metainfo, BEP 3/6/10 wire protocol, rarest-first picker with O(1) updates, file and RAM storage
  with verify-then-write and threaded recheck.
- Tokio peer sessions with an adaptive (bandwidth-delay) request window; hashing and writing off the I/O task.
- `Engine` API: add torrents and magnets, pause/resume/remove, statistics, listener.
- Trackers: HTTP, UDP (BEP 15), compact peers, multi-tracker tiers, **HTTPS** via the OS TLS stack and a private-CA option.
- DHT (BEP 5, IPv4), peer exchange (BEP 11), magnet links with metadata fetch (BEP 9), private torrents (BEP 27).
- Tit-for-tat choker with an optimistic slot; token-bucket limits per engine, per torrent and **per peer**.
- Anti-snubbing and endgame mode.
- `TorrentHandle::peers()`: per-peer statistics (rates, flags, piece counts, in-flight requests, client name, limits).
- `rustorrent` command-line downloader.

### Fixed
- Pieces released by a snub, choke, timeout or failed hash check now wake sessions that had run out of work; before, the
  last pieces of a download could wait on a dead peer's timeout.
