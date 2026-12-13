# Limitations and build notes

[← README](../README.md)

## Limitations

* **uTP** does not pace its packets (a window-sized burst can overflow a small OS buffer, which is why the socket asks
  for a big one, `socket_buffer`, 1 MiB by default), has no path-MTU discovery (fixed 1400-byte packets), and stalls at
  20% packet loss or worse.
* **DHT** node ids are not IP-bound (no BEP 42), the routing table is 160 fixed buckets (no splitting) and is not
  persisted (`Dht::nodes()` lets you save it). The IPv4 and IPv6 nodes are independent: neither sends or honours
  `want`.
* **IPv6** is listened on when the IPv4 address is every interface or loopback; there is no option to bind one
  particular IPv6 address from the CLI.
* **BitTorrent v2:** a hybrid torrent is downloaded and verified as v1, and does not join the v2 swarm. Hash requests
  are answered for piece layers only, not for single blocks. SHA-256 is portable code that does not use the CPU's SHA
  instructions. Not yet tested against other v2 clients.
* **Web seeds** are BEP 19 only (not the older BEP 17), at most four per torrent, two connections each, and HTTP proxies
  are not supported.
* **Proxy:** SOCKS5 only (no HTTP proxy), and no UDP through it, so there is no uTP, DHT or UDP tracker behind a proxy.
* **IP filter** applies to peers, not to trackers, DHT nodes or web seeds, and is read once at start-up.
* **Local peer discovery** is IPv4 only and announces on the system's default interface.
* **Fast resume** records only finished pieces, at a clean stop. It trusts size and modification time, so a change that
  preserves both goes unnoticed (`--no-resume` checks everything).
* **UPnP** only: there is no NAT-PMP or PCP. It searches from the interface that holds the default route, which with a
  full-tunnel VPN is not the one facing your router. If the client is killed, a mapping expires after an hour, or stays
  on a router that only grants permanent ones.
* **Encryption is obfuscation, not privacy.** MSE/PE uses RC4 and authenticates nobody. It gets past simple protocol
  filtering and lets you talk to peers that insist on it; your address stays visible to peers, trackers and the DHT,
  and tracker and DHT traffic is not covered (trackers are not told that we support it).
* Fast-extension `SuggestPiece` is ignored. A `Cancel` from a peer is ignored too: uploads already queued are still
  sent. Padding files of a hybrid torrent show up in the file list, though nothing is written for them.
* A snubbed peer still pins one probe piece until the request timeout; endgame covers the *last* pieces, not the middle.
* HTTPS on Linux (OpenSSL) and macOS (Security.framework) is less exercised than on Windows.
* The diagnosis is a rulebook with fixed thresholds, not a model: it can miss a problem and its wording is only as good
  as the numbers behind it. Dashboard rendering on Windows depends on the terminal (see the table); `--dash` forces it.
* Seeding rules stop a torrent; they do not schedule, queue or rotate torrents. Ratio is uploaded bytes over the wanted size,
  not over bytes downloaded, and counts payload only (no protocol overhead).
* Throughput figures are measured over loopback, not against a real swarm.

Roadmap: DHT hardening (BEP 42), uTP pacing and MTU discovery, hybrid v2 swarms, hardware SHA-256, io_uring/IOCP file I/O.

## Build notes

* `tokio` is pinned (`=1.43.1`) and `schannel` to `=0.1.27` because newer releases need `dlltool` and an assembler on the
  `windows-gnu` toolchain. On MSVC, Linux or macOS you can drop both pins.
* No MSRV is established: it targets current stable and uses recent std APIs (`Option::is_none_or`,
  `is_multiple_of`). Use a current toolchain.
* The `stats` feature counts hot-path events; off by default so release builds pay nothing.
* `https` (default) uses the OS TLS stack; `--no-default-features` removes it and `https://` trackers are reported as unsupported.
