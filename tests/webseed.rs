//! Web seeds (BEP 19) against a small range-serving web server on loopback.
use rustorrent::engine::{Engine, EngineConfig};
use sha1::{Digest, Sha1};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PLEN: usize = 32 * 1024;

#[derive(Clone, Copy, PartialEq)]
enum Behaviour {
    Good,
    Lies,
    Missing,
    /// Every first request for a range fails.
    Flaky,
    Redirects,
}

struct Server {
    url: String,
    asked: Arc<Mutex<Vec<String>>>,
}

/// Serves `files` (path, content) by range, on one kept-alive connection after another.
async fn server(files: Vec<(&'static str, Vec<u8>)>, how: Behaviour) -> Server {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/pub", l.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let (files, log) = (files.clone(), log.clone());
            tokio::spawn(async move {
                let mut req = Vec::new();
                loop {
                    let Some(end) = req.windows(4).position(|w| w == b"\r\n\r\n") else {
                        if s.read_buf(&mut req).await.unwrap_or(0) == 0 {
                            return;
                        }
                        continue;
                    };
                    let head = String::from_utf8(req.drain(..end + 4).collect()).unwrap();
                    let path = head.split(' ').nth(1).unwrap().to_string();
                    let range = head.lines().find_map(|l| l.strip_prefix("Range: bytes=")).unwrap();
                    let (from, to) = range.split_once('-').unwrap();
                    let (from, to): (usize, usize) = (from.parse().unwrap(), to.parse().unwrap());
                    let key = format!("{path} {range}");
                    let seen = log.lock().unwrap().contains(&key);
                    log.lock().unwrap().push(key);
                    let body = files.iter().find(|(p, _)| *p == path).map(|(_, c)| c[from..=to].to_vec());
                    let reply = match (how, body) {
                        (Behaviour::Redirects, _) if path.starts_with("/pub") => format!(
                            "HTTP/1.1 302 Found\r\nLocation: /moved{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            &path[4..]
                        )
                        .into_bytes(),
                        (Behaviour::Missing, _) | (_, None) => {
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()
                        }
                        (Behaviour::Flaky, _) if !seen => return,
                        (_, Some(mut body)) => {
                            if how == Behaviour::Lies {
                                body[0] ^= 1;
                            }
                            let mut r = format!("HTTP/1.1 206 Partial\r\nContent-Length: {}\r\n\r\n", body.len())
                                .into_bytes();
                            r.extend(body);
                            r
                        }
                    };
                    if s.write_all(&reply).await.is_err() || how == Behaviour::Redirects && path.starts_with("/pub") {
                        return;
                    }
                }
            });
        }
    });
    Server { url, asked }
}

fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * 31) ^ (i >> 7)) as u8).collect()
}

fn bstr(s: &str) -> String {
    format!("{}:{s}", s.len())
}

/// A torrent of `dir/{a, b}` when `split`, else of one file `blob`, listing `seed`.
fn torrent(data: &[u8], split: Option<usize>, seed: &str) -> Vec<u8> {
    let mut pieces = Vec::new();
    for c in data.chunks(PLEN) {
        pieces.extend_from_slice(&Sha1::digest(c));
    }
    let shape = match split {
        Some(at) => {
            format!("d5:filesld6:lengthi{at}e4:pathl1:aeed6:lengthi{}e4:pathl3:b ceee4:name3:dir", data.len() - at)
        }
        None => format!("d6:lengthi{}e4:name4:blob", data.len()),
    };
    let mut t = format!("d4:info{shape}12:piece lengthi{PLEN}e6:pieces{}:", pieces.len()).into_bytes();
    t.extend(pieces);
    t.extend(format!("e8:url-list{}e", bstr(seed)).bytes());
    t
}

fn out(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("tc-web-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn cfg(local: bool) -> EngineConfig {
    EngineConfig { web_seeds_local: local, ..Default::default() }
}

/// Download from the server alone and compare.
async fn fetched(tag: &str, how: Behaviour, split: Option<usize>) {
    let data = content(300_000);
    let files = match (split, how) {
        (None, _) => vec![("/pub", data.clone()), ("/moved", data.clone())],
        (Some(at), _) => vec![("/pub/dir/a", data[..at].to_vec()), ("/pub/dir/b%20c", data[at..].to_vec())],
    };
    let s = server(files, how).await;
    let d = out(tag);
    let engine = Engine::start(cfg(true)).await.unwrap();
    let h = engine.add_torrent(&torrent(&data, split, &s.url), &d).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), h.wait_complete())
        .await
        .unwrap_or_else(|_| panic!("not complete: {:?} {:?}", h.stats(), s.asked.lock().unwrap()));
    let got = match split {
        Some(_) => [std::fs::read(d.join("dir/a")).unwrap(), std::fs::read(d.join("dir/b c")).unwrap()].concat(),
        None => std::fs::read(d.join("blob")).unwrap(),
    };
    assert!(got == data, "content differs");
    let _ = std::fs::remove_dir_all(d);
}

#[tokio::test]
async fn a_single_file_downloads_from_a_web_seed_alone() {
    fetched("single", Behaviour::Good, None).await;
}

#[tokio::test]
async fn pieces_spanning_files_are_fetched_from_both() {
    fetched("multi", Behaviour::Good, Some(100_000)).await;
}

#[tokio::test]
async fn dropped_connections_are_retried() {
    fetched("flaky", Behaviour::Flaky, None).await;
}

#[tokio::test]
async fn redirects_are_followed() {
    fetched("redirect", Behaviour::Redirects, None).await;
}

/// Run against a useless server and return how often it was asked.
async fn useless(tag: &str, how: Behaviour, local: bool) -> usize {
    let data = content(300_000);
    let s = server(vec![("/pub", data.clone())], how).await;
    let d = out(tag);
    let engine = Engine::start(cfg(local)).await.unwrap();
    let h = engine.add_torrent(&torrent(&data, None, &s.url), &d).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(h.stats().pieces_have, 0);
    let _ = std::fs::remove_dir_all(d);
    // `return`, so the lock is released before `s` goes away
    return s.asked.lock().unwrap().len();
}

#[tokio::test]
async fn a_server_with_wrong_data_is_dropped() {
    let n = useless("lies", Behaviour::Lies, true).await;
    assert!((1..=6).contains(&n), "asked {n} times");
}

#[tokio::test]
async fn a_server_without_the_file_is_dropped() {
    let n = useless("missing", Behaviour::Missing, true).await;
    assert!((1..=2).contains(&n), "asked {n} times");
}

#[tokio::test]
async fn a_torrent_cannot_point_us_at_a_local_server_by_default() {
    assert_eq!(useless("local", Behaviour::Good, false).await, 0);
}
