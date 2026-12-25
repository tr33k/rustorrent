//! Runs the real `rustorrent` binary.
use rustorrent::engine::{Engine, EngineConfig};
use sha1::{Digest, Sha1};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_rustorrent");

fn bstr(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}
fn torrent(name: &str, content: &[u8]) -> Vec<u8> {
    let plen = 32 * 1024;
    let mut pieces = Vec::new();
    for c in content.chunks(plen) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    let mut t = b"d4:infod6:lengthi".to_vec();
    t.extend(content.len().to_string().bytes());
    t.extend(b"e4:name");
    t.extend(bstr(name.as_bytes()));
    t.extend(b"12:piece lengthi32768e6:pieces");
    t.extend(bstr(&pieces));
    t.extend(b"ee");
    t
}
fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * 31) ^ (i >> 7)) as u8).collect()
}
struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("tc-cli-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    fn join(&self, s: &str) -> PathBuf {
        self.0.join(s)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn engine_cfg() -> EngineConfig {
    EngineConfig { listen: Some("127.0.0.1:0".parse().unwrap()), ..Default::default() }
}
/// A seeder engine serving `data` as `name`; returns the engine (keep alive) and the .torrent bytes.
async fn seeder(dir: &Tmp, name: &str, data: &[u8], cfg: EngineConfig) -> (Engine, Vec<u8>) {
    let t = torrent(name, data);
    std::fs::write(dir.join(name), data).unwrap();
    let e = Engine::start(cfg).await.unwrap();
    let h = e.add_torrent(&t, &dir.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.wait_complete()).await.expect("seed check");
    (e, t)
}
fn wait(mut c: Child, secs: u64) -> Output {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if c.try_wait().unwrap().is_some() {
            return c.wait_with_output().unwrap();
        }
        if Instant::now() > end {
            let _ = c.kill();
            let o = c.wait_with_output().unwrap();
            panic!(
                "rustorrent did not exit in {secs}s\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
fn spawn(args: &[&str]) -> Child {
    Command::new(BIN).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
}
fn run(args: &[&str], secs: u64) -> Output {
    wait(spawn(args), secs)
}
fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}
fn p(x: &Path) -> &str {
    x.to_str().unwrap()
}

#[test]
fn help_and_version_succeed() {
    let o = run(&["--help"], 10);
    assert!(o.status.success() && out(&o).contains("USAGE") && out(&o).contains("--down-limit"));
    let o = run(&["-V"], 10);
    assert!(o.status.success() && out(&o).starts_with("rustorrent "));
}

#[test]
fn bad_usage_exits_2_with_a_hint() {
    for args in [&[][..], &["--bogus", "x"][..], &["-p", "99999", "x"][..], &["-d", "fast", "x"][..]] {
        let o = run(args, 10);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
        assert!(err(&o).contains("--help"), "{args:?}: {}", err(&o));
        assert!(out(&o).is_empty());
    }
}

#[test]
fn unusable_inputs_fail_with_a_clear_message() {
    let d = Tmp::new("bad");
    let junk = d.join("junk.torrent");
    std::fs::write(&junk, b"this is not a torrent").unwrap();
    for (arg, needle) in [
        (p(&junk).to_string(), "bad torrent"),
        (p(&d.join("missing.torrent")).to_string(), "i/o error"),
        ("magnet:?dn=nothing".to_string(), "magnet"),
    ] {
        let o = run(&["--no-listen", "--no-dht", "-o", p(&d.0), &arg], 20);
        assert_eq!(o.status.code(), Some(1), "{arg}");
        assert!(err(&o).contains(needle), "{arg}: {}", err(&o));
    }
}

#[tokio::test]
async fn downloads_a_torrent_from_a_peer_and_exits() {
    let (sd, dd) = (Tmp::new("s1"), Tmp::new("d1"));
    let data = content(700_000);
    let (seed, t) = seeder(&sd, "movie.bin", &data, engine_cfg()).await;
    let tf = dd.join("movie.torrent");
    std::fs::write(&tf, &t).unwrap();
    let dl = dd.join("dl");
    let peer = seed.listen_addr().unwrap().to_string();
    let o = tokio::task::spawn_blocking({
        let (tf, dl) = (tf.clone(), dl.clone());
        move || run(&["--no-seed", "--no-listen", "--no-dht", "--peer", &peer, "-o", p(&dl), p(&tf)], 30)
    })
    .await
    .unwrap();
    assert!(o.status.success(), "stdout: {}\nstderr: {}", out(&o), err(&o));
    assert_eq!(std::fs::read(dl.join("movie.bin")).unwrap(), data, "byte-for-byte identical");
    let text = out(&o);
    assert!(text.contains("added movie.bin") && text.contains("finished movie.bin"), "{text}");
}

#[tokio::test]
async fn quiet_mode_prints_nothing_on_success() {
    let (sd, dd) = (Tmp::new("s2"), Tmp::new("d2"));
    let data = content(100_000);
    let (seed, t) = seeder(&sd, "q.bin", &data, engine_cfg()).await;
    let tf = dd.join("q.torrent");
    std::fs::write(&tf, &t).unwrap();
    let peer = seed.listen_addr().unwrap().to_string();
    let o = tokio::task::spawn_blocking({
        let (tf, d) = (tf.clone(), dd.0.clone());
        move || run(&["-q", "--no-seed", "--no-listen", "--no-dht", "--peer", &peer, "-o", p(&d), p(&tf)], 30)
    })
    .await
    .unwrap();
    assert!(o.status.success());
    assert!(out(&o).is_empty() && err(&o).is_empty(), "stdout {:?} stderr {:?}", out(&o), err(&o));
    assert_eq!(std::fs::read(dd.join("q.bin")).unwrap(), data);
}

#[tokio::test]
async fn an_existing_complete_download_is_recognised_without_a_peer() {
    let (sd, dd) = (Tmp::new("s3"), Tmp::new("d3"));
    let data = content(300_000);
    let (_seed, t) = seeder(&sd, "have.bin", &data, engine_cfg()).await;
    std::fs::write(dd.join("have.bin"), &data).unwrap();
    let tf = dd.join("have.torrent");
    std::fs::write(&tf, &t).unwrap();
    let o = tokio::task::spawn_blocking({
        let (tf, d) = (tf.clone(), dd.0.clone());
        move || run(&["--no-seed", "--no-listen", "--no-dht", "-o", p(&d), p(&tf)], 20)
    })
    .await
    .unwrap();
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(out(&o).contains("finished have.bin") && out(&o).contains("0 B downloaded"), "{}", out(&o));
}

#[tokio::test]
async fn a_damaged_file_is_repaired_on_resume() {
    let (sd, dd) = (Tmp::new("s4"), Tmp::new("d4"));
    let data = content(400_000);
    let (seed, t) = seeder(&sd, "fix.bin", &data, engine_cfg()).await;
    let mut bad = data.clone();
    for b in &mut bad[100_000..140_000] {
        *b ^= 0xff; // corrupts two pieces
    }
    std::fs::write(dd.join("fix.bin"), &bad).unwrap();
    let tf = dd.join("fix.torrent");
    std::fs::write(&tf, &t).unwrap();
    let peer = seed.listen_addr().unwrap().to_string();
    let o = tokio::task::spawn_blocking({
        let (tf, d) = (tf.clone(), dd.0.clone());
        move || run(&["--no-seed", "--no-listen", "--no-dht", "--peer", &peer, "-o", p(&d), p(&tf)], 30)
    })
    .await
    .unwrap();
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert_eq!(std::fs::read(dd.join("fix.bin")).unwrap(), data);
}

#[tokio::test]
async fn the_download_limit_is_honoured() {
    let (sd, dd) = (Tmp::new("s5"), Tmp::new("d5"));
    let data = content(600_000);
    let (seed, t) = seeder(&sd, "slow.bin", &data, engine_cfg()).await;
    let tf = dd.join("slow.torrent");
    std::fs::write(&tf, &t).unwrap();
    let peer = seed.listen_addr().unwrap().to_string();
    let t0 = Instant::now();
    let o = tokio::task::spawn_blocking({
        let (tf, d) = (tf.clone(), dd.0.clone());
        move || run(&["-d", "200k", "--no-seed", "--no-listen", "--no-dht", "--peer", &peer, "-o", p(&d), p(&tf)], 60)
    })
    .await
    .unwrap();
    let took = t0.elapsed();
    eprintln!("--- what the user sees ---\n{}", out(&o));
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    // 600 KB at 200 KiB/s is about 3 s (a ~100 ms burst is free)
    assert!(took > Duration::from_millis(1800), "finished in {took:?}: the limit was ignored");
    assert_eq!(std::fs::read(dd.join("slow.bin")).unwrap(), data);
}

#[tokio::test]
async fn seed_mode_keeps_serving_after_it_has_the_data() {
    let (sd, cd, ld) = (Tmp::new("s6"), Tmp::new("c6"), Tmp::new("l6"));
    let data = content(500_000);
    let (_origin, t) = seeder(&sd, "keep.bin", &data, engine_cfg()).await;
    // the CLI already has the file, so with --seed it seeds at once
    std::fs::write(cd.join("keep.bin"), &data).unwrap();
    let tf = cd.join("keep.torrent");
    std::fs::write(&tf, &t).unwrap();
    let mut child = spawn(&["--seed", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)]);
    let mut stderr = child.stderr.take().unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    // keep reading stdout in the background so the CLI is never blocked on a full pipe, and keep what it said
    let (port_tx, port_rx) = std::sync::mpsc::channel();
    let said = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let said2 = said.clone();
    std::thread::spawn(move || {
        let mut sent = false;
        for l in lines.map_while(Result::ok) {
            if !sent {
                if let Some(rest) = l.strip_prefix("listening on port ") {
                    let _ = port_tx.send(rest.trim().parse::<u16>().unwrap());
                    sent = true;
                }
            }
            said2.lock().unwrap().push_str(&format!("{l}\n"));
        }
    });
    let port = port_rx.recv_timeout(Duration::from_secs(20)).expect("the CLI never reported its port");
    // the port is open before the torrent is registered: wait until it is, as a real peer would retry
    let ready = Instant::now() + Duration::from_secs(20);
    while !said.lock().unwrap().contains("finished keep.bin") {
        assert!(Instant::now() < ready, "the CLI never got to seeding");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(port > 0);
    let leech = Engine::start(EngineConfig { listen: None, ..Default::default() }).await.unwrap();
    let h = leech.add_torrent(&t, &ld.0).await.unwrap();
    h.add_peer(format!("127.0.0.1:{port}").parse().unwrap());
    let got = tokio::time::timeout(Duration::from_secs(20), h.wait_complete()).await;
    let alive = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let child = tokio::task::spawn_blocking(move || child.wait().map(|_| child)).await.unwrap();
    drop(child);
    let mut errtext = String::new();
    let _ = std::io::Read::read_to_string(&mut stderr, &mut errtext);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let ctx = format!("\nCLI stdout:\n{}\nCLI stderr:\n{errtext}\nleecher: {:?}", said.lock().unwrap(), h.stats());
    got.unwrap_or_else(|_| panic!("the seeding CLI did not serve the leecher{ctx}"));
    assert!(alive, "--seed must not exit after finishing{ctx}");
    assert_eq!(std::fs::read(ld.join("keep.bin")).unwrap(), data);
}

#[tokio::test]
async fn a_failed_torrent_among_good_ones_gives_a_failure_status_but_finishes_the_rest() {
    let (sd, dd) = (Tmp::new("s7"), Tmp::new("d7"));
    let data = content(120_000);
    let (seed, t) = seeder(&sd, "ok.bin", &data, engine_cfg()).await;
    let good = dd.join("ok.torrent");
    std::fs::write(&good, &t).unwrap();
    let bad = dd.join("bad.torrent");
    std::fs::write(&bad, b"nonsense").unwrap();
    let peer = seed.listen_addr().unwrap().to_string();
    let o = tokio::task::spawn_blocking({
        let (g, b, d) = (good.clone(), bad.clone(), dd.0.clone());
        move || run(&["--no-seed", "--no-listen", "--no-dht", "--peer", &peer, "-o", p(&d), p(&b), p(&g)], 30)
    })
    .await
    .unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("bad torrent"));
    assert_eq!(std::fs::read(dd.join("ok.bin")).unwrap(), data, "the good torrent still completed");
}

#[tokio::test]
async fn a_peer_that_is_not_up_yet_is_retried() {
    let (sd, dd) = (Tmp::new("s8"), Tmp::new("d8"));
    let data = content(150_000);
    let t = torrent("late.bin", &data);
    std::fs::write(sd.join("late.bin"), &data).unwrap();
    let tf = dd.join("late.torrent");
    std::fs::write(&tf, &t).unwrap();
    // A port nobody listens on yet, and that nobody is handed meanwhile: below the range the system gives out for
    // port 0 and for outgoing connections, which other tests draw from all the time.
    let port = (20_000 + (std::process::id() % 5_000) as u16..30_000)
        .find(|&p| std::net::TcpListener::bind(("127.0.0.1", p)).is_ok())
        .expect("a free port");
    let peer = format!("127.0.0.1:{port}");
    let mut child = tokio::task::spawn_blocking({
        let (tf, d) = (tf.clone(), dd.0.clone());
        move || spawn(&["--no-seed", "--no-listen", "--no-dht", "--peer", &peer, "-o", p(&d), p(&tf)])
    })
    .await
    .unwrap();
    // "added" is printed just before the first dial. Wait for it, then let that dial be refused.
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let rest = tokio::task::spawn_blocking(move || {
        for l in lines.by_ref() {
            if l.as_ref().is_ok_and(|l| l.starts_with("added late.bin")) {
                break;
            }
        }
        lines // keep the pipe open and drained afterwards
    })
    .await
    .unwrap();
    std::thread::spawn(move || rest.for_each(drop));
    // (Windows takes about 2 s to report a refused connection to a closed port, so wait well past that)
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert!(child.try_wait().unwrap().is_none(), "nothing to download from yet, so it must still be running");
    let e = Engine::start(EngineConfig {
        listen: Some(format!("127.0.0.1:{port}").parse().unwrap()),
        ..Default::default()
    })
    .await
    .unwrap();
    let h = e.add_torrent(&t, &sd.0).await.unwrap();
    h.wait_complete().await;
    let o = tokio::task::spawn_blocking(move || wait(child, 25)).await.unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(std::fs::read(dd.join("late.bin")).unwrap(), data);
}

#[test]
fn a_finished_download_goes_on_seeding_without_being_asked() {
    let (cd, tf) = seeding_setup("s0", "dflt.bin");
    let mut c = spawn_with_stdin(&["--plain", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)]);
    std::thread::sleep(Duration::from_secs(3));
    let alive = c.try_wait().unwrap().is_none();
    {
        use std::io::Write;
        let _ = writeln!(c.stdin.take().unwrap(), "quit");
    }
    let o = wait(c, 30);
    assert!(alive, "it must not exit when the download is complete:\n{}", out(&o));
    assert!(o.status.success(), "{}", err(&o));
}

#[test]
fn seed_time_ends_the_run_by_itself_after_that_long() {
    let cd = Tmp::new("t2");
    let data = content(200_000);
    let t = torrent("timed.bin", &data);
    std::fs::write(cd.join("timed.bin"), &data).unwrap(); // already complete: it seeds at once
    let tf = cd.join("timed.torrent");
    std::fs::write(&tf, &t).unwrap();
    let t0 = Instant::now();
    let o = run(&["--seed-time", "2s", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)], 30);
    let took = t0.elapsed();
    assert!(o.status.success(), "exit {:?}: {}{}", o.status.code(), out(&o), err(&o));
    assert!(took >= Duration::from_millis(1800), "ended after only {took:?}");
    assert!(out(&o).contains("stopped seeding timed.bin: seeding time reached"), "{}", out(&o));
}

#[test]
fn no_seed_option_means_the_run_ends_when_the_download_does() {
    let cd = Tmp::new("t3");
    let data = content(100_000);
    let t = torrent("plain.bin", &data);
    std::fs::write(cd.join("plain.bin"), &data).unwrap();
    let tf = cd.join("plain.torrent");
    std::fs::write(&tf, &t).unwrap();
    let o = run(&["--no-seed", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)], 30);
    assert!(o.status.success());
    assert!(!out(&o).contains("stopped seeding"), "{}", out(&o));
}

#[tokio::test]
async fn seed_ratio_serves_until_the_ratio_then_exits_successfully() {
    let (cd, ld) = (Tmp::new("t4"), Tmp::new("t5"));
    let data = content(300_000);
    let t = torrent("ratio.bin", &data);
    std::fs::write(cd.join("ratio.bin"), &data).unwrap();
    let tf = cd.join("ratio.torrent");
    std::fs::write(&tf, &t).unwrap();
    // whatever happens below, never leave the binary running
    struct Reaper(Child);
    impl Drop for Reaper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut reaper = Reaper(spawn(&["--seed-ratio", "1", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)]));
    let child = &mut reaper.0;
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let (port_tx, port_rx) = std::sync::mpsc::channel();
    let said = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let said2 = said.clone();
    std::thread::spawn(move || {
        let mut sent = false;
        for l in lines.map_while(Result::ok) {
            if !sent {
                if let Some(rest) = l.strip_prefix("listening on port ") {
                    let _ = port_tx.send(rest.trim().parse::<u16>().unwrap());
                    sent = true;
                }
            }
            said2.lock().unwrap().push_str(&format!("{l}\n"));
        }
    });
    let port = port_rx.recv_timeout(Duration::from_secs(20)).expect("the CLI never reported its port");
    let ready = Instant::now() + Duration::from_secs(20);
    while !said.lock().unwrap().contains("finished ratio.bin") {
        assert!(Instant::now() < ready, "the CLI never got to seeding");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(child.try_wait().unwrap().is_none(), "it must keep seeding until somebody has taken a full copy");
    let leech = Engine::start(EngineConfig { listen: None, ..Default::default() }).await.unwrap();
    let h = leech.add_torrent(&t, &ld.0).await.unwrap();
    h.add_peer(format!("127.0.0.1:{port}").parse().unwrap());
    tokio::time::timeout(Duration::from_secs(20), h.wait_complete()).await.expect("the CLI did not serve the leecher");
    let end = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < end, "it did not exit after the ratio was reached\n{}", said.lock().unwrap());
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(status.success(), "exit {status:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let text = said.lock().unwrap().clone();
    assert!(text.contains("stopped seeding ratio.bin: share ratio reached"), "{text}");
    assert_eq!(std::fs::read(ld.join("ratio.bin")).unwrap(), data);
}

// ------------------------------------------------------------------ display modes, commands, config

/// A strict JSON checker (RFC 8259 grammar), so the JSON mode is verified as JSON and not as "has braces".
fn valid_json(s: &str) -> bool {
    fn ws(b: &[u8], i: &mut usize) {
        while *i < b.len() && matches!(b[*i], b' ' | b'\t' | b'\n' | b'\r') {
            *i += 1;
        }
    }
    fn string(b: &[u8], i: &mut usize) -> bool {
        if b.get(*i) != Some(&b'"') {
            return false;
        }
        *i += 1;
        while *i < b.len() {
            match b[*i] {
                b'"' => {
                    *i += 1;
                    return true;
                }
                b'\\' => match b.get(*i + 1) {
                    Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => *i += 2,
                    Some(b'u') if b.len() >= *i + 6 && b[*i + 2..*i + 6].iter().all(u8::is_ascii_hexdigit) => *i += 6,
                    _ => return false,
                },
                c if c < 0x20 => return false,
                _ => *i += 1,
            }
        }
        false
    }
    fn number(b: &[u8], i: &mut usize) -> bool {
        let st = *i;
        if b.get(*i) == Some(&b'-') {
            *i += 1;
        }
        let digits = |i: &mut usize| {
            let s = *i;
            while *i < b.len() && b[*i].is_ascii_digit() {
                *i += 1;
            }
            *i > s
        };
        if b.get(*i) == Some(&b'0') {
            *i += 1;
        } else if !digits(i) {
            return false;
        }
        if b.get(*i) == Some(&b'.') {
            *i += 1;
            if !digits(i) {
                return false;
            }
        }
        if matches!(b.get(*i), Some(b'e' | b'E')) {
            *i += 1;
            if matches!(b.get(*i), Some(b'+' | b'-')) {
                *i += 1;
            }
            if !digits(i) {
                return false;
            }
        }
        *i > st
    }
    fn value(b: &[u8], i: &mut usize, depth: usize) -> bool {
        if depth > 32 {
            return false;
        }
        ws(b, i);
        match b.get(*i) {
            Some(b'{') => {
                *i += 1;
                ws(b, i);
                if b.get(*i) == Some(&b'}') {
                    *i += 1;
                    return true;
                }
                loop {
                    ws(b, i);
                    if !string(b, i) {
                        return false;
                    }
                    ws(b, i);
                    if b.get(*i) != Some(&b':') {
                        return false;
                    }
                    *i += 1;
                    if !value(b, i, depth + 1) {
                        return false;
                    }
                    ws(b, i);
                    match b.get(*i) {
                        Some(b',') => *i += 1,
                        Some(b'}') => {
                            *i += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b'[') => {
                *i += 1;
                ws(b, i);
                if b.get(*i) == Some(&b']') {
                    *i += 1;
                    return true;
                }
                loop {
                    if !value(b, i, depth + 1) {
                        return false;
                    }
                    ws(b, i);
                    match b.get(*i) {
                        Some(b',') => *i += 1,
                        Some(b']') => {
                            *i += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b'"') => string(b, i),
            Some(b't') if b[*i..].starts_with(b"true") => {
                *i += 4;
                true
            }
            Some(b'f') if b[*i..].starts_with(b"false") => {
                *i += 5;
                true
            }
            Some(b'n') if b[*i..].starts_with(b"null") => {
                *i += 4;
                true
            }
            Some(_) => number(b, i),
            None => false,
        }
    }
    let b = s.as_bytes();
    let mut i = 0;
    let ok = value(b, &mut i, 0);
    ws(b, &mut i);
    ok && i == b.len()
}

#[test]
fn the_json_validator_itself_is_strict() {
    for good in [r#"{}"#, r#"{"a":1,"b":[true,false,null,-1.5e3,"x\"y\u00e9"],"c":{"d":0}}"#, "[]", "0", r#""s""#] {
        assert!(valid_json(good), "{good}");
    }
    for bad in [
        "",
        "{",
        r#"{"a":}"#,
        r#"{"a":1,}"#,
        "[1,]",
        "NaN",
        r#"{"a":nan}"#,
        "01",
        "1.",
        r#"{"a":"\x"}"#,
        "{} {}",
        "'a'",
        "{\"a\":\"\n\"}",
        "-",
    ] {
        assert!(!valid_json(bad), "{bad:?} should be rejected");
    }
}

fn seeding_setup(tag: &str, name: &str) -> (Tmp, PathBuf) {
    let cd = Tmp::new(&format!("ui-{tag}"));
    let data = content(200_000);
    std::fs::write(cd.join(name), &data).unwrap(); // complete already: it seeds at once
    let tf = cd.join(&format!("{name}.torrent"));
    std::fs::write(&tf, torrent(name, &data)).unwrap();
    (cd, tf)
}

#[test]
fn json_mode_writes_only_valid_json_one_object_per_line_with_the_expected_events() {
    let (cd, tf) = seeding_setup("j1", "js.bin");
    let o = run(&["--json", "--seed-time", "2s", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)], 30);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let text = out(&o);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() >= 5, "{text}");
    for l in &lines {
        assert!(valid_json(l), "not valid JSON: {l}");
        assert!(l.contains(r#""event":""#) && l.contains(r#""t":"#), "every record has a time and an event: {l}");
    }
    for ev in ["listening", "added", "finished", "stats", "stopped", "summary"] {
        assert!(lines.iter().any(|l| l.contains(&format!(r#""event":"{ev}""#))), "no {ev} event in\n{text}");
    }
    let added = lines.iter().find(|l| l.contains(r#""event":"added""#)).unwrap();
    assert!(added.contains(r#""name":"js.bin""#) && added.contains(r#""bytes":200000"#), "{added}");
    let hash = added.split(r#""info_hash":""#).nth(1).unwrap().split('"').next().unwrap();
    assert!(hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()), "{hash}");
    let stopped = lines.iter().find(|l| l.contains(r#""event":"stopped""#)).unwrap();
    assert!(stopped.contains("seeding time reached"), "{stopped}");
    assert!(!text.contains("finished js.bin"), "no human text mixed into the stream");
    assert!(!text.contains('\x1b'));
}

#[test]
fn quiet_silences_the_json_stream_too() {
    let (cd, tf) = seeding_setup("j2", "q.bin");
    let o = run(&["--json", "-q", "--seed-time", "1s", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)], 30);
    assert!(o.status.success());
    assert!(out(&o).is_empty() && err(&o).is_empty(), "{:?} {:?}", out(&o), err(&o));
}

#[test]
fn the_dashboard_can_be_forced_and_draws_the_expected_sections() {
    let (cd, tf) = seeding_setup("d1", "dash.bin");
    let o = run(
        &["--dash", "--no-color", "--width", "100", "--seed-time", "2s", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)],
        30,
    );
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let text = out(&o);
    for needle in ["rustorrent ", "dash.bin", "SEEDING", "ratio", "Copies", "in the swarm", "\x1b[K"] {
        assert!(text.contains(needle), "{needle:?} missing from {text:?}");
    }
    assert!(text.contains("\x1b[") && text.contains("A\r"), "frames are redrawn in place");
    assert!(!text.contains("\x1b[3"), "--no-color means no colour codes");
    assert!(text.contains("stopped seeding dash.bin"), "events still print, above the dashboard");
}

#[test]
fn colour_is_on_for_the_dashboard_unless_switched_off() {
    let (cd, tf) = seeding_setup("d2", "col.bin");
    let a = ["--dash", "--seed-time", "1s", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)];
    assert!(out(&run(&a, 30)).contains("\x1b[36mSEEDING"), "seeding is cyan");
    let o = Command::new(BIN).args(a).env("NO_COLOR", "1").stdin(Stdio::null()).output().unwrap();
    assert!(
        o.status.success(),
        "exit {:?}: {}{}",
        o.status.code(),
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!out(&o).contains("\x1b[36m"), "NO_COLOR is honoured: {:?}", out(&o));
}

fn spawn_with_stdin(args: &[&str]) -> Child {
    Command::new(BIN).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
}

#[test]
fn typed_commands_work_while_running_and_a_rule_set_at_runtime_ends_the_run() {
    use std::io::Write;
    let (cd, tf) = seeding_setup("c1", "cmd.bin");
    let mut c = spawn_with_stdin(&["--seed", "--plain", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)]);
    {
        let mut si = c.stdin.take().unwrap();
        for l in ["status", "bogus", "down 500k", "up off", "pause 7", "view 1", "seed ratio 99", "seed time 1s", ""] {
            writeln!(si, "{l}").unwrap();
        }
        // stdin stays open until the program ends: the end of input must not matter either way
        let o = wait(c, 30);
        let text = out(&o);
        assert!(o.status.success(), "{text}{}", err(&o));
        for needle in [
            "[1] cmd.bin",
            "> unknown command 'bogus' (type help)",
            "> download limit: 500.0 KiB/s",
            "> upload limit: unlimited",
            "> there is no torrent 7 (1..1)",
            "> showing torrent 1",
            "> seeding: ratio 99, time 1s, keeps seeding after completion",
            "stopped seeding cmd.bin: seeding time reached",
        ] {
            assert!(text.contains(needle), "{needle:?} missing from\n{text}");
        }
        drop(si);
    }
}

#[test]
fn quit_ends_a_seeding_run_cleanly_and_help_lists_the_commands() {
    use std::io::Write;
    let (cd, tf) = seeding_setup("c2", "quit.bin");
    let mut c = spawn_with_stdin(&["--seed", "--plain", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)]);
    let mut si = c.stdin.take().unwrap();
    writeln!(si, "help").unwrap();
    writeln!(si, "q").unwrap();
    let o = wait(c, 30);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let text = out(&o);
    assert!(
        text.contains("commands (one per line") && text.contains("pause [N|all]") && text.contains("seed ratio"),
        "{text}"
    );
    assert!(!text.contains("stopped seeding"), "quitting is not a policy stop");
    drop(si);
}

#[test]
fn closing_stdin_does_not_stop_the_run() {
    let (cd, tf) = seeding_setup("c3", "eof.bin");
    // stdin is /dev/null-like (already at end of input): --seed-time alone decides when this ends
    let t0 = Instant::now();
    let o = run(&["--seed-time", "2s", "--plain", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)], 30);
    assert!(
        o.status.success() && t0.elapsed() >= Duration::from_millis(1800),
        "ended after {:?}\n{}",
        t0.elapsed(),
        out(&o)
    );
}

#[test]
fn no_input_never_reads_stdin() {
    use std::io::Write;
    let (cd, tf) = seeding_setup("c4", "ni.bin");
    let mut c = spawn_with_stdin(&[
        "--seed-time",
        "2s",
        "--no-input",
        "--plain",
        "--no-dht",
        "-p",
        "0",
        "-o",
        p(&cd.0),
        p(&tf),
    ]);
    let mut si = c.stdin.take().unwrap();
    let _ = writeln!(si, "quit"); // would end it at once if it were read
    let t0 = Instant::now();
    let o = wait(c, 30);
    assert!(o.status.success() && t0.elapsed() >= Duration::from_millis(1800), "{}", out(&o));
    assert!(!out(&o).contains("quitting"));
}

#[test]
fn a_config_file_supplies_options_and_the_command_line_wins() {
    let (cd, tf) = seeding_setup("f1", "conf.bin");
    let cfgfile = cd.join("my.conf");
    std::fs::write(
        &cfgfile,
        format!("# test settings\nseed-time = 60s   # far too long on purpose\nno-dht\nport = 0\nplain\noutput = {}\ntorrent = {}\n", p(&cd.0), p(&tf)),
    )
    .unwrap();
    let t0 = Instant::now();
    let o = run(&["--config", p(&cfgfile), "--seed-time", "1s"], 30);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(t0.elapsed() < Duration::from_secs(20), "the file's 60s must lose to --seed-time 1s");
    assert!(out(&o).contains("stopped seeding conf.bin: seeding time reached"), "{}", out(&o));
}

#[test]
fn bad_config_files_are_usage_errors() {
    let d = Tmp::new("ui-f2");
    let bad = d.join("bad.conf");
    std::fs::write(&bad, "two words here\n").unwrap();
    let o = run(&["--config", p(&bad), "x.torrent"], 10);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("bad.conf") && err(&o).contains("line 1"), "{}", err(&o));
    let unknown = d.join("unknown.conf");
    std::fs::write(&unknown, "frobnicate = 3\n").unwrap();
    let o = run(&["--config", p(&unknown), "x.torrent"], 10);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("unknown option '--frobnicate'"), "{}", err(&o));
    let o = run(&["--config", p(&d.join("missing.conf")), "x.torrent"], 10);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("cannot read config"), "{}", err(&o));
    let o = run(&["--pipeline", "100", "--pipeline-max", "10", "x.torrent"], 10);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("cannot be larger than --pipeline-max"), "{}", err(&o));
}

#[tokio::test]
async fn a_download_works_with_a_pile_of_tuning_flags_set() {
    let (sd, dd) = (Tmp::new("ui-t6"), Tmp::new("ui-t7"));
    let data = content(600_000);
    let (seed, t) = seeder(&sd, "tuned.bin", &data, engine_cfg()).await;
    let tf = dd.join("tuned.torrent");
    std::fs::write(&tf, &t).unwrap();
    let dl = dd.join("dl");
    let peer = seed.listen_addr().unwrap().to_string();
    let o = tokio::task::spawn_blocking({
        let (tf, dl) = (tf.clone(), dl.clone());
        move || {
            run(
                &[
                    "--no-seed",
                    "--no-listen",
                    "--no-dht",
                    "--no-pex",
                    "--peer",
                    &peer,
                    "--max-peers",
                    "5",
                    "--max-connections",
                    "20",
                    "--connect-timeout",
                    "3s",
                    "--handshake-timeout",
                    "3s",
                    "--socket-buffer",
                    "64k",
                    "--recheck-threads",
                    "1",
                    "--pipeline",
                    "4",
                    "--pipeline-max",
                    "8",
                    "--active-pieces",
                    "2",
                    "--request-timeout",
                    "10s",
                    "--keepalive",
                    "30s",
                    "--idle-timeout",
                    "60s",
                    "--unchoke-slots",
                    "2",
                    "--rechoke-interval",
                    "2s",
                    "--optimistic-rounds",
                    "0",
                    "--snub-timeout",
                    "5s",
                    "--no-endgame",
                    "--endgame-pieces",
                    "1",
                    "--endgame-copies",
                    "1",
                    "--max-hash-failures",
                    "5",
                    "--num-want",
                    "10",
                    "--tracker-timeout",
                    "3s",
                    "--seed-check-interval",
                    "200ms",
                    "--plain",
                    "-o",
                    p(&dl),
                    p(&tf),
                ],
                60,
            )
        }
    })
    .await
    .unwrap();
    assert!(o.status.success(), "stdout: {}\nstderr: {}", out(&o), err(&o));
    assert_eq!(std::fs::read(dl.join("tuned.bin")).unwrap(), data);
}

#[tokio::test]
async fn a_tuning_flag_really_changes_behaviour_not_just_parsing() {
    // Two identical throttled downloads at the same time: one with the pipeline pinned to a single request,
    // one with the default. The JSON peer records report how many block requests are outstanding per peer.
    let (sd, dd) = (Tmp::new("ui-t8"), Tmp::new("ui-t9"));
    let data = content(1_500_000);
    let (seed, t) = seeder(&sd, "narrow.bin", &data, engine_cfg()).await;
    let tf = dd.join("narrow.torrent");
    std::fs::write(&tf, &t).unwrap();
    let peer = seed.listen_addr().unwrap().to_string();
    let go = |dir: &str, extra: &[&str]| {
        let dl = dd.join(dir);
        let mut a: Vec<String> = [
            "--no-seed",
            "--no-listen",
            "--no-dht",
            "--no-pex",
            "--json",
            "-d",
            "150k",
            "--peer",
            &peer,
            "-o",
            p(&dl),
            p(&tf),
        ]
        .map(String::from)
        .to_vec();
        a.extend(extra.iter().map(ToString::to_string));
        tokio::task::spawn_blocking(move || {
            let a: Vec<&str> = a.iter().map(String::as_str).collect();
            run(&a, 120)
        })
    };
    let (narrow, wide) = (go("narrow", &["--pipeline", "1", "--pipeline-max", "1"]), go("wide", &[]));
    let (narrow, wide) = (narrow.await.unwrap(), wide.await.unwrap());
    for (o, dir) in [(&narrow, "narrow"), (&wide, "wide")] {
        assert!(o.status.success(), "{dir}: {}{}", out(o), err(o));
        assert_eq!(std::fs::read(dd.join(dir).join("narrow.bin")).unwrap(), data, "{dir}");
        assert!(out(o).lines().all(valid_json), "{dir}");
    }
    let in_flight = |o: &Output| -> Vec<u64> {
        out(o)
            .lines()
            .filter(|l| l.contains(r#""event":"peer""#))
            .map(|l| l.split(r#""in_flight":"#).nth(1).unwrap().split(['}', ',']).next().unwrap().parse().unwrap())
            .collect()
    };
    let (n, w) = (in_flight(&narrow), in_flight(&wide));
    assert!(!n.is_empty() && !w.is_empty(), "no peer records: narrow {n:?} wide {w:?}\n{}", out(&narrow));
    assert!(
        n.iter().all(|&x| x <= 1),
        "--pipeline 1 --pipeline-max 1 must keep at most one request outstanding: {n:?}"
    );
    assert!(w.iter().any(|&x| x > 1), "the default pipeline keeps several outstanding: {w:?}");
}

// ------------------------------------------------------------------ transports

/// The `transport` of every peer record in a JSON run.
fn transports(o: &Output) -> Vec<String> {
    out(o)
        .lines()
        .filter(|l| l.contains(r#""event":"peer""#))
        .map(|l| l.split(r#""transport":""#).nth(1).unwrap().split('"').next().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn the_transport_flags_decide_which_protocol_carries_the_download() {
    use rustorrent::engine::UtpMode;
    // slow enough (7 s) that the five-second peer record is written at least once
    let data = content(700_000);
    for (tag, flag, seed_mode, want) in
        [("ui-u1", "--utp-only", UtpMode::Only, "utp"), ("ui-u2", "--no-utp", UtpMode::Off, "tcp")]
    {
        let (sd, dd) = (Tmp::new(tag), Tmp::new(&format!("{tag}d")));
        let (seed, t) = seeder(&sd, "t.bin", &data, EngineConfig { utp: seed_mode, ..engine_cfg() }).await;
        let tf = dd.join("t.torrent");
        std::fs::write(&tf, &t).unwrap();
        let peer = seed.listen_addr().unwrap().to_string();
        let dl = dd.join("dl");
        let args: Vec<String> = [
            "--no-seed",
            "--no-listen",
            "--no-dht",
            "--no-pex",
            "--json",
            flag,
            "-d",
            "100k",
            "--peer",
            &peer,
            "-o",
            p(&dl),
            p(&tf),
        ]
        .map(String::from)
        .to_vec();
        let o = tokio::task::spawn_blocking(move || {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            run(&a, 120)
        })
        .await
        .unwrap();
        assert!(o.status.success(), "{flag}: {}{}", out(&o), err(&o));
        assert_eq!(std::fs::read(dl.join("t.bin")).unwrap(), data, "{flag}");
        let ts = transports(&o);
        assert!(!ts.is_empty(), "{flag}: no peer records\n{}", out(&o));
        assert!(ts.iter().all(|t| t == want), "{flag} must connect over {want}: {ts:?}");
    }
}

// ------------------------------------------------------------------ commands have effects, not just replies

/// stdout of `child`, collected in the background so the child never blocks on a full pipe.
fn collect(child: &mut Child) -> std::sync::Arc<std::sync::Mutex<String>> {
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let said = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let s2 = said.clone();
    std::thread::spawn(move || {
        for l in lines.map_while(Result::ok) {
            s2.lock().unwrap().push_str(&format!("{l}\n"));
        }
    });
    said
}
fn until_said(said: &std::sync::Arc<std::sync::Mutex<String>>, needle: &str, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if said.lock().unwrap().contains(needle) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    false
}
struct Reaper(Child);
impl Drop for Reaper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn the_down_command_really_throttles_a_running_download() {
    use std::io::Write;
    let (sd, dd) = (Tmp::new("ui-e1"), Tmp::new("ui-e2"));
    let data = content(600_000);
    let (seed, t) = seeder(&sd, "typed.bin", &data, engine_cfg()).await;
    let tf = dd.join("typed.torrent");
    std::fs::write(&tf, &t).unwrap();
    let peer = seed.listen_addr().unwrap().to_string();
    let t0 = Instant::now();
    let o = tokio::task::spawn_blocking({
        let (tf, d) = (tf.clone(), dd.0.clone());
        move || {
            let mut c = spawn_with_stdin(&[
                "--no-seed",
                "--no-listen",
                "--no-dht",
                "--plain",
                "--peer",
                &peer,
                "-o",
                p(&d),
                p(&tf),
            ]);
            let mut si = c.stdin.take().unwrap();
            writeln!(si, "down 200k").unwrap(); // typed, not a flag
            let o = wait(c, 60);
            drop(si);
            o
        }
    })
    .await
    .unwrap();
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(out(&o).contains("> download limit: 200.0 KiB/s"), "{}", out(&o));
    assert!(t0.elapsed() > Duration::from_millis(1800), "took {:?}: the typed limit was ignored", t0.elapsed());
    assert_eq!(std::fs::read(dd.join("typed.bin")).unwrap(), data);
}

#[tokio::test]
async fn pause_stops_a_download_and_resume_lets_it_finish() {
    use std::io::Write;
    let (sd, dd) = (Tmp::new("ui-e3"), Tmp::new("ui-e4"));
    let data = content(900_000);
    let (seed, t) = seeder(&sd, "pz.bin", &data, engine_cfg()).await;
    let tf = dd.join("pz.torrent");
    std::fs::write(&tf, &t).unwrap();
    let peer = seed.listen_addr().unwrap().to_string();
    let (d, tf2, data2) = (dd.0.clone(), tf.clone(), data.clone());
    // all the waiting happens on a blocking thread: the seeder lives on this test's runtime and must keep running
    let (ok, text) = tokio::task::spawn_blocking(move || {
        let mut c = spawn_with_stdin(&[
            "--no-seed",
            "--no-listen",
            "--no-dht",
            "--plain",
            "-d",
            "150k",
            "--peer",
            &peer,
            "-o",
            p(&d),
            p(&tf2),
        ]);
        let mut si = c.stdin.take().unwrap();
        let said = collect(&mut c);
        let mut reaper = Reaper(c);
        assert!(until_said(&said, "added pz.bin", 20));
        // let some data arrive first, so there is something to be paused in the middle of
        let started = Instant::now();
        while std::fs::metadata(d.join("pz.bin")).map(|m| m.len()).unwrap_or(0) == 0
            && started.elapsed() < Duration::from_secs(20)
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(1200));
        writeln!(si, "pause").unwrap();
        assert!(until_said(&said, "> paused 1 torrent(s)", 10));
        std::thread::sleep(Duration::from_millis(800)); // let anything already in flight land
        let matching = |name: &str| -> usize {
            std::fs::read(d.join(name))
                .map(|b| b.iter().zip(&data2).filter(|(a, b)| a == b && **a != 0).count())
                .unwrap_or(0)
        };
        let before = matching("pz.bin");
        assert!(before > 0 && before < data2.len(), "paused mid-download ({before} of {} bytes)", data2.len());
        std::thread::sleep(Duration::from_millis(3000)); // 450 KB more at 150 KiB/s if it were still going
        assert_eq!(matching("pz.bin"), before, "no bytes may arrive while paused");
        assert!(
            reaper.0.try_wait().unwrap().is_none() && !said.lock().unwrap().contains("finished pz.bin"),
            "paused, so not finished"
        );
        writeln!(si, "resume").unwrap();
        let finished = until_said(&said, "finished pz.bin", 60);
        let _ = writeln!(si, "quit"); // it may already have exited by itself: with --no-seed it ends with the download
        let st = reaper.0.wait().unwrap();
        let text = said.lock().unwrap().clone();
        (finished && st.success(), text)
    })
    .await
    .unwrap();
    assert!(ok, "it must finish after resume, and exit 0:\n{text}");
    assert_eq!(std::fs::read(dd.join("pz.bin")).unwrap(), data);
}

#[tokio::test]
async fn add_starts_another_torrent_while_running() {
    use std::io::Write;
    let (sa, sb, dd) = (Tmp::new("ui-e5"), Tmp::new("ui-e6"), Tmp::new("ui-e7"));
    let (da, db) = (content(150_000), content(420_000));
    // the CLI already has A in full; B has to come from the seeder engine
    let ta = torrent("a.bin", &da);
    std::fs::write(dd.join("a.bin"), &da).unwrap();
    let tfa = dd.join("a.torrent");
    std::fs::write(&tfa, &ta).unwrap();
    let (seed, tb) = seeder(&sb, "b.bin", &db, engine_cfg()).await;
    let tfb = dd.join("b.torrent");
    std::fs::write(&tfb, &tb).unwrap();
    let _ = sa;
    let peer = seed.listen_addr().unwrap().to_string();
    let (d, tfa2, tfb2) = (dd.0.clone(), tfa.clone(), tfb.clone());
    let o = tokio::task::spawn_blocking(move || {
        let mut c =
            spawn_with_stdin(&["--seed", "--no-listen", "--no-dht", "--plain", "--peer", &peer, "-o", p(&d), p(&tfa2)]);
        let mut si = c.stdin.take().unwrap();
        let said = collect(&mut c);
        let mut reaper = Reaper(c);
        assert!(until_said(&said, "finished a.bin", 20), "{}", said.lock().unwrap());
        writeln!(si, "add {}", tfb2.display()).unwrap();
        assert!(until_said(&said, "added b.bin", 20), "{}", said.lock().unwrap());
        assert!(until_said(&said, "finished b.bin", 40), "B must download after being added: {}", said.lock().unwrap());
        writeln!(si, "add no-such-file.torrent").unwrap();
        assert!(until_said(&said, "> cannot add no-such-file.torrent", 20), "{}", said.lock().unwrap());
        writeln!(si, "quit").unwrap();
        let st = reaper.0.wait().unwrap();
        let text = said.lock().unwrap().clone();
        (st.success(), text)
    })
    .await
    .unwrap();
    assert!(o.0, "{}", o.1);
    assert_eq!(std::fs::read(dd.join("b.bin")).unwrap(), db);
}

#[test]
fn a_busy_dht_address_is_reported_so_the_dht_flags_demonstrably_reach_the_dht() {
    let (cd, tf) = seeding_setup("g1", "dhtbind.bin");
    let hold = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = hold.local_addr().unwrap().to_string();
    let o = run(
        &[
            "--dht-bind",
            &addr,
            "--dht-bootstrap",
            "127.0.0.1:9",
            "--seed-time",
            "1s",
            "-p",
            "0",
            "-o",
            p(&cd.0),
            p(&tf),
        ],
        30,
    );
    assert_eq!(o.status.code(), Some(1), "{}{}", out(&o), err(&o));
    assert!(err(&o).contains("cannot start"), "{}", err(&o));
    // the same address on a free port works
    drop(hold);
    let o = run(
        &[
            "--dht-bind",
            "127.0.0.1:0",
            "--dht-bootstrap",
            "127.0.0.1:9",
            "--seed-time",
            "1s",
            "-p",
            "0",
            "-o",
            p(&cd.0),
            p(&tf),
        ],
        30,
    );
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
}

#[test]
fn with_no_way_to_find_peers_the_client_says_so_and_says_what_to_do() {
    // a torrent we do not have, no tracker, no DHT, no peers: after the settle time it must explain itself
    let cd = Tmp::new("ui-e8");
    let data = content(100_000);
    let tf = cd.join("lost.torrent");
    std::fs::write(&tf, torrent("lost.bin", &data)).unwrap();
    let mut c = spawn_with_stdin(&["--plain", "--no-dht", "--no-pex", "-p", "0", "-o", p(&cd.0), p(&tf)]);
    let said = collect(&mut c);
    let _reaper = Reaper(c);
    assert!(until_said(&said, "note [bad] lost.bin: nowhere to look for peers", 45), "{}", said.lock().unwrap());
    let text = said.lock().unwrap().clone();
    assert!(text.contains("--peer IP:PORT"), "it says what to try: {text}");
    std::thread::sleep(Duration::from_secs(4)); // several more once-a-second checks must stay quiet
    let text = said.lock().unwrap().clone();
    assert_eq!(text.matches("nowhere to look for peers").count(), 1, "announced once, not every second: {text}");
}

#[tokio::test]
async fn a_rule_typed_during_the_download_keeps_the_client_seeding_until_the_rule_fires() {
    use std::io::Write;
    let (sd, dd) = (Tmp::new("ui-e9"), Tmp::new("ui-ea"));
    let data = content(500_000);
    let (seed, t) = seeder(&sd, "late.bin", &data, engine_cfg()).await;
    let tf = dd.join("late.torrent");
    std::fs::write(&tf, &t).unwrap();
    let peer = seed.listen_addr().unwrap().to_string();
    let d = dd.0.clone();
    // --no-seed and no rule on the command line: left alone, this would exit as soon as the download ends
    let (ok, took_after_finish, text) = tokio::task::spawn_blocking(move || {
        let mut c = spawn_with_stdin(&[
            "--no-seed",
            "--no-listen",
            "--no-dht",
            "--plain",
            "-d",
            "150k",
            "--peer",
            &peer,
            "-o",
            p(&d),
            p(&tf),
        ]);
        let mut si = c.stdin.take().unwrap();
        let said = collect(&mut c);
        let mut reaper = Reaper(c);
        assert!(until_said(&said, "added late.bin", 20));
        writeln!(si, "seed time 3s").unwrap();
        assert!(
            until_said(&said, "> seeding: time 3s, keeps seeding after completion", 10),
            "{}",
            said.lock().unwrap()
        );
        assert!(until_said(&said, "finished late.bin", 40), "{}", said.lock().unwrap());
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(1000));
        let still_running = reaper.0.try_wait().unwrap().is_none();
        let stopped = until_said(&said, "stopped seeding late.bin: seeding time reached", 20);
        let st = reaper.0.wait().unwrap();
        let text = said.lock().unwrap().clone();
        (still_running && stopped && st.success(), t0.elapsed(), text)
    })
    .await
    .unwrap();
    assert!(ok, "it must keep seeding after the download and stop when the typed rule fires:\n{text}");
    assert!(took_after_finish >= Duration::from_secs(2), "stopped after only {took_after_finish:?} of seeding");
}

#[tokio::test]
async fn the_peer_down_command_throttles_each_peer() {
    use std::io::Write;
    let (sd, dd) = (Tmp::new("ui-eb"), Tmp::new("ui-ec"));
    let data = content(600_000);
    let (seed, t) = seeder(&sd, "pd.bin", &data, engine_cfg()).await;
    let tf = dd.join("pd.torrent");
    std::fs::write(&tf, &t).unwrap();
    let peer = seed.listen_addr().unwrap().to_string();
    let (tf2, d) = (tf.clone(), dd.0.clone());
    let (o, took) = tokio::task::spawn_blocking(move || {
        let t0 = Instant::now();
        let mut c = spawn_with_stdin(&[
            "--no-seed",
            "--no-listen",
            "--no-dht",
            "--plain",
            "--peer",
            &peer,
            "-o",
            p(&d),
            p(&tf2),
        ]);
        writeln!(c.stdin.take().unwrap(), "peer-down 200k").unwrap();
        let o = wait(c, 60);
        (o, t0.elapsed())
    })
    .await
    .unwrap();
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(took > Duration::from_millis(1800), "took {took:?}: the per-peer limit was ignored");
    assert_eq!(std::fs::read(dd.join("pd.bin")).unwrap(), data);
}

#[tokio::test]
async fn the_up_command_throttles_what_a_seeding_client_sends() {
    use std::io::Write;
    let (cd, ld) = (Tmp::new("ui-ed"), Tmp::new("ui-ee"));
    let data = content(500_000);
    let t = torrent("upl.bin", &data);
    std::fs::write(cd.join("upl.bin"), &data).unwrap();
    let tf = cd.join("upl.torrent");
    std::fs::write(&tf, &t).unwrap();
    let (cd2, tf2) = (cd.0.clone(), tf.clone());
    let (said, si, reaper) = tokio::task::spawn_blocking(move || {
        let mut c = spawn_with_stdin(&["--seed", "--no-dht", "-p", "0", "--plain", "-o", p(&cd2), p(&tf2)]);
        let si = c.stdin.take().unwrap();
        let said = collect(&mut c);
        (said, si, Reaper(c))
    })
    .await
    .unwrap();
    let (mut si, _reaper) = (si, reaper);
    let said2 = said.clone();
    let port = tokio::task::spawn_blocking(move || {
        assert!(until_said(&said2, "finished upl.bin", 30), "{}", said2.lock().unwrap());
        let text = said2.lock().unwrap().clone();
        text.lines().find_map(|l| l.strip_prefix("listening on port ")).unwrap().trim().parse::<u16>().unwrap()
    })
    .await
    .unwrap();
    writeln!(si, "up 150k").unwrap();
    let said3 = said.clone();
    tokio::task::spawn_blocking(move || assert!(until_said(&said3, "> upload limit: 150.0 KiB/s", 10))).await.unwrap();
    let leech = Engine::start(EngineConfig { listen: None, ..Default::default() }).await.unwrap();
    let h = leech.add_torrent(&t, &ld.0).await.unwrap();
    let t0 = Instant::now();
    h.add_peer(format!("127.0.0.1:{port}").parse().unwrap());
    tokio::time::timeout(Duration::from_secs(60), h.wait_complete()).await.expect("the leecher never finished");
    let took = t0.elapsed();
    // 500 KB at 150 KiB/s is about 3.3 s
    assert!(took > Duration::from_millis(2000), "took {took:?}: the typed upload limit was ignored");
    assert_eq!(std::fs::read(ld.join("upl.bin")).unwrap(), data);
}

#[test]
fn json_mode_stays_pure_json_even_when_commands_are_typed() {
    use std::io::Write;
    let (cd, tf) = seeding_setup("h1", "jc.bin");
    let mut c = spawn_with_stdin(&["--json", "--seed", "--no-dht", "-p", "0", "-o", p(&cd.0), p(&tf)]);
    let mut si = c.stdin.take().unwrap();
    for l in ["status", "bogus", "down 1m", "pause 9", "help", "quit"] {
        writeln!(si, "{l}").unwrap();
    }
    let o = wait(c, 30);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let text = out(&o);
    for l in text.lines() {
        assert!(valid_json(l), "text leaked into the JSON stream: {l:?}");
    }
    assert!(text.contains(r#""ok":false,"message":"unknown command 'bogus' (type help)""#), "{text}");
    assert!(text.contains(r#""ok":true,"message":"download limit: 1.0 MiB/s""#), "{text}");
}

// ------------------------------------------------------------------ leaving politely

/// A minimal HTTP tracker on a thread: answers every announce with an empty peer list and records its `event`.
fn recording_tracker() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/announce", l.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let s2 = seen.clone();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { return };
            let s3 = s2.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let n = c.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = head.lines().next().unwrap_or("");
                let event =
                    line.split(['?', '&', ' ']).find_map(|kv| kv.strip_prefix("event=")).unwrap_or("").to_string();
                s3.lock().unwrap().push(event);
                let body = b"d8:intervali60e5:peers0:e";
                let _ = c.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes());
                let _ = c.write_all(body);
            });
        }
    });
    (url, seen)
}

/// `torrent()` with an announce URL.
fn torrent_announcing(name: &str, content: &[u8], url: &str) -> Vec<u8> {
    let plain = torrent(name, content);
    let mut t = b"d8:announce".to_vec();
    t.extend(bstr(url.as_bytes()));
    t.extend_from_slice(&plain[1..]); // everything after the opening 'd'
    t
}

#[test]
fn quit_says_goodbye_to_the_tracker_before_the_process_ends() {
    use std::io::Write;
    let (url, seen) = recording_tracker();
    let cd = Tmp::new("ui-bye");
    let data = content(150_000);
    std::fs::write(cd.join("bye.bin"), &data).unwrap();
    let tf = cd.join("bye.torrent");
    std::fs::write(&tf, torrent_announcing("bye.bin", &data, &url)).unwrap();
    let mut c = spawn_with_stdin(&["--seed", "--no-dht", "-p", "0", "--plain", "-o", p(&cd.0), p(&tf)]);
    let mut si = c.stdin.take().unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while !seen.lock().unwrap().iter().any(|e| e == "started") {
        assert!(Instant::now() < end, "never announced: {:?}", seen.lock().unwrap());
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(!seen.lock().unwrap().iter().any(|e| e == "stopped"), "not before we leave");
    writeln!(si, "quit").unwrap();
    let o = wait(c, 30);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    // no waiting: the process has exited, so the farewell must already be in the log
    assert!(
        seen.lock().unwrap().iter().any(|e| e == "stopped"),
        "the tracker never heard we left: {:?}",
        seen.lock().unwrap()
    );
}

/// A torrent of three 40 kB files, seeded by an engine.
async fn three_files(dir: &Tmp) -> (Engine, Vec<u8>, Vec<u8>) {
    let data = content(120_000);
    let mut t = b"d4:infod5:filesl".to_vec();
    for name in ["one", "two", "three"] {
        t.extend(b"d6:lengthi40000e4:pathl");
        t.extend(bstr(name.as_bytes()));
        t.extend(b"ee");
    }
    t.extend(b"e4:name3:set12:piece lengthi16384e6:pieces");
    let mut pieces = Vec::new();
    for c in data.chunks(16384) {
        pieces.extend_from_slice(Sha1::digest(c).as_slice());
    }
    t.extend(bstr(&pieces));
    t.extend(b"ee");
    std::fs::create_dir_all(dir.join("set")).unwrap();
    for (i, name) in ["one", "two", "three"].iter().enumerate() {
        std::fs::write(dir.join("set").join(name), &data[i * 40_000..(i + 1) * 40_000]).unwrap();
    }
    let e = Engine::start(engine_cfg()).await.unwrap();
    let h = e.add_torrent(&t, &dir.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h.wait_complete()).await.expect("seed check");
    (e, t, data)
}

#[tokio::test(flavor = "multi_thread")]
async fn files_can_be_listed_and_chosen() {
    let (src, out_dir) = (Tmp::new("pick-src"), Tmp::new("pick-out"));
    let (engine, t, data) = three_files(&src).await;
    let file = out_dir.join("set.torrent");
    std::fs::write(&file, &t).unwrap();

    let o = run(&["--list-files", p(&file)], 10);
    assert!(o.status.success(), "{}", err(&o));
    let listing = out(&o);
    assert!(listing.contains("   1 ") && listing.contains("three"), "{listing}");
    assert!(!out_dir.join("set").exists(), "listing must not create anything");

    let peer = engine.listen_addr().unwrap().to_string();
    let common = ["--no-seed", "--no-listen", "--no-dht", "--plain", "--peer", &peer, "-o", p(&out_dir.0)];
    let args: Vec<&str> = common.iter().copied().chain(["--files", "1", "--sequential", p(&file)]).collect();
    let o = run(&args, 30);
    assert!(o.status.success(), "{}\n{}", out(&o), err(&o));
    assert_eq!(std::fs::read(out_dir.join("set").join("one")).unwrap(), &data[..40_000]);
    assert!(!out_dir.join("set").join("three").exists());

    let args: Vec<&str> = common.iter().copied().chain(["--files", "7", p(&file)]).collect();
    let o = run(&args, 30);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("file 7 does not exist"), "{}", err(&o));
}

#[test]
fn create_makes_a_torrent_the_client_accepts_and_info_describes_it() {
    let d = Tmp::new("make");
    let folder = d.join("my album");
    std::fs::create_dir_all(folder.join("extras")).unwrap();
    std::fs::write(folder.join("track.bin"), content(200_000)).unwrap();
    std::fs::write(folder.join("extras").join("notes.txt"), b"liner notes").unwrap();
    let made = d.join("album.torrent");
    let tracker = "http://127.0.0.1:1/announce";
    let o = run(&["create", "-t", tracker, "--comment", "first pressing", "-o", p(&made), p(&folder)], 20);
    assert!(o.status.success(), "{}", err(&o));
    let text = out(&o);
    assert!(
        text.contains("info hash") && text.contains("magnet:?xt=urn:btih:") && text.contains("to seed it:"),
        "{text}"
    );

    let o = run(&["info", p(&made)], 20);
    assert!(o.status.success(), "{}", err(&o));
    let told = out(&o);
    for want in ["my album", "2 files", tracker, "first pressing", "magnet:?xt=urn:btih:", "track.bin", "notes.txt"] {
        assert!(told.contains(want), "no {want:?} in {told}");
    }
    // the link is the same one `create` gave, and can itself be described
    let link = told.lines().find_map(|l| l.trim().strip_prefix("magnet ")).unwrap().trim();
    assert!(text.contains(link), "{text}");
    let o = run(&["info", link], 20);
    assert!(o.status.success() && out(&o).contains("my album"), "{}", err(&o));

    // the client finds every piece in place, so the hashes are right
    let o = run(&["--no-seed", "--no-dht", "--no-listen", "-o", p(&d.0), p(&made)], 30);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(out(&o).contains("0 B downloaded"), "{}", out(&o));

    let o = run(&["create", "-o", p(&made), p(&folder)], 20);
    assert_eq!(o.status.code(), Some(1), "an existing file is never overwritten");
    assert!(err(&o).contains("already exists"), "{}", err(&o));
}

#[test]
fn create_and_info_explain_what_is_wrong() {
    let d = Tmp::new("make-bad");
    let gone = d.join("nothing here");
    for (args, code, needle) in [
        (&["create"][..], 2, "file or folder"),
        (&["create", "--private", "x"][..], 2, "--tracker"),
        (&["create", "-t", "tracker.example", "x"][..], 2, "not a URL"),
        (&["create", "--piece-size", "lots", "x"][..], 2, "piece size"),
        (&["create", p(&gone)][..], 1, "nothing here"),
        (&["info", p(&gone)][..], 1, "nothing here"),
        (&["info", "magnet:?dn=x"][..], 1, "magnet"),
    ] {
        let o = run(args, 20);
        assert_eq!(o.status.code(), Some(code), "{args:?}: {}", err(&o));
        assert!(err(&o).contains(needle), "{args:?}: {}", err(&o));
    }
    let o = run(&["create", "--help"], 10);
    assert!(o.status.success() && out(&o).contains("--piece-size"));
}
