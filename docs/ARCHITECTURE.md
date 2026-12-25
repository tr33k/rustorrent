# Architecture

[README](../README.md)

The design of rustorrent, for people who want to change it.

## Module map

```text
bencode ─▶ metainfo ─▶ storage ─▶ disk ──────────────┐
                                                     ▼
wire ─────────────────────────────▶ peer (Session) ◀─ torrent ◀─ choker, limiter, pex, picker
ext (BEP 10 / 9 / 11 payloads) ───▶ peer                 ▲
magnet, tracker, dht ──────────────▶ engine ─────────────┘
utp (one UDP socket, shared with dht) ─▶ engine   (a UtpStream is an AsyncRead + AsyncWrite, like a TcpStream)
                                    (listener, announce loops, dialers, public API)
```

| module | owns | does not know about |
|---|---|---|
| `bencode`, `metainfo` | parsing; info-hash over the raw `info` bytes | networking |
| `wire` | message framing; `decode` returns `Ok(None)` on partial input | sockets |
| `picker` | bitfields, piece priorities, rarest-first or in-order picks, pending/holders, half-received and endgame picks | peers, I/O |
| `mse` | protocol encryption: key exchange, RC4 stream, both handshakes | torrents, peers |
| `upnp` | finding the router and asking it to forward ports (SSDP, SOAP) | torrents, peers |
| `storage`, `disk` | file layout, block → piece assembly, verify-then-write, recheck, the side file for skipped data (`partfile`) | the network |
| `choker`, `limiter` | unchoke decisions; token buckets | sessions' internals |
| `torrent` | the state a session shares: picker, disk, choker, limits, PEX hub, per-peer records | the engine |
| `peer` | **the session**: one task per connection | other torrents |
| `tracker`, `dht`, `magnet`, `pex`, `ext` | discovery and the extension protocol | each other |
| `utp` | BEP 29: the packet codec, one task per connection (windows, acks, retransmits, LEDBAT), the demultiplexer | BitTorrent. DHT datagrams (first byte `d`) are handed to the DHT through a channel |
| `webseed`, `merkle` | downloading from web servers (BEP 19); v2 hash trees (BEP 52) | peers |
| `lsd`, `proxy`, `ipfilter` | local peer discovery, SOCKS5, address blocklists | torrents |
| `resume` | the record that lets a restart skip checking files | the network |
| `pool` | the addresses one torrent has heard of, and which to dial next | sockets |
| `create` | making a `.torrent` from files | the network |
| `engine` | listener, announce loops, dialing, add/remove/pause, stats | wire details |

A module may depend on anything to its left in the first diagram, never to its right. `picker` and
`disk` in particular can be driven by a test (or by someone else's networking) with no sockets.

## Finding and keeping peers

Trackers (one loop per tier), the DHT, peer exchange, local discovery and `add_peer` only add addresses to the torrent's
`Pool`. One task per torrent, `dial_loop`, draws from it whenever there is room and reports how each dial or connection
ended: unreachable and useless peers rest longer every time, useful ones are asked back soon, seeds are set aside while we
seed, and peers that sent bad data are never dialed again. Every 30 seconds `pool::give_up` picks connections to close:
other seeds while seeding, and, when the torrent is full with others waiting, the longest idle ones.

## The session loop (`peer.rs`)

One `Session` per connection runs a `select!` over: socket reads (paused while the download limit is in debt), piece-finish
notifications from the blocking pool, `Have` broadcasts, choker decisions, the "pieces were released" wake-up, a timer for
deferred uploads, and a tick (timeouts, snub check, PEX, lost-piece sweep). At the top of each iteration it
`publish()`es its observable state (flags, in-flight and queued counts) into atomics if anything changed.

**Requesting** (`refill`): keep `depth` blocks outstanding. `depth` starts at `PeerConfig::pipeline` and then follows the
peer's speed, about three seconds of what it delivers, up to `pipeline_max`, growing by at most one request per block
received. Round-trip time is deliberately left out: it
includes the wait behind our own requests, so a queue sized by it feeds on itself. Blocks come from the piece(s) the session currently owns; when it needs
another piece it asks the picker. When the picker has nothing new and every missing piece is already taken, the session
joins another session on a piece instead (endgame).

**Receiving**: blocks go into the shared `Disk` piece buffer. The block that completes a piece hands the buffer to
`spawn_blocking` (SHA-1, then write); the session keeps reading. The result comes back on a channel.

## Piece ownership

The picker tracks, per pending piece, how many sessions are working on it (`holders`).

* `pick()` makes a piece pending with one holder. `endgame_pick()` adds a holder to a piece that is already pending, but
  only when *everything* missing is pending, only up to `endgame_copies`, never one the caller already owns, and
  never one the caller has just finished and is still hashing (`Session::verifying`).
* `release()` removes one holder. It returns `true` only for the last one, and **only then** may the caller touch the
  shared buffer. Anyone else leaving must leave the buffered blocks alone: another session is still filling them in.
* A released piece with some blocks is kept (`keep_partial`, at most 128 MiB of them) and picked before anything new, so
  only the missing blocks are asked for. `mark_source` records who has fetched each piece: a failed hash counts against
  a peer only if nobody else contributed.
* A hash failure takes the shared buffer away from everyone. A session that had requested all of a piece's blocks and has
  nothing in flight for it notices at its next tick (`sweep_lost_pieces`), gives the piece back and wakes the others.
* Whenever pieces return to the picker (snub, choke, timeout, failed hash) `Torrent::notify_work` wakes sessions that
  had gone idle for lack of work. Without that wake-up the last pieces of a download could sit behind a dead peer's timeout.

`picker::tests::endgame_bookkeeping_survives_random_churn` checks all of this against a simple model, and
`tests/endgame.rs` exercises it with scripted peers.

## Anti-snubbing

At each tick, a session that is unchoked by the peer, has requests in flight and has seen no block for `snub_timeout`
marks the peer *snubbed*: it sends `Cancel` for everything in flight, releases the pieces, and keeps **one** piece
outstanding as a probe. The first answered block clears the flag. The choker skips snubbed peers for regular upload slots
(they can still win the optimistic slot) and chokes a snubbed peer at once when it holds a regular slot. Snubbing is
purely time-based and only applies while leeching.

## Seeding policies

`seeding::SeedPolicy::check` is a pure function of a `SeedProgress` snapshot (uploaded, size, running time, idle time), so the
rules are unit-tested without a network. The engine's `seed_loop` (one small task per torrent) waits for completion, then
every `seed_check_interval` adds the elapsed time to two clocks, but only while the torrent is accepting peers: paused,
stopped or failed torrents do not age. Idle resets whenever the upload counter moved. When a rule holds the loop does exactly
what `pause()` does (`paused = true`, `stop` signalled, which ends sessions and makes the tracker loop announce `stopped`) and
records the `StopReason`; `State::Finished` is that record being set. `resume()` clears the record and both clocks.

## The client

`main.rs` owns one `App` (engine, per-torrent `Track`s, display state) and one loop over a 500 ms tick, typed commands
and finished background additions.

| Module | Responsibility |
|---|---|
| `cli` | Options, `--config` expansion, `Tuning` (settings applied over `EngineConfig`) |
| `tools` | `create` and `info`, which run without the engine |
| `command` | One typed line to a `Cmd`, without side effects |
| `display` | Dashboard lines, piece map, peer flags, JSON records, UI and colour choice |
| `insight` | `diagnose(Observation) -> Vec<Insight>` |
| `spark` | Sparklines, bars, smoothed rate |

## Limits

Each connection owns a `Limits { down, up }` pair, stored in the torrent's per-peer table together with a `PeerLive`
record. A transfer is charged to the peer's, the torrent's and the engine's bucket in one go (`take_all` for downloads;
`try_take_all` for uploads charges all or none). Buckets can go into debt, so the long-run average is exact whatever the
burst size. Downloads are limited by not reading the socket until the debt is repaid; uploads by leaving requests queued
until the bucket recovers.

## Statistics

`PeerLive` holds atomics the session writes when state changes plus the byte counters shared with the choker. Rates are
computed by the *reader* from counter deltas, over at least one second (see `PeerLive::rates`), so there is no per-block
bookkeeping on the hot path and no timer for it.

## Concurrency rules

* Never hold the picker lock across an `.await` or across disk I/O.
* The only lock nesting is picker → disk buffers (releasing a piece and discarding its buffer happen together). The disk
  layer never takes the picker lock, so the order cannot invert. `Torrent::peer_slots` and `peer_default` are leaf locks.
* A session must unregister itself in `cleanup()`, which runs from `Drop`, so cancellation also cleans up.
* Anything a *reader* (stats API, choker) needs from a session should be an atomic the session stores, not a lock.

## Performance

The measures that improved throughput are an adaptive request window, hashing and writing off the I/O task, uploads
batched into one buffer, pooled piece buffers, constant-time picker updates and socket buffer sizes chosen by the caller.
See [Performance](PERFORMANCE.md) and the counters in `src/stats.rs`.
