# Performance

[README](../README.md)

## Method

One seeder and one leecher over loopback, 128 MiB, RAM storage (no disk), SHA-1 verification, an 8-core machine,
`opt-level=3` with fat LTO. Each figure is the median of at least nine runs. Variation on a desktop system is about ±15%.

## Results

| Piece size | rustorrent | Raw TCP over loopback (`examples/tcpceiling`) |
|---|---|---|
| 256 KiB | about 1.0 GB/s | 1.2 to 2.3 GB/s, depending on chunk size |
| 16 KiB | about 0.57 GB/s | about 1.2 GB/s |

These figures measure protocol, framing, hashing and scheduling overhead within one machine. They do not describe disk
performance, real network latency or loss, or behaviour in a public swarm, and they are not a comparison with other
clients.

## Reproducing

```sh
scripts/bench.sh                                   # median MB/s for both piece sizes
RUNS=21 scripts/bench.sh "128 256 1 32 4"
DELAY_MS=20 BUF_KB=2048 cargo run --release --example loopback -- 128 256 1   # 40 ms round trip
cargo run --release --features stats --example loopback -- 128 256 1          # hot-path counters
```

Socket buffer sizes are set by the caller. About 1 MiB gave the most consistent throughput in these tests; use more on
long, fast links.
