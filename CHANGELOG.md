# Changelog

Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow [SemVer](https://semver.org/) once
1.0 is out. Until then, minor versions may break the API.

## [Unreleased]

### Fixed
- With no port specified, the engine could end up without uTP when the system's TCP port was not free for UDP.

### Client features
- **Interactive client by default**: `rustorrent` in a terminal opens a list of torrents driven by single keys,
  remembered between runs, saving to the Downloads folder, with `~/.rustorrent/config` for standing options.
  New dependency: `console` (and `encode_unicode` on Windows). Scripts and pipes behave as before.
- **Fast resume**: a clean stop is recorded and the next start skips the full check. `EngineConfig::fast_resume`;
  on in the CLI (`--no-resume` to turn off).
- **SOCKS5 proxy**: `EngineConfig::proxy`, `TlsConfig::proxy`, `rustorrent::proxy`, CLI `--proxy`.
- **IP filter**: `EngineConfig::ip_filter`, `rustorrent::ipfilter`, CLI `--ip-filter`.
- **Local peer discovery** (BEP 14), off by default: `EngineConfig::lsd`, `rustorrent::lsd`, CLI `--lsd`.
- **Breaking:** new fields on `EngineConfig` and `TlsConfig`.

### Protocol support
- **BitTorrent v2** (BEP 52): v2-only torrents and `btmh` magnet links, piece layers fetched and served with the hash
  messages, hybrid torrents (as v1, with padding files kept off the disk). `Metainfo::{v2, info_hash_v2}`,
  `rustorrent::merkle`. No new dependency. **Breaking:** new fields on `Metainfo`, `FileEntry`, `Magnet`, `FileSpan`
  and `Layout`, new `wire::Message` variants.
- **Web seeds** (BEP 19), on by default, from `url-list` and magnet `ws=`. `EngineConfig::{web_seeds, web_seeds_local}`,
  CLI `--no-web-seeds`. **Breaking:** new fields on `EngineConfig` and `Metainfo`.
- **IPv6** (BEP 32): a second listener, uTP socket and DHT node. `EngineConfig::ipv6` (on by default),
  `Engine::{dht6, listen_addr6}`, CLI `--no-ipv6`. Inbound connections are limited per IPv6 /64.
- **Fast extension** (BEP 6) completed: allowed-fast pieces are granted and used, refused requests are retried
  elsewhere, and an empty client says `HaveNone`.

### Security
Found by an internal review; each has a test in `tests/security.rs`.
- A peer that requested blocks and never read them made us buffer hundreds of MiB (375 MiB in the test) and kept
  its slot for good. Blocks are now read 1 MiB at a time, and a write that stalls past `idle_timeout` ends the peer.
- One address could take every connection slot. New `EngineConfig::max_inbound_per_ip` (16). **Breaking:** new field.
- A torrent or tracker URL could send a request of its choosing to a service on this machine. Loopback and
  link-local trackers are now asked only when the path ends in `/announce`.
- Torrent names and tracker, DHT and router messages could carry terminal control codes or direction overrides.
- A torrent could name a file like the engine's own side file for another torrent.

### Fixed
- Slow startup through the DHT (about 30 s to the first peer). A lookup made while still joining returned nothing and
  was retried 20 s later; it now waits briefly for the table to fill. Queries to dead nodes no longer block the next
  ones, and peers are dialed as nodes report them (`Dht::{get_peers_streaming, announce_streaming}`).
- The "no progress" warning counted from when the torrent was added, so it fired as soon as the first peers arrived.
  It now counts only time with peers connected.

### Fixed
- **A torrent was never freed after an outgoing connection**: removing it left its files open and its buffers
  allocated, so a long-running client grew without limit.
- A torrent declaring an enormous piece size could exhaust memory. Sizes above 128 MiB
  (`metainfo::MAX_PIECE_LENGTH`) are now refused, as are two files with the same path.
- Windows: names such as `NUL`, or ending in a dot or space, lost data or collided. They are now rewritten.

### Added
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
- A full-featured client: live dashboard (speed history, piece map, per-peer table with status flags, swarm
  availability, diagnosis), `--json` event stream, commands on standard input (pause, resume, limits, add, seed rules, ...),
  `--config FILE`, and a flag for every engine and peer setting.
- Library: `TorrentHandle::{piece_states, availability}`, `picker::{PieceState, Availability}` (distributed copies).
- Seeding policies: stop a completed torrent after a share ratio, a seeding time or an idle time (`SeedPolicy`,
  `EngineConfig::seed_policy`, `TorrentHandle::set_seed_policy`, `State::Finished`, `TorrentStats::{stop_reason, seeding_time, share_ratio}`;
  CLI `--seed-ratio`, `--seed-time`, `--seed-idle`).
- Open-source scaffolding: licences, contributing and security notes, architecture doc, CI workflow, task runner, bench and check scripts.

## [0.1.0]

First version with everything below. Nothing was published before it.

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
