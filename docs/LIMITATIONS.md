# Limitations

[README](../README.md)

## Client

- The list of torrents is not remembered between runs. Give the same torrents again to resume them.
- A torrent added from a magnet link fetches its metadata from peers again after a restart.
- `create` writes v1 torrents only, not v2 or hybrid ones.

## Protocol and transport

- **uTP:** packets are not paced, there is no path MTU discovery (packets are 1400 bytes), and transfers stall at 20%
  packet loss or more.
- **DHT:** node IDs are not bound to IP addresses (no BEP 42), the routing table has 160 fixed buckets and is not saved.
  The IPv4 and IPv6 nodes are independent.
- **IPv6:** the listener follows the IPv4 address (all interfaces or loopback); a specific IPv6 address cannot be chosen
  from the command line.
- **BitTorrent v2:** hybrid torrents are downloaded and verified as v1 and do not join the v2 swarm. Hash requests are
  answered for piece layers only. SHA-256 does not use CPU extensions. Interoperability with other v2 clients has not
  been tested.
- **Web seeds:** BEP 19 only, at most four per torrent with two connections each.
- **Fast extension:** `SuggestPiece` is ignored, as is a peer's `Cancel` for uploads already queued.

## Networking features

- **Proxy:** SOCKS5 only. No UDP passes through it, so uTP, the DHT and UDP trackers are unavailable behind a proxy.
- **IP filter:** applies to peers, not to trackers, DHT nodes or web seeds, and is read once at start-up.
- **Local peer discovery:** IPv4 only, on the system's default interface.
- **Port mapping:** UPnP only (no NAT-PMP or PCP). The search uses the default route, which with a full-tunnel VPN does
  not face the router. After a forced kill, a mapping expires after an hour, or remains on routers that only grant
  permanent mappings.
- **Encryption** is obfuscation, not privacy. MSE/PE uses RC4 and authenticates nobody.

## Behaviour

- **Fast resume** records finished pieces at a clean stop. It relies on file size and modification time, so a change that
  preserves both is not detected. `--no-resume` checks everything.
- A snubbed peer keeps one probe piece until the request times out.
- Requests already sent are not withdrawn when a peer slows down, so one that starts fast can sit on pieces for a while.
- A piece fetched from several peers that fails its hash check is fetched again, but none of them is blamed.
- On Windows, the first write far into a new large file makes NTFS fill the gap before it with zeros, which can stall
  the start of a big download.
- Seeding rules stop torrents; there is no queueing or scheduling.
- Diagnosis uses fixed thresholds and can miss problems.

## Testing

- HTTPS on Linux (OpenSSL) and macOS (Security.framework) has had less use than on Windows.
- Throughput figures are measured over loopback, not against public swarms.

## Planned

DHT hardening (BEP 42), uTP pacing and MTU discovery, hybrid v2 swarms, hardware-accelerated SHA-256 and platform
asynchronous file I/O.

## Build notes

- `tokio` is pinned to `=1.43.1` and `schannel` to `=0.1.27`, because newer releases need tools that the `windows-gnu`
  toolchain may lack. The pins can be removed on MSVC, Linux and macOS.
- No minimum Rust version is declared. Use a current stable toolchain.
- The `stats` feature counts hot-path events and is off by default.
- The default `https` feature uses the operating system's TLS library. Without it, `https://` trackers are reported as
  unsupported.
