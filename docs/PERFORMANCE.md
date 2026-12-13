# Performance and field reports

[← README](../README.md)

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
  readers). This is random mutation, not coverage-guided fuzzing, and it is no substitute for an audit.
* `tests/hostile.rs` throws junk connections, junk packets and lying trackers at a running engine, then checks that it
  still serves an honest peer.
* A 10-minute run of 25,134 small downloads against one seeder held about 128 MB and 412 handles throughout, with no
  corrupt or stuck download.
