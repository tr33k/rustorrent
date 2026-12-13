//! Deterministic mutation fuzzing of every public reader of outside data. A failure prints the input.
//! `RUSTORRENT_FUZZ_ROUNDS` raises the number of inputs per reader.
use rustorrent::{bencode, ext, magnet, metainfo, metainfo::Metainfo, pex, tracker, utp, wire};
use std::panic::{catch_unwind, AssertUnwindSafe};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const NASTY: &[&[u8]] = &[
    b"e",
    b"l",
    b"d",
    b"i",
    b":",
    b"-1",
    b"0:",
    b"9223372036854775807",
    b"18446744073709551615",
    b"i-1e",
    b"\xff\xff\xff\xff",
    b"\0\0\0\0",
    b"\x7f\xff\xff\xff",
    b"\r\n",
    b"%",
    b"&",
    b"..",
    b"/",
];

fn mutate(rng: &mut Rng, seeds: &[Vec<u8>]) -> Vec<u8> {
    let mut v = seeds[rng.below(seeds.len())].clone();
    for _ in 0..=rng.below(6) {
        let at = rng.below(v.len() + 1);
        match rng.below(7) {
            0 | 1 if !v.is_empty() => {
                let i = at.min(v.len() - 1);
                v[i] ^= rng.next() as u8;
            }
            2 => {
                v.splice(at..at, NASTY[rng.below(NASTY.len())].iter().copied());
            }
            3 => {
                let end = (at + 1 + rng.below(16)).min(v.len());
                v.drain(at.min(end)..end);
            }
            4 => v.truncate(at),
            5 => {
                let other = &seeds[rng.below(seeds.len())];
                v.truncate(at);
                v.extend_from_slice(&other[rng.below(other.len())..]);
            }
            _ => {
                let end = (at + 1 + rng.below(32)).min(v.len());
                let piece = v[at.min(end)..end].to_vec();
                v.splice(at..at, piece);
            }
        }
    }
    v
}

fn fuzz(name: &str, seeds: &[&[u8]], run: impl Fn(&[u8])) {
    let rounds: usize = std::env::var("RUSTORRENT_FUZZ_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000);
    let seeds: Vec<Vec<u8>> = seeds.iter().map(|s| s.to_vec()).collect();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ name.len() as u64);
    for i in 0..rounds {
        // every fourth input is pure noise
        let input =
            if i % 4 == 3 { (0..rng.below(300)).map(|_| rng.next() as u8).collect() } else { mutate(&mut rng, &seeds) };
        if catch_unwind(AssertUnwindSafe(|| run(&input))).is_err() {
            panic!("{name} panicked on round {i}: {input:?}");
        }
    }
}

const SINGLE: &[u8] = b"d8:announce14:http://t/a:80/4:infod6:lengthi32768e4:name4:blob12:piece lengthi16384e6:pieces40:AAAAAAAAAAAAAAAAAAAABBBBBBBBBBBBBBBBBBBBee";
const MULTI: &[u8] = b"d13:announce-listll10:udp://t:80ee4:infod5:filesld6:lengthi10e4:pathl1:aeed6:lengthi5e4:pathl3:sub1:beee4:name3:dir12:piece lengthi16384e6:pieces20:AAAAAAAAAAAAAAAAAAAA7:privatei1eee";

#[test]
fn torrent_files() {
    let v2: &[u8] = include_bytes!("data/v2.torrent");
    let hybrid: &[u8] = include_bytes!("data/hybrid.torrent");
    fuzz("metainfo", &[SINGLE, MULTI, v2, hybrid], |b| {
        let _ = bencode::decode(b);
        let _ = metainfo::layers_needed(b);
        if let Ok(m) = Metainfo::parse(b) {
            let n = m.num_pieces();
            assert!(n > 0 || m.total_length == 0);
            for i in [0, n / 2, n.saturating_sub(1), n] {
                let _ = (m.piece_hash(i), m.piece_len(i));
            }
        }
    });
}

#[test]
fn info_dictionaries_from_peers() {
    let whole: &[u8] = include_bytes!("data/v2.torrent");
    let info = &whole[bencode::top_level_span(whole, b"info").unwrap().unwrap()];
    fuzz("info", &[info], |b| {
        let _ = metainfo::layers_needed(b);
    });
}

#[test]
fn peer_messages() {
    let mut hs = b"\x13BitTorrent protocol".to_vec();
    hs.extend([7; 48]);
    let spec = wire::HashSpec { pieces_root: [5; 32], base_layer: 1, index: 0, length: 2, proof_layers: 1 };
    let mut hashes = Vec::new();
    wire::Message::HashRequest(spec).encode_into(&mut hashes);
    wire::Message::Hashes { spec, hashes: &[9; 96] }.encode_into(&mut hashes);
    wire::Message::HashReject(spec).encode_into(&mut hashes);
    let frames: &[&[u8]] = &[
        &hashes,
        b"\0\0\0\0",
        b"\0\0\0\x01\x02",
        b"\0\0\0\x05\x04\0\0\0\x01",
        b"\0\0\0\x0d\x06\0\0\0\0\0\0\0\0\0\0\x40\0",
        b"\0\0\0\x0b\x07\0\0\0\0\0\0\0\0ab",
        b"\0\0\0\x03\x14\0d",
        &hs,
    ];
    fuzz("wire", frames, |b| {
        let _ = wire::Handshake::decode(b);
        let mut at = 0;
        while let Ok(Some((_, used))) = wire::Message::decode(&b[at..]) {
            assert!(used >= 4 && at + used <= b.len());
            at += used;
        }
    });
}

#[test]
fn extension_messages() {
    fuzz(
        "extensions",
        &[
            b"d1:md11:ut_metadatai2e6:ut_pexi1ee13:metadata_sizei500e1:pi6881ee",
            b"d8:msg_typei1e5:piecei0e10:total_sizei3eeabc",
            b"d5:added6:\x01\x02\x03\x04\x1a\xe17:added.f1:\x005:added0:6:added618:000000000000000000e",
        ],
        |b| {
            let _ = ext::parse_handshake(b);
            if let Some(ext::MetaMsg::Request(p)) = ext::parse_metadata_msg(b) {
                let _ = ext::answer_request(&[0; 40_000], p);
            }
            let _ = pex::decode(b);
        },
    );
}

#[test]
fn tracker_replies_magnets_and_utp_packets() {
    fuzz(
        "tracker",
        &[
            b"d8:completei1e10:incompletei2e8:intervali1800e5:peers6:\x01\x02\x03\x04\x1a\xe1e",
            b"d5:peersld2:ip7:1.2.3.44:porti6881eee6:peers618:000000000000000000e",
            b"d14:failure reason4:nopee",
        ],
        |b| {
            let _ = tracker::parse_http_body(b);
        },
    );
    fuzz(
        "magnet",
        &[
            b"magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=a%20b&tr=udp://x:80&x.pe=10.0.0.5:6881",
            b"magnet:?xt=urn:btmh:1220b24727fce1d4e090727407932fdcc0d80ed93752179b3210648a6475626537e7",
        ],
        |b| {
            let _ = magnet::parse(&String::from_utf8_lossy(b));
        },
    );
    fuzz("utp", &[b"\x21\x01\0\x07\0\0\0\x01\0\0\0\x02\0\x01\0\0\0\x05\0\x04\0\x04\xff\0\0\0data"], |b| {
        let _ = utp::parse(b);
    });
}
