```text
                _                            _
 _ __ _   _ ___| |_ ___  _ __ _ __ ___ _ __ | |_
| '__| | | / __| __/ _ \| '__| '__/ _ \ '_ \| __|
| |  | |_| \__ \ || (_) | |  | | |  __/ | | | |_
|_|   \__,_|___/\__\___/|_|  |_|  \___|_| |_|\__|
                    0x13 "BitTorrent protocol"
```

[![ci](https://github.com/tr33k/rustorrent/actions/workflows/ci.yml/badge.svg)](https://github.com/tr33k/rustorrent/actions/workflows/ci.yml)
![rust](https://img.shields.io/badge/rust-stable-orange?logo=rust)
![unsafe](https://img.shields.io/badge/unsafe-forbidden-success)
![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)

**A BitTorrent engine written from the wire up.** Rust + Tokio. Library first, CLI on top.
No `unsafe`, no libtorrent underneath.

> `pre-1.0`: the API may still change. See [limitations](docs/LIMITATIONS.md).

```sh
git clone https://github.com/tr33k/rustorrent && cd rustorrent
cargo build --release
./target/release/rustorrent
```

That's it. Press `a`, paste a magnet link or drag in a `.torrent`, press Enter.

```text
 rustorrent 0.1.0   down 3.1 MiB/s   up 210.0 KiB/s   saving to /home/you/Downloads

  name                  size   done         down           up  state
> demo.bin          24.0 MiB    51%    3.1 MiB/s    210.0 KiB/s  downloading
```

`p` pause · `d` remove · `↑↓` select · `q` quit. Torrents are remembered, and come back where they left off.

```text
$ rustorrent --dash -d 3m demo.torrent
rustorrent 0.1.0  ·  demo.bin  ·  24.0 MiB
DOWNLOADING ██████████████████▉                    51.0%  12.2 MiB / 24.0 MiB  pieces 49/96
down   2.8 MiB/s       █▇▇  avg 3.1 MiB/s peak 3.9 MiB/s  ETA 8s (cap 3.0 MiB/s)
up         0 B/s            sent 0 B  ratio 0.00
swarm copies 1.00 (min 1 max 1, 0 unavailable)  ·  tracker -  ·  dht off
[·█████·█····█··██··█·█·█·███····██····█·█··█·█·█··█·██·█·███··░█····█████████·░███··██░·█·█·█·██]
peer                   client             flags        down          up  have  req
203.0.113.7:6881       rustorrent 0.0.0.1 D--O--   3.0 MiB/s       0 B/s  100%   32
· download is at its limit (3.1 MiB/s of 3.0 MiB/s): the cap is the bottleneck, not the swarm
```

<sub>Sample dashboard. Pieces arrive rarest-first, not left to right.</sub>

## `man rustorrent`, the short one

```sh
rustorrent --list-files x.torrent              # what's inside?
rustorrent --files 2,4-6 --first 2 x.torrent   # cherry-pick, file 2 first
rustorrent --sequential x.torrent              # watch while it downloads
rustorrent -d 2m -u 500k a.torrent b.torrent   # shared speed limits
rustorrent --encryption require x.torrent      # no plaintext peers
rustorrent --proxy socks5://host:1080 x.torrent # everything through a proxy
rustorrent --ip-filter block.txt x.torrent     # refuse listed addresses
rustorrent --lsd x.torrent                     # find peers on your own network
rustorrent --seed-ratio 2 x.torrent            # give back, then quit
rustorrent --ui json x.torrent | jq .          # pipe it somewhere
```

All flags, the dashboard legend, runtime commands and the JSON stream: **[docs/CLIENT.md](docs/CLIENT.md)**.

## Protocol support

| BEP | what | |
|----:|---|:-:|
|  3 | peer wire, metainfo, HTTP trackers | ✅ |
|  5 | DHT | ✅ |
|  6 | fast extension | ✅ |
|  9 | magnet links, metadata exchange | ✅ |
| 10 | extension protocol | ✅ |
| 11 | peer exchange | ✅ |
| 12 | multi-tracker tiers | ✅ |
| 14 | local peer discovery | ✅ |
| 15 | UDP trackers | ✅ |
| 19 | web seeds | ✅ |
| 23 | compact peer lists | ✅ |
| 27 | private torrents | ✅ |
| 29 | uTP with LEDBAT + selective acks | ✅ |
| 32 | IPv6 DHT and listener | ✅ |
| 52 | BitTorrent v2 (hybrid torrents join the v1 swarm) | ✅ |
|  — | MSE/PE encryption · HTTPS trackers · UPnP · SOCKS5 proxy · IP filter · fast resume | ✅ |

## Under the hood

```text
  .torrent / magnet
         │
  ┌──────▼──────────────────────────────────────────────┐
  │ Engine   listener · trackers · DHT · PEX · limits   │
  └──────┬───────────────────────────────┬──────────────┘
         │ per torrent                   │ per peer
  ┌──────▼─────────┐     atomics   ┌─────▼────────────┐
  │ Picker  Choker │◀─────────────▶│ Session (1 task) │◀──▶ TCP / uTP
  │ Disk           │               └─────┬────────────┘
  └──────┬─────────┘                     │ spawn_blocking
         └────────────────────────▶ hash + write
```

* **O(1) rarest-first**: availability buckets, shuffled inside each one.
* **Self-sizing request window**: bandwidth × min RTT, BBR-style. ~10× a fixed window on a simulated 100 ms link.
* **Back-pressure rate limiting**: to slow a download, stop reading the socket and let TCP do the rest.
* **Endgame + anti-snubbing**: the last piece never waits on the slowest peer.

Deeper: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Benchmarks: [docs/PERFORMANCE.md](docs/PERFORMANCE.md).

## As a library

```rust
use rustorrent::engine::{Engine, EngineConfig};

let engine = Engine::start(EngineConfig::default()).await?;
let t = engine.add_torrent_file("x.torrent", "downloads").await?;
t.wait_complete().await;
```

File selection, seeding policies, per-peer stats: [docs/LIBRARY.md](docs/LIBRARY.md).

## Tests

```sh
cargo test          # unit, scripted raw-wire peers, fuzzing, hostile swarm
scripts/check.sh    # the full gate
```

## Security

Everything off the wire is treated as hostile. The code has had no independent audit. By design:

* A torrent writes the names it declares inside the download folder, replacing files already there, and removing it
  with files deletes them. Give it a folder of its own.
* Peers, trackers, the DHT and web seed URLs can make the client connect to any address, including ones on your local network.
  Only tracker and web seed requests to this machine and its link are restricted.
* uTP and DHT run over UDP: forged openings can occupy slots briefly, and DHT replies are not rate-limited.
* Encryption hides the protocol, not you. Peers see your IP address unless you use `--proxy`.
* The IP filter covers peers only, not trackers, DHT nodes or web seeds.
* Windows will not warn before running a downloaded file.

Reporting: [SECURITY.md](SECURITY.md).

---

[Contributing](CONTRIBUTING.md) · [Changelog](CHANGELOG.md) · [Apache-2.0](LICENSE-APACHE) **or** [MIT](LICENSE-MIT), at your option.
Contributions are dual-licensed the same way.
