# Using the library

[← README](../README.md)

## As a library

```rust
use rustorrent::engine::{Engine, EngineConfig};

let engine = Engine::start(EngineConfig {
    listen: Some("0.0.0.0:6881".parse()?),
    download_limit: Some(2 << 20),
    ..Default::default()
}).await?;

let t = engine.add_torrent_file("x.torrent", "downloads").await?;   // or add_magnet(uri, dir)
t.set_peer_upload_limit(Some(100 << 10));                            // every peer, now and later
t.wait_complete().await;

for p in t.peers() {                                                 // poll ~1/s for rates
    println!("{:?} {:?} {} B/s down, snubbed={}", p.addr, p.client, p.download_rate, p.snubbed);
}
```

Every layer is public and usable alone: a peer session runs over any `AsyncRead + AsyncWrite`, the picker and the disk
layer have no network in them, `bencode`/`metainfo`/`wire` are pure functions over byte slices. API docs: `cargo doc --open`.

## Choosing files

```rust
use rustorrent::engine::AddOptions;
use rustorrent::picker::Priority;

// file numbers are 0-based here (the command line counts from 1)
let how = AddOptions { only_files: vec![0, 2], first_files: vec![2], sequential: true, ..Default::default() };
let t = engine.add_torrent_with(&bytes, "downloads", how).await?;   // or add_magnet_with
for f in t.files() {
    println!("{:?} {}/{} {:?}", f.path, f.done, f.size, f.priority);
}
t.set_file_priorities(&[Priority::Normal, Priority::Skip, Priority::High])?;   // any time
t.set_sequential(false);
```

* A torrent is **complete** when every wanted file is. `bytes_total` and `bytes_done` count the wanted pieces,
  `torrent_size` the whole torrent. Wanting more puts it back to downloading. Trackers are only told `completed`
  once the whole torrent is here.
* Pieces do not line up with files. A piece that holds part of a wanted file is downloaded whole. The part that
  belongs to a skipped file is kept in a side file, `.<info hash>.parts` in the download directory, so the skipped file
  is not created. Want it later and that data moves into it; deleting the torrent with its files removes the side
  file. A skipped file that is already on disk is used as it is.
* The choice is not saved: give the same flags on the next run.
* Sequential order is for reading a file while it arrives. It is worse for the swarm than rarest first.

## Seeding policies

`SeedPolicy { ratio, time, idle }` says when a *completed* torrent stops by itself; the first rule that holds wins.
`ratio` is uploaded bytes over the size of the wanted pieces (the torrent's size when every file is wanted) (so it means the same for a torrent that was complete when added),
`time` is running time since completion, `idle` is running time since anything was last uploaded. Both clocks stand still
while the torrent is paused, and nothing applies while it is still downloading.

```rust
use rustorrent::seeding::SeedPolicy;
use std::time::Duration;

t.set_seed_policy(SeedPolicy { ratio: Some(2.0), time: Some(Duration::from_secs(48 * 3600)), idle: None });
// ... later: t.stats().state == State::Finished, stop_reason == Some(StopReason::Ratio), share_ratio, seeding_time
```

A stop is a pause that records why: sessions close, the tracker is told `stopped`, incoming peers are refused. `resume()`
starts a fresh period, so if the rule still holds (the ratio is already met) it stops again at once: relax the policy first.
Set the default for every torrent in `EngineConfig::seed_policy`; checks run every `seed_check_interval` (1 s). On the
command line any `--seed-*` option implies `--seed`, and the program exits 0 once every torrent has stopped.
