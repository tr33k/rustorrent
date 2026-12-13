# Performance

[← README](../README.md)

## Performance

Loopback, one seeder → one leecher, 128 MiB, RAM storage (no disk in the loop), SHA-1 verified, 8-core machine,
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
