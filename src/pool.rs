//! The peers one torrent has heard of, and which of them to try next.
//!
//! Trackers, the DHT, peer exchange, local discovery and the caller only *add* addresses here. The engine takes
//! the best one whenever it has room for another connection and reports how it went. A peer that could not be
//! reached rests longer every time; one that we traded with is asked back soon; fresh addresses go before
//! those that have let us down.

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// Most addresses remembered per torrent.
const MAX_KNOWN: usize = 4000;
/// Rest after the first, second... failure in a row, in units of the retry delay.
const BACKOFF: [u32; 5] = [1, 3, 12, 60, 180];

/// How a dial, or the connection it led to, ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum End {
    /// Could not connect or complete the handshake.
    Unreachable,
    /// Connected, and data moved.
    Useful,
    /// Connected, and nothing came of it.
    Useless,
    /// It has everything and so do we: nothing to trade until we want something again.
    BothSeeds,
    /// Ourselves, a peer of another torrent, or one that sent corrupt data: never again.
    Bad,
    /// We gave up for reasons of our own (paused, shutting down): no mark against it.
    #[default]
    Dropped,
}

/// One connection, as [`give_up`] sees it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Standing {
    pub age: Duration,
    /// Nothing moved either way since the last look.
    pub idle: bool,
    /// It has every piece.
    pub seed: bool,
    /// It wants something of ours.
    pub interested: bool,
}

/// Which connections to close. While `seeding`, other seeds: there is nothing to trade. And when the torrent is
/// full with others `waiting`, up to `most` of those that moved nothing lately, the longest connected first.
/// Nobody younger than `grace` is judged, and a leecher waiting for us to unchoke it is left alone.
pub(crate) fn give_up(peers: &[Standing], grace: Duration, seeding: bool, waiting: bool, most: usize) -> Vec<usize> {
    let judged = || peers.iter().enumerate().filter(|(_, p)| p.age >= grace);
    let mut out: Vec<usize> = judged().filter(|(_, p)| seeding && p.seed).map(|(i, _)| i).collect();
    if waiting {
        let mut idle: Vec<(Duration, usize)> = judged()
            .filter(|(_, p)| p.idle && !(seeding && (p.seed || p.interested)))
            .map(|(i, p)| (p.age, i))
            .collect();
        idle.sort_unstable_by(|a, b| b.cmp(a));
        out.extend(idle.into_iter().take(most).map(|(_, i)| i));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ready,
    Resting(Instant),
    /// Being dialed or connected.
    Busy,
    /// A seed, while we are one.
    Seed,
    Banned,
}

#[derive(Debug)]
struct Peer {
    state: State,
    /// Failures in a row.
    fails: u8,
    /// Where it stands among peers with as many failures: lower goes first.
    seq: u64,
}

#[derive(Debug)]
pub(crate) struct Pool {
    retry: Duration,
    peers: HashMap<SocketAddr, Peer>,
    /// `(failures, seq, address)` of those that may be dialed, best first.
    ready: BTreeSet<(u8, u64, SocketAddr)>,
    /// Those resting, the soonest to wake first.
    resting: BTreeSet<(Instant, SocketAddr)>,
    seeds: Vec<SocketAddr>,
    /// The last sequence numbers given out: `front` to peers that jump the queue, `back` to the rest.
    front: u64,
    back: u64,
}

impl Pool {
    /// `retry`: how long a peer rests after its first failure, or after a connection that did some good.
    pub fn new(retry: Duration) -> Self {
        Pool {
            retry,
            peers: HashMap::new(),
            ready: BTreeSet::new(),
            resting: BTreeSet::new(),
            seeds: Vec::new(),
            front: 0,
            back: 1 << 63,
        }
    }

    /// Remember an address. Returns whether it is new.
    pub fn add(&mut self, addr: SocketAddr) -> bool {
        if self.peers.contains_key(&addr) || !self.make_room() {
            return false;
        }
        self.back += 1;
        self.insert(addr, self.back);
        true
    }

    /// The caller, or the local network, wants this one: it goes ahead of the rest, whatever happened before.
    pub fn add_now(&mut self, addr: SocketAddr) {
        match self.peers.get(&addr).map(|p| p.state) {
            Some(State::Busy | State::Banned) => return,
            Some(_) => self.remove(addr),
            None if !self.make_room() => return,
            None => {}
        }
        self.front += 1;
        self.insert(addr, self.front);
    }

    /// The best peer to dial at `now`; it is busy until [`report`](Pool::report)ed. Seeds are passed over while
    /// `seeding`.
    pub fn take(&mut self, now: Instant, seeding: bool) -> Option<SocketAddr> {
        self.wake(now);
        if !seeding {
            for addr in std::mem::take(&mut self.seeds) {
                self.make_ready(addr);
            }
        }
        let (_, _, addr) = self.ready.pop_first()?;
        if let Some(p) = self.peers.get_mut(&addr) {
            p.state = State::Busy;
        }
        Some(addr)
    }

    /// How the peer taken from here fared.
    pub fn report(&mut self, addr: SocketAddr, end: End, now: Instant) {
        let retry = self.retry;
        let Some(p) = self.peers.get_mut(&addr) else { return };
        if p.state != State::Busy {
            return;
        }
        match end {
            End::Dropped => self.make_ready(addr),
            End::Unreachable | End::Useless => {
                p.fails = p.fails.saturating_add(1);
                let step = BACKOFF[usize::from(p.fails - 1).min(BACKOFF.len() - 1)];
                self.rest(addr, now + retry * step);
            }
            End::Useful => {
                p.fails = 0;
                self.rest(addr, now + retry);
            }
            End::BothSeeds => {
                p.fails = 0;
                p.state = State::Seed;
                self.seeds.push(addr);
            }
            End::Bad => p.state = State::Banned,
        }
    }

    /// Is anyone waiting to be dialed at `now`?
    pub fn has_ready(&mut self, now: Instant) -> bool {
        self.wake(now);
        !self.ready.is_empty()
    }

    /// Start over with everyone who is not banned (after a pause).
    pub fn forgive(&mut self) {
        self.ready.clear();
        self.resting.clear();
        self.seeds.clear();
        for (addr, p) in &mut self.peers {
            if matches!(p.state, State::Busy | State::Banned) {
                continue;
            }
            (p.state, p.fails) = (State::Ready, 0);
            self.ready.insert((0, p.seq, *addr));
        }
    }

    fn insert(&mut self, addr: SocketAddr, seq: u64) {
        self.peers.insert(addr, Peer { state: State::Ready, fails: 0, seq });
        self.ready.insert((0, seq, addr));
    }

    fn remove(&mut self, addr: SocketAddr) {
        let Some(p) = self.peers.remove(&addr) else { return };
        match p.state {
            State::Ready => {
                self.ready.remove(&(p.fails, p.seq, addr));
            }
            State::Resting(at) => {
                self.resting.remove(&(at, addr));
            }
            State::Seed => self.seeds.retain(|a| *a != addr),
            State::Busy | State::Banned => {}
        }
    }

    fn make_ready(&mut self, addr: SocketAddr) {
        if let Some(p) = self.peers.get_mut(&addr) {
            p.state = State::Ready;
            self.ready.insert((p.fails, p.seq, addr));
        }
    }

    fn rest(&mut self, addr: SocketAddr, until: Instant) {
        if let Some(p) = self.peers.get_mut(&addr) {
            p.state = State::Resting(until);
            self.resting.insert((until, addr));
        }
    }

    fn wake(&mut self, now: Instant) {
        while let Some(&(at, addr)) = self.resting.first() {
            if at > now {
                break;
            }
            self.resting.pop_first();
            self.make_ready(addr);
        }
    }

    /// Room for one more address? A full pool gives up, of those that keep failing, the one furthest from its turn.
    fn make_room(&mut self) -> bool {
        if self.peers.len() < MAX_KNOWN {
            return true;
        }
        let hopeless = self.resting.iter().rev().map(|(_, a)| *a).find(|a| self.peers[a].fails >= 2);
        hopeless.map(|a| self.remove(a)).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RETRY: Duration = Duration::from_secs(10);

    fn a(n: u16) -> SocketAddr {
        SocketAddr::from(([10, 0, (n >> 8) as u8, n as u8], 6881))
    }
    fn pool(peers: u16) -> Pool {
        let mut p = Pool::new(RETRY);
        (1..=peers).for_each(|n| assert!(p.add(a(n))));
        p
    }
    fn drain(p: &mut Pool, now: Instant) -> Vec<SocketAddr> {
        std::iter::from_fn(|| p.take(now, false)).collect()
    }

    #[test]
    fn peers_are_dialed_in_the_order_they_came_and_never_twice_at_once() {
        let now = Instant::now();
        let mut p = pool(3);
        assert!(!p.add(a(2)), "already known");
        assert_eq!(drain(&mut p, now), [a(1), a(2), a(3)]);
        assert!(!p.add(a(1)));
        p.add_now(a(1));
        assert_eq!(p.take(now, false), None, "busy peers are not dialed again");
        p.report(a(2), End::Dropped, now);
        assert_eq!(p.take(now, false), Some(a(2)));
    }

    #[test]
    fn a_peer_that_keeps_failing_rests_longer_each_time() {
        let mut now = Instant::now();
        let mut p = pool(1);
        for units in [1, 3, 12, 60, 180, 180] {
            assert_eq!(p.take(now, false), Some(a(1)));
            p.report(a(1), End::Unreachable, now);
            now += RETRY * units - Duration::from_millis(1);
            assert!(!p.has_ready(now), "too soon after {units} units");
            now += Duration::from_millis(1);
            assert!(p.has_ready(now), "due after {units} units");
        }
    }

    #[test]
    fn new_addresses_go_before_ones_that_have_let_us_down() {
        let now = Instant::now();
        let mut p = pool(2);
        assert_eq!(p.take(now, false), Some(a(1)));
        p.report(a(1), End::Useless, now);
        let later = now + RETRY;
        p.add(a(3));
        assert_eq!(drain(&mut p, later), [a(2), a(3), a(1)]);
    }

    #[test]
    fn a_useful_peer_is_asked_back_soon_and_keeps_its_place() {
        let now = Instant::now();
        let mut p = pool(2);
        assert_eq!(p.take(now, false), Some(a(1)));
        p.report(a(1), End::Useless, now);
        assert_eq!(p.take(now + RETRY, false), Some(a(2)));
        // a second chance that paid off wipes the slate
        assert_eq!(p.take(now + RETRY, false), Some(a(1)));
        p.report(a(1), End::Useful, now + RETRY);
        p.report(a(2), End::Useful, now + RETRY);
        assert!(!p.has_ready(now + RETRY));
        assert_eq!(drain(&mut p, now + RETRY * 2), [a(1), a(2)]);
    }

    #[test]
    fn a_bad_peer_is_never_dialed_again_and_a_seed_only_when_we_want_something() {
        let now = Instant::now();
        let mut p = pool(2);
        drain(&mut p, now);
        p.report(a(1), End::Bad, now);
        p.report(a(2), End::BothSeeds, now);
        p.add_now(a(1));
        p.forgive();
        assert_eq!(p.take(now, false), Some(a(2)), "forgiving brings back seeds, not the banned");
        p.report(a(2), End::BothSeeds, now);
        assert_eq!(p.take(now + RETRY * 1000, true), None, "a seed is no use to a seed");
        assert_eq!(p.take(now, false), Some(a(2)), "downloading again, it is");
    }

    #[test]
    fn an_address_asked_for_jumps_the_queue_and_is_forgiven() {
        let now = Instant::now();
        let mut p = pool(3);
        assert_eq!(p.take(now, false), Some(a(1)));
        p.report(a(1), End::Unreachable, now);
        p.add_now(a(1));
        p.add_now(a(9));
        assert_eq!(drain(&mut p, now), [a(1), a(9), a(2), a(3)]);
    }

    #[test]
    fn resuming_forgets_what_each_peer_did_before() {
        let now = Instant::now();
        let mut p = pool(2);
        drain(&mut p, now);
        p.report(a(1), End::Unreachable, now);
        p.report(a(2), End::Useful, now);
        assert!(!p.has_ready(now));
        p.forgive();
        assert_eq!(drain(&mut p, now), [a(1), a(2)]);
    }

    fn standing(age: u64, idle: bool, seed: bool, interested: bool) -> Standing {
        Standing { age: Duration::from_secs(age), idle, seed, interested }
    }

    #[test]
    fn turnover_closes_the_longest_idle_only_when_someone_is_waiting() {
        let grace = Duration::from_secs(60);
        let peers = [
            standing(300, false, false, false), // transferring
            standing(200, true, false, false),
            standing(30, true, false, false), // too young to judge
            standing(900, true, false, false),
            standing(100, true, false, true),
        ];
        assert_eq!(give_up(&peers, grace, false, false, 8), [] as [usize; 0], "nobody is waiting");
        assert_eq!(give_up(&peers, grace, false, true, 2), [3, 1]);
        assert_eq!(give_up(&peers, grace, false, true, 8), [3, 1, 4]);
    }

    #[test]
    fn turnover_while_seeding_drops_other_seeds_but_not_a_waiting_leecher() {
        let grace = Duration::from_secs(60);
        let peers = [
            standing(100, true, true, false),
            standing(100, true, false, true), // waiting its turn to be unchoked
            standing(10, true, true, false),  // a seed, but it has only just arrived
            standing(100, true, false, false),
        ];
        assert_eq!(give_up(&peers, grace, true, false, 8), [0], "seeds go whether or not anyone waits");
        assert_eq!(give_up(&peers, grace, true, true, 8), [0, 3]);
    }

    #[test]
    fn a_full_pool_makes_room_only_by_giving_up_on_the_hopeless() {
        let now = Instant::now();
        let mut p = pool(MAX_KNOWN as u16);
        assert!(!p.add(a(MAX_KNOWN as u16 + 1)), "nobody has failed yet");
        assert_eq!(p.take(now, false), Some(a(1)));
        p.report(a(1), End::Unreachable, now);
        assert_eq!(p.take(now + RETRY, false), Some(a(2)));
        p.report(a(2), End::Unreachable, now + RETRY);
        p.forgive();
        assert!(!p.add(a(MAX_KNOWN as u16 + 1)), "forgiven peers are not hopeless");
        // two failures in a row make a peer expendable
        for round in 1..=2 {
            let at = now + RETRY * 100 * round;
            let got = drain(&mut p, at);
            assert!(got.contains(&a(1)));
            p.report(a(1), End::Unreachable, at);
            got.iter().filter(|x| **x != a(1)).for_each(|x| p.report(*x, End::Dropped, at));
        }
        assert!(p.add(a(MAX_KNOWN as u16 + 1)));
        assert_eq!(p.peers.len(), MAX_KNOWN);
        assert!(!p.peers.contains_key(&a(1)));
    }
}
