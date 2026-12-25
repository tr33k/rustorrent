# Library Guide

[README](../README.md) · Full API reference: `cargo doc --open`

## Getting started

```rust
use rustorrent::engine::{Engine, EngineConfig};

let engine = Engine::start(EngineConfig {
    listen: Some("0.0.0.0:6881".parse()?),
    download_limit: Some(2 << 20), // 2 MiB/s
    ..Default::default()
})
.await?;

let torrent = engine.add_torrent_file("x.torrent", "downloads").await?; // or add_magnet(uri, dir)
torrent.set_peer_upload_limit(Some(100 << 10));
torrent.wait_complete().await;

for p in torrent.peers() {
    println!("{:?} {:?} {} B/s down, snubbed={}", p.addr, p.client, p.download_rate, p.snubbed);
}

engine.shutdown_graceful(std::time::Duration::from_secs(5)).await;
```

`EngineConfig::default()` does not listen, and does not use the DHT, local discovery or fast resume until `listen`, `dht`,
`lsd` or `fast_resume` is set.

Each layer is public and usable on its own. A peer session runs over any `AsyncRead + AsyncWrite`, the picker and disk
layers do no networking, and `bencode`, `metainfo` and `wire` are pure functions over byte slices.

## Selecting files

```rust
use rustorrent::engine::AddOptions;
use rustorrent::picker::Priority;

// File numbers are 0-based in the library; the command line counts from 1.
let how = AddOptions { only_files: vec![0, 2], first_files: vec![2], sequential: true, ..Default::default() };
let torrent = engine.add_torrent_with(&bytes, "downloads", how).await?; // or add_magnet_with

for f in torrent.files() {
    println!("{:?} {}/{} {:?}", f.path, f.done, f.size, f.priority);
}
torrent.set_file_priorities(&[Priority::Normal, Priority::Skip, Priority::High])?;
torrent.set_sequential(false);
```

- A torrent is complete when every wanted file is. `bytes_total` and `bytes_done` count wanted pieces; `torrent_size`
  is the whole torrent. Trackers are told `completed` only when the whole torrent is present.
- A piece shared by a wanted and a skipped file is downloaded whole. The skipped part is kept in
  `.<info hash>.parts` in the download folder, and moves into the file if it is wanted later.
- The library does not store the selection. Pass the same options when adding the torrent again.
- Sequential order suits reading a file while it arrives, but is worse for the swarm than rarest first.

## Seeding policies

`SeedPolicy { ratio, time, idle }` stops a completed torrent. The first rule that holds applies.

| Field | Measures |
|---|---|
| `ratio` | Uploaded bytes divided by the size of the wanted pieces |
| `time` | Running time since completion |
| `idle` | Running time since anything was last uploaded |

The clocks stop while a torrent is paused.

```rust
use rustorrent::seeding::SeedPolicy;
use std::time::Duration;

torrent.set_seed_policy(SeedPolicy {
    ratio: Some(2.0),
    time: Some(Duration::from_secs(48 * 3600)),
    idle: None,
});
```

A stopped torrent reports `State::Finished` and a `stop_reason`. `resume()` starts a new seeding period; if the ratio is
already met it stops again immediately, so change the policy first. `EngineConfig::seed_policy` sets the default, and
rules are checked every `seed_check_interval`.

## Making a torrent

```rust
use rustorrent::create::{create, CreateOptions};
use rustorrent::magnet::Magnet;
use rustorrent::metainfo::Metainfo;

let opts = CreateOptions { trackers: vec!["udp://tracker.example:6969".into()], ..Default::default() };
let bytes = create("my-folder".as_ref(), &opts, |done, total| println!("{done}/{total}"))?;
println!("{}", Magnet::of(&Metainfo::parse(&bytes)?).to_uri());
```

`create` reads the files once and returns the bytes of a v1 `.torrent`. Each tracker is a tier of its own, and the piece
size follows from the total size unless `piece_length` says otherwise. It blocks: call it from a blocking thread in async
code.
