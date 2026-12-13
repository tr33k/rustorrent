# Contributing

Contributions are welcome. This guide describes what a change needs before it can be merged.

## Setup

```sh
git clone <your fork>
cd rustorrent
cargo test
scripts/check.sh   # formatting, lints, tests with and without default features, documentation, release build
```

`rustfmt` and `clippy` are required (`rustup component add rustfmt clippy`). The `justfile` recipes are optional
shortcuts. On Linux, the HTTPS feature needs the OpenSSL headers (`libssl-dev`, `pkg-config`).

## Requirements for a change

1. **A test that fails without it.** Run it against the old code to confirm. Prefer integration tests with real engines
   or the scripted peers in `tests/snub.rs` and `tests/endgame.rs`, which make timing-dependent behaviour deterministic.
2. **Proof that the test guards the code.** Temporarily break the code it covers and confirm that the test fails. State
   in the pull request what you changed and which test caught it.
3. **Measurements for performance claims.** Compare builds with `scripts/bench.sh`, at least nine runs each, and report
   regressions.
4. **No `unsafe` code**, and no new dependency without a stated reason. Nothing that downloads or bundles cryptography.
5. **Updated documentation.** User-visible behaviour belongs in the README, `docs/` or rustdoc; design constraints belong
   in [Architecture](docs/ARCHITECTURE.md).
6. **No warnings.** `cargo clippy --all-targets -- -D warnings` passes with and without default features.

## Style

- Format with `cargo fmt` (120 columns, see `rustfmt.toml`).
- Comments explain why, not what.
- Error values are specific, for example `PeerError::Protocol("have out of range")`.
- Invalid input from a peer ends that connection; it never causes a panic.
- Follow the [concurrency rules](docs/ARCHITECTURE.md#concurrency-rules).

## Reporting bugs

Include the command you ran, what you expected, what happened, your operating system and toolchain, and
`rustorrent --version`. A failing test is the best report. For security issues, follow [SECURITY.md](SECURITY.md).

## Licence

Contributions are dual-licensed under MIT or Apache-2.0, like the project, with no additional terms.
