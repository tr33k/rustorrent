//! # rustorrent
//!
//! A BitTorrent engine and protocol library on Tokio. Use it two ways:
//!
//! * **as an engine**: [`engine::Engine`] owns the listener, trackers, DHT, choking and rate limits;
//!   you add a `.torrent` or a magnet link and wait;
//! * **as building blocks**: every layer below it ([`bencode`], [`metainfo`], [`wire`], [`picker`],
//!   [`disk`], [`peer`], ...) is public and usable on its own, e.g. a peer session over any
//!   `AsyncRead + AsyncWrite`.
//!
//! ```no_run
//! use rustorrent::engine::{Engine, EngineConfig};
//!
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! let engine = Engine::start(EngineConfig {
//!     listen: Some("0.0.0.0:6881".parse()?),
//!     download_limit: Some(2 << 20), // 2 MiB/s for everything; per-torrent and per-peer limits stack on top
//!     ..Default::default()
//! })
//! .await?;
//!
//! let torrent = engine.add_torrent_file("ubuntu.iso.torrent", "downloads").await?;
//! torrent.wait_complete().await;
//!
//! for p in torrent.peers() {
//!     println!("{:?} {:?} down {} B/s", p.addr, p.client, p.download_rate);
//! }
//! engine.shutdown_graceful(std::time::Duration::from_secs(5)).await; // tell the trackers we are leaving
//! # Ok(())
//! # }
//! ```
//!
//! ## Layers
//!
//! | module | what it is |
//! |---|---|
//! | [`bencode`], [`metainfo`] | zero-copy decoder/encoder; v1, v2 and hybrid `.torrent` parsing, info-hash over the raw bytes |
//! | [`create`] | making a `.torrent` from a file or folder |
//! | [`wire`] | handshake and BEP 3/6/10/52 messages; partial input is `Ok(None)`, not an error |
//! | [`picker`] | bitfields; O(1)-update rarest-first picker; endgame bookkeeping |
//! | [`storage`], [`disk`] | piece/file layout, file and RAM backends, verify-then-write, threaded recheck |
//! | [`peer`], [`torrent`] | one Tokio task per connection over shared per-torrent state |
//! | [`choker`], [`limiter`], [`seeding`] | tit-for-tat unchoking with an optimistic slot; token buckets; stop-seeding rules |
//! | [`tracker`], [`dht`], [`pex`], [`ext`], [`magnet`] | peer discovery and the extension protocol |
//! | [`webseed`], [`merkle`] | downloading from web servers (BEP 19); the v2 hash trees (BEP 52) |
//! | [`lsd`], [`proxy`], [`ipfilter`] | local peer discovery (BEP 14), SOCKS5, address blocklists |
//! | [`engine`] | ties it together; the API most programs want |
//!
//! `docs/ARCHITECTURE.md` in the repository explains how the pieces cooperate and why they are shaped this way.

pub mod bencode;
pub mod choker;
pub mod create;
pub mod dht;
pub mod disk;
pub mod engine;
pub mod ext;
pub mod ipfilter;
pub mod limiter;
pub mod lsd;
pub mod magnet;
pub mod merkle;
pub mod metainfo;
pub mod mse;
mod partfile;
pub mod peer;
pub mod pex;
pub mod picker;
mod pool;
pub mod proxy;
mod resume;
pub mod seeding;
mod sha256;
pub mod stats;
pub mod storage;
pub mod torrent;
pub mod tracker;
pub mod upnp;
pub mod utp;
pub mod webseed;
pub mod wire;

/// Whether text from a stranger may carry this character to a terminal or a file name: not a control code (which
/// can rewrite the screen) and not a direction override (which can make `gpj.exe` read as `exe.jpg`).
pub(crate) fn printable(c: char) -> bool {
    !(c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

/// SHA-1 of the parts in order, for the places where BitTorrent prescribes it: v1 info and piece hashes (BEP 3), DHT
/// tokens (BEP 5), the allowed-fast set (BEP 6) and encryption keys (MSE). Another algorithm would not interoperate;
/// v2 torrents use SHA-256.
#[doc(hidden)]
pub fn sha1_of(parts: &[&[u8]]) -> [u8; 20] {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new(); // NOSONAR: the protocol requires SHA-1
    parts.iter().for_each(|p| h.update(p));
    h.finalize().into()
}
