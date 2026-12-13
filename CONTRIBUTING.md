# Contributing

Thanks for looking. This is a small, opinionated code base; the rules below keep it that way.

## Setup

```sh
git clone <your fork> && cd rustorrent
cargo test                 # everything should pass before you change anything
scripts/check.sh           # fmt + clippy + tests (both feature sets) + docs + release build: what CI runs
```

Needs `rustfmt` and `clippy` (`rustup component add rustfmt clippy`). `just` is optional: each recipe in the `justfile` is a
plain cargo command. On Linux the HTTPS feature needs the OpenSSL headers (`libssl-dev`, `pkg-config`). On the
`windows-gnu` toolchain without an assembler, `tokio` and `schannel` stay pinned in `Cargo.toml`; see the comments there.

## The bar for a change

1. **It has a test that fails without it.** Not "a test exists": one you have watched go red. For behaviour, prefer an
   integration test with real engines or the scripted raw-wire peers in `tests/snub.rs` / `tests/endgame.rs`. They can go
   quiet, hang up, corrupt blocks or answer one block per tick on command, which is how timing-dependent behaviour stays deterministic.
2. **Break it on purpose.** Before you call a feature done, mutate the line your test is supposed to guard (flip a
   condition, delete a call) and run the suite. If it stays green, the test is decoration. This has caught weak tests
   here more than once, and twice it caught real bugs: released pieces never woke idle sessions, and a session
   re-requested the piece it was still hashing. Say in the PR what you broke and which test caught it.
3. **Speed claims come with numbers.** Hot-path changes get an interleaved A/B (`scripts/bench.sh` on both builds,
   ≥ 9 runs each; this machine's noise is ±15 %). "Should be faster" is not a result. Report regressions even when you
   think they are noise.
4. **No `unsafe`** (it is forbidden in `Cargo.toml`), no new dependency without a reason in the PR, and nothing that
   downloads or bundles crypto.
5. **Docs move with code.** Behaviour users can observe goes in the README or the rustdoc; internals that someone
   will trip over go in `docs/ARCHITECTURE.md`.
6. **Warnings are errors**: `cargo clippy --all-targets -- -D warnings` is clean in both feature sets.

## Style

`cargo fmt` (config in `rustfmt.toml`, 120 columns). Comments say *why*; the code says what. Error values are
specific (`PeerError::Protocol("have out of range")`), not strings built at the call site. A peer sending garbage is
an error for that connection, never a panic.

## Concurrency rules

Read the last section of [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md): lock nesting, never holding the picker across
I/O, and publishing session state through atomics for readers.

## Reporting bugs

Include: what you ran, what you expected, what happened, OS and toolchain, and `rustorrent --version`. A failing test
beats a description. For anything that looks like a security problem, see [SECURITY.md](SECURITY.md) instead.

## Licence of contributions

Dual-licensed under MIT OR Apache-2.0, like the project, with no additional terms (see the README).
