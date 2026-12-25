# rustorrent

A BitTorrent client and library written in Rust.

[![CI](https://github.com/tr33k/rustorrent/actions/workflows/ci.yml/badge.svg)](https://github.com/tr33k/rustorrent/actions/workflows/ci.yml)
[![Quality gate](https://sonarcloud.io/api/project_badges/measure?project=tr33k_rustorrent&metric=alert_status)](https://sonarcloud.io/summary/new_code?id=tr33k_rustorrent)
![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)

rustorrent is an implementation of the BitTorrent protocol built on [Tokio](https://tokio.rs). It provides a
command-line client with a live dashboard and an embeddable engine, contains no `unsafe` code, and does not wrap libtorrent.

The project is pre-1.0: the API may change between releases. See [Limitations](docs/LIMITATIONS.md).

## Features

- **Live dashboard:** speeds, piece map, peers and an explanation when a download is slow or stuck
- **BitTorrent v1 and v2**, magnet links, DHT, peer exchange, web seeds and local peer discovery
- **TCP and uTP** transports over IPv4 and IPv6, with optional protocol encryption
- **Privacy controls:** SOCKS5 proxy and IP blocklists
- **Bandwidth and seeding rules:** global and per-peer limits; stop by ratio, time or inactivity
- **Selective and sequential downloading**
- **Busy connections:** unreachable peers are retried with backoff, idle ones make way, every tracker is asked
- **Torrent tools:** make a `.torrent` from a file or folder, or see what is in one and get its magnet link
- **Scriptable:** plain and JSON output, and commands on standard input

## Installation

rustorrent builds from source with a current stable [Rust toolchain](https://rustup.rs):

```sh
cargo install --locked --git https://github.com/tr33k/rustorrent
```

It is tested in CI on Linux, macOS and Windows.

## Usage

```sh
rustorrent file.torrent
rustorrent "magnet:?xt=urn:btih:..."
```

On a terminal this shows the dashboard. A download that completes keeps seeding until you press Ctrl-C; `--no-seed`
exits instead. Options you always want can be set in `~/.rustorrent/config`:

```ini
output = /data/downloads
down-limit = 5m
encryption = require
```

```sh
rustorrent --no-seed -o downloads file.torrent     # download, then exit
rustorrent info file.torrent                       # contents and magnet link
rustorrent create -t udp://host:6969 my-folder     # make my-folder.torrent
rustorrent --files 2,4-6 file.torrent              # download selected files
rustorrent --proxy socks5://host:1080 file.torrent # connect through a proxy
rustorrent --ui json file.torrent                  # machine-readable progress
```

The full list of options is in the [client documentation](docs/CLIENT.md), and in `rustorrent --help`.

## Library

```toml
[dependencies]
rustorrent = { git = "https://github.com/tr33k/rustorrent" }
```

```rust
use rustorrent::engine::{Engine, EngineConfig};

let engine = Engine::start(EngineConfig::default()).await?;
let torrent = engine.add_torrent_file("file.torrent", "downloads").await?;
torrent.wait_complete().await;
```

See the [library guide](docs/LIBRARY.md) for file selection, seeding policies and statistics.

## Protocol support

| BEP | Feature |
|----:|---|
|  3 | Core protocol, metainfo and HTTP trackers |
|  5 | Distributed hash table |
|  6 | Fast extension |
|  9 | Magnet links and metadata exchange |
| 10 | Extension protocol |
| 11 | Peer exchange |
| 12 | Multiple trackers |
| 14 | Local peer discovery |
| 15 | UDP trackers |
| 19 | Web seeds |
| 23 | Compact peer lists |
| 27 | Private torrents |
| 29 | uTP |
| 32 | IPv6 |
| 52 | BitTorrent v2 (hybrid torrents are downloaded as v1) |

Also supported: MSE/PE encryption, HTTPS trackers, UPnP port mapping, SOCKS5, IP filtering and fast resume.

## Documentation

| Document | Contents |
|---|---|
| [Client](docs/CLIENT.md) | Options, configuration and output formats |
| [Library](docs/LIBRARY.md) | Using the engine from your own program |
| [Architecture](docs/ARCHITECTURE.md) | How the components fit together |
| [Performance](docs/PERFORMANCE.md) | Benchmarks and how to reproduce them |
| [Limitations](docs/LIMITATIONS.md) | What is missing or incomplete |

## Security

All data received from the network is treated as untrusted. The code has not been independently audited. Be aware
of the following:

- A torrent writes the file names it declares inside the download folder, replacing existing files, and removing it
  with its files deletes them. Use a dedicated folder.
- Peers, trackers, the DHT and web seed URLs can make the client connect to arbitrary addresses, including ones on
  your local network. Only tracker and web seed requests to the local machine and link are restricted.
- uTP and DHT run over UDP: forged openings can briefly occupy connection slots, and DHT replies are not rate-limited.
- Protocol encryption does not hide your identity. Peers see your IP address unless you use `--proxy`.
- The IP filter applies to peers, not to trackers, DHT nodes or web seeds.
- Windows does not warn before running a downloaded file.

To report a vulnerability, see [SECURITY.md](SECURITY.md).

## Contributing

Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md), and run the checks before opening a pull request:

```sh
scripts/check.sh
```

Changes are recorded in the [changelog](CHANGELOG.md).

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option. Contributions
are accepted under the same terms.
