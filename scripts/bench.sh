#!/usr/bin/env bash
# Median loopback throughput of the engine, interleaving nothing: run it twice (before/after) on a quiet machine.
#   scripts/bench.sh                     # the default sweep: 256 KiB and 16 KiB pieces
#   scripts/bench.sh "128 256 1 32 4"    # MiB, piece KiB, leechers, ... (see examples/loopback.rs)
#   RUNS=21 scripts/bench.sh
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release --example loopback >/dev/null
target="${CARGO_TARGET_DIR:-target}"
bin="$target/release/examples/loopback"
[[ -x "$bin" ]] || bin="$bin.exe"
runs="${RUNS:-11}"

median() { # args: example arguments
  local args=$1 vals=() i
  for i in $(seq "$runs"); do
    vals+=("$(QUIET=1 BUF_KB="${BUF_KB:-1024}" "$bin" $args 2>&1 | tail -1)")
  done
  printf '%s\n' "${vals[@]}" | sort -n | awk -v a="$args" '{v[NR]=$1} END{printf "%-22s median %5d MB/s   (min %d, max %d, n=%d)\n", a, v[int((NR+1)/2)], v[1], v[NR], NR}'
}

if [[ $# -gt 0 ]]; then
  for cfg in "$@"; do median "$cfg"; done
else
  median "128 256 1 32 4"
  median "128 16 1 32 4"
fi
