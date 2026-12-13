#!/usr/bin/env bash
# Everything CI runs, in the same order. Run it before sending a change.
set -euo pipefail
cd "$(dirname "$0")/.."
step() { printf '\n==> %s\n' "$*"; }

step "format";                     cargo fmt --all -- --check
step "clippy (all targets)";       cargo clippy --all-targets -- -D warnings
step "clippy (no default features)"; cargo clippy --no-default-features --all-targets -- -D warnings
step "tests";                      cargo test
step "tests (no https)";           cargo test --no-default-features
# The signal code differs per platform; type-check the other family when its standard library is installed
# (`rustup target add x86_64-unknown-linux-gnu`). No TLS here: that needs the target's OpenSSL headers.
if rustup target list --installed 2>/dev/null | grep -q '^x86_64-unknown-linux-gnu$'; then
  step "clippy (linux target)";    cargo clippy --target x86_64-unknown-linux-gnu --no-default-features --all-targets -- -D warnings
fi
step "docs";                       RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
step "release build + examples";   cargo build --release --examples --bins
printf '\nall green\n'
