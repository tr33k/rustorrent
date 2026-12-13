//! The client driven by key presses, with no terminal and nothing outside this machine.
use super::{Added, Client, Meter, Mode};
use crate::session::Session;
use console::Key;
use rustorrent::engine::{Engine, EngineConfig, State, UtpMode};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedReceiver;

const PLEN: usize = 32 * 1024;

fn data() -> Vec<u8> {
    (0..200_000).map(|i| (i % 233) as u8).collect()
}

fn torrent() -> Vec<u8> {
    let data = data();
    let mut pieces = Vec::new();
    for c in data.chunks(PLEN) {
        pieces.extend_from_slice(&rustorrent::sha1_of(&[c]));
    }
    let mut t = format!("d4:infod6:lengthi{}e4:name4:blob12:piece lengthi{PLEN}e6:pieces{}:", data.len(), pieces.len())
        .into_bytes();
    t.extend(pieces);
    t.extend_from_slice(b"ee");
    t
}

/// A home folder with a download folder and a `.torrent` in it.
struct Home(PathBuf);
impl Home {
    fn new(tag: &str) -> Home {
        let d = std::env::temp_dir().join(format!("tc-client-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("down")).unwrap();
        std::fs::write(d.join("a.torrent"), torrent()).unwrap();
        Home(d)
    }
    fn down(&self) -> PathBuf {
        self.0.join("down")
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn quiet_engine() -> EngineConfig {
    EngineConfig { listen: None, utp: UtpMode::Off, fast_resume: true, ..Default::default() }
}

async fn client(home: &Home) -> (Client, UnboundedReceiver<Added>) {
    let o = match crate::cli::parse_args(Vec::new()).unwrap() {
        crate::cli::Command::Run(o) => *o,
        _ => unreachable!(),
    };
    let engine = Engine::start(quiet_engine()).await.unwrap();
    let session = Session::open(&home.0).unwrap();
    let (mut c, rx) = Client::new(engine, session, &o, home.down());
    c.color = false;
    c.restore();
    (c, rx)
}

async fn press(c: &mut Client, keys: &str) {
    for k in keys.chars() {
        let key = match k {
            '\n' => Key::Enter,
            '\x1b' => Key::Escape,
            c => Key::Char(c),
        };
        assert!(c.key(key).await, "quit on {k:?}");
    }
}

async fn arrive(c: &mut Client, rx: &mut UnboundedReceiver<Added>) {
    let a = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.unwrap().unwrap();
    c.finished_adding(a);
}

async fn settled(c: &Client, want: State) {
    for _ in 0..500 {
        if c.rows[0].handle.as_ref().is_some_and(|h| h.stats().state == want) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never {want:?}: {}", screen(c));
}

fn screen(c: &Client) -> String {
    c.render(100, 30).join("\n")
}

fn add(path: &Path) -> String {
    format!("a{}\n", path.display())
}

#[tokio::test]
async fn an_empty_client_says_what_to_do() {
    let home = Home::new("empty");
    let (mut c, _rx) = client(&home).await;
    assert!(screen(&c).contains("Press a, paste a magnet link"), "{}", screen(&c));
    press(&mut c, "pdjk").await; // nothing to act on, nothing happens
    assert_eq!(c.mode, Mode::List);
    assert!(!c.key(Key::Char('q')).await);
}

#[tokio::test]
async fn what_was_added_and_paused_is_there_next_time() {
    let home = Home::new("remember");
    let (mut c, mut rx) = client(&home).await;
    press(&mut c, &add(&home.0.join("a.torrent"))).await;
    arrive(&mut c, &mut rx).await;
    settled(&c, State::Downloading).await;
    assert!(screen(&c).contains("► blob"), "{}", screen(&c));
    press(&mut c, "p").await;
    settled(&c, State::Paused).await;
    c.engine.shutdown_graceful(Duration::from_secs(5)).await;
    drop(c);
    // the original file is not needed again
    std::fs::remove_file(home.0.join("a.torrent")).unwrap();

    let (mut c, mut rx) = client(&home).await;
    arrive(&mut c, &mut rx).await;
    settled(&c, State::Paused).await;
    press(&mut c, "p").await;
    settled(&c, State::Downloading).await;
}

#[tokio::test]
async fn removing_asks_first_and_deletes_files_only_on_f() {
    let home = Home::new("remove");
    let file = home.down().join("blob");
    for (answer, kept_in_list, file_stays) in [("n", true, true), ("y", false, true), ("f", false, false)] {
        std::fs::write(&file, data()).unwrap();
        let (mut c, mut rx) = client(&home).await;
        if c.rows.is_empty() {
            press(&mut c, &add(&home.0.join("a.torrent"))).await;
        }
        arrive(&mut c, &mut rx).await;
        settled(&c, State::Seeding).await;
        press(&mut c, "d").await;
        assert!(screen(&c).contains("Remove blob?"), "{}", screen(&c));
        press(&mut c, answer).await;
        assert_eq!(!c.rows.is_empty(), kept_in_list, "{answer}");
        assert_eq!(file.exists(), file_stays, "{answer}");
        c.engine.shutdown_graceful(Duration::from_secs(5)).await;
    }
    let (c, _rx) = client(&home).await;
    assert!(c.rows.is_empty(), "a removed torrent stays removed");
}

#[tokio::test]
async fn mistakes_are_explained_and_a_second_copy_is_not_added() {
    let home = Home::new("mistakes");
    let (mut c, mut rx) = client(&home).await;
    press(&mut c, "a/no/such.torrent\n").await;
    assert!(c.rows.is_empty() && c.note.contains("such.torrent"), "{}", c.note);
    press(&mut c, "amagnet:?xt=nonsense\n").await;
    assert!(c.rows.is_empty() && !c.note.is_empty());
    press(&mut c, "aabc\x1b").await; // Esc cancels
    assert_eq!(c.mode, Mode::List);
    let path = home.0.join("a.torrent");
    press(&mut c, &add(&path)).await;
    arrive(&mut c, &mut rx).await;
    press(&mut c, &add(&path)).await;
    assert_eq!(c.rows.len(), 1);
    assert!(c.note.contains("already"));
}

#[tokio::test]
async fn a_magnet_link_being_looked_for_can_be_removed() {
    let home = Home::new("magnet");
    let (mut c, _rx) = client(&home).await;
    let link = format!("magnet:?xt=urn:btih:{}&dn=some%1b%5bthing&x.pe=127.0.0.1:9", "ab".repeat(20));
    press(&mut c, &format!("a{link}\n")).await;
    assert!(screen(&c).contains("Finding"), "{}", screen(&c));
    assert!(!screen(&c).contains('\x1b'), "a name cannot reach the terminal");
    press(&mut c, "dy").await;
    assert!(c.rows.is_empty());
    assert!(c.session.load().0.is_empty());
}

#[tokio::test]
async fn the_screen_fits_and_follows_the_selection() {
    let home = Home::new("fit");
    let (mut c, _rx) = client(&home).await;
    for i in 0..40u8 {
        let link = format!("magnet:?xt=urn:btih:{}&dn=item{i:02}&x.pe=127.0.0.1:9", format!("{i:02x}").repeat(20));
        press(&mut c, &format!("a{link}\n")).await;
    }
    for (w, h) in [(80, 24), (40, 12), (100, 30), (200, 50)] {
        let lines = c.render(w, h);
        assert_eq!(lines.len(), h, "the keys stay at the bottom");
        assert!(lines.iter().all(|l| l.chars().count() < w), "{w}: {lines:#?}");
        assert!(lines.iter().any(|l| l.starts_with("► item39")), "{lines:#?}");
    }
}

#[tokio::test]
async fn only_one_client_uses_a_home_at_a_time() {
    let home = Home::new("lock");
    let first = Session::open(&home.0).unwrap();
    assert!(Session::open(&home.0).err().unwrap().contains("already running"));
    drop(first);
    assert!(Session::open(&home.0).is_ok());
}

#[test]
fn a_bursty_transfer_shows_a_steady_speed() {
    let mut m = Meter::default();
    let start = Instant::now();
    let (mut down, mut shown) = (0, Vec::new());
    // every half second, in turn: a lot, nothing, a little (on average 1 MB/s)
    for i in 0..60u64 {
        down += [1_400_000, 0, 100_000][(i % 3) as usize];
        m.record(start + Duration::from_millis(500 * i), down, down / 10);
        if i >= 12 {
            shown.push(m.rates().0);
        }
    }
    assert!(shown.iter().all(|r| (850_000..=1_200_000).contains(r)), "{shown:?}");
    assert_eq!(Meter::default().rates(), (0, 0));
}
