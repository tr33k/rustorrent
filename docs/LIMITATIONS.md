# Limitations and build notes

[← README](../README.md)

## Limitations

* **uTP** is new. It is tested over loopback through a lossy/reordering/delaying UDP proxy, and has downloaded from
  one other client on the [real swarm](PERFORMANCE.md#on-a-real-swarm), nothing more. It does not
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
  open have [worked against other clients](PERFORMANCE.md#on-a-real-swarm); connections other clients open to us have only been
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
* Controlled throughput figures are loopback; the [real-swarm runs](PERFORMANCE.md#on-a-real-swarm) are too few to be a benchmark.

Roadmap: DHT hardening (BEP 42), IPv6, uTP pacing and MTU discovery, v2 hashes, io_uring/IOCP file I/O.

## Build notes

* `tokio` is pinned (`=1.43.1`) and `schannel` to `=0.1.27` because newer releases need `dlltool` and an assembler on the
  `windows-gnu` toolchain. On MSVC, Linux or macOS you can drop both pins.
* No MSRV is established: it is developed and tested on current stable only, and uses recent std APIs (`Option::is_none_or`,
  `is_multiple_of`). Use a current toolchain.
* The `stats` feature counts hot-path events; off by default so release builds pay nothing.
* `https` (default) uses the OS TLS stack; `--no-default-features` removes it and `https://` trackers are reported as unsupported.
