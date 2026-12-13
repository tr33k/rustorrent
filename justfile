# Task runner (https://github.com/casey/just). Every recipe is a plain cargo command; nothing here is magic.
default:
    @just --list

build:
    cargo build --release

test:
    cargo test

# what CI runs
check:
    scripts/check.sh

fmt:
    cargo fmt --all

lint:
    cargo clippy --all-targets -- -D warnings

doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --open

# loopback throughput, median of RUNS (default 11)
bench *args:
    scripts/bench.sh {{args}}

# hot-path event counters (see src/stats.rs)
counters:
    cargo run --release --features stats --example loopback -- 128 256 1

# simulated 40 ms RTT link
longfat:
    DELAY_MS=20 BUF_KB=2048 cargo run --release --example loopback -- 128 256 1

# download something: just get ubuntu.torrent -o ~/Downloads
get *args:
    cargo run --release -- {{args}}
