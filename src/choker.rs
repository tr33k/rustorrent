//! Choking policy (BEP 3 "tit-for-tat"), one `Choker` per torrent shared by all its peer sessions.
//!
//! Every `interval` the interested peers are ranked by how much they gave us (while we are
//! downloading) or how much we gave them (while seeding). The best `slots` get unchoked, plus one
//! *optimistic* peer picked at random and rotated every few rounds, so newcomers get a chance to
//! prove themselves. Sessions only read the decision; they never decide on their own.
//!
//! Anti-snubbing: a peer that unchoked us but stopped delivering is flagged by its session
//! ([`Choker::set_snubbed`]). While we are downloading, a snubbed peer gets no regular slot, however
//! well it did earlier (its smoothed rate takes several rounds to decay), but it stays eligible for
//! the optimistic slot, which is how it gets a chance to prove itself again.
use crate::dht::random_20;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Byte counters a session updates lock-free; the choker only reads them.
#[derive(Debug, Default)]
pub struct PeerStats {
    /// Payload bytes received from this peer.
    pub down: AtomicU64,
    /// Payload bytes sent to this peer.
    pub up: AtomicU64,
}

#[derive(Debug, Clone, Copy)]
pub struct ChokeParams {
    /// Regular (rate-ranked) unchoke slots.
    pub slots: usize,
    /// Time between re-evaluations.
    pub interval: Duration,
    /// The optimistic slot moves to a new peer every this many rounds (0 = no optimistic slot).
    pub optimistic_rounds: u64,
}
impl Default for ChokeParams {
    fn default() -> Self {
        ChokeParams { slots: 4, interval: Duration::from_secs(10), optimistic_rounds: 3 }
    }
}

struct Slot {
    stats: Arc<PeerStats>,
    interested: bool,
    unchoked: bool,
    last_down: u64,
    last_up: u64,
    down_rate: f64,
    up_rate: f64,
    since: Instant,
    /// The peer unchoked us but is not delivering.
    snubbed: bool,
}

struct State {
    peers: HashMap<u64, Slot>,
    next_id: u64,
    last: Instant,
    round: u64,
    optimistic: Option<u64>,
    rng: u64,
}

pub struct Choker {
    st: Mutex<State>,
    /// Bumped whenever any peer's decision changed, so sessions can react immediately.
    changed: watch::Sender<u64>,
}

impl Default for Choker {
    fn default() -> Self {
        Self::new()
    }
}

impl Choker {
    pub fn new() -> Self {
        let r = random_20();
        Choker {
            st: Mutex::new(State {
                peers: HashMap::new(),
                next_id: 1,
                last: Instant::now(),
                round: 0,
                optimistic: None,
                rng: u64::from_le_bytes(r[..8].try_into().unwrap()) | 1,
            }),
            changed: watch::channel(0).0,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Add a peer (initially choked and not interested). Returns its id.
    pub fn register(&self, stats: Arc<PeerStats>) -> u64 {
        let mut s = self.st.lock().unwrap();
        let id = s.next_id;
        s.next_id += 1;
        let (d, u) = (stats.down.load(Ordering::Relaxed), stats.up.load(Ordering::Relaxed));
        s.peers.insert(
            id,
            Slot {
                stats,
                interested: false,
                unchoked: false,
                last_down: d,
                last_up: u,
                down_rate: 0.0,
                up_rate: 0.0,
                since: Instant::now(),
                snubbed: false,
            },
        );
        id
    }

    /// Remove a peer. A freed unchoke slot goes to the best waiting peer right away.
    pub fn unregister(&self, id: u64, p: &ChokeParams, seeding: bool) {
        let mut s = self.st.lock().unwrap();
        let Some(gone) = s.peers.remove(&id) else { return };
        if s.optimistic == Some(id) {
            s.optimistic = None;
        }
        if gone.unchoked {
            let changed = Self::fill_free_slots(&mut s, p, seeding);
            if changed {
                self.changed.send_modify(|g| *g += 1);
            }
        }
    }

    /// The peer told us it is (not) interested. Interested peers take a free slot immediately;
    /// peers that lose interest are choked at once.
    pub fn set_interested(&self, id: u64, interested: bool, p: &ChokeParams) {
        let mut s = self.st.lock().unwrap();
        let unchoked_now = s.peers.values().filter(|x| x.unchoked).count();
        let Some(peer) = s.peers.get_mut(&id) else { return };
        if peer.interested == interested {
            return;
        }
        peer.interested = interested;
        let mut changed = false;
        if interested {
            if !peer.unchoked && unchoked_now < p.slots && !peer.snubbed {
                peer.unchoked = true;
                changed = true;
            }
        } else if peer.unchoked {
            peer.unchoked = false;
            changed = true;
            if s.optimistic == Some(id) {
                s.optimistic = None;
            }
        }
        if changed {
            self.changed.send_modify(|g| *g += 1);
        }
    }

    /// Flag (or clear) a peer that stopped sending us data although it unchoked us. While we are
    /// downloading, a snubbed peer loses its regular slot at once (the next best interested peer
    /// takes it) and cannot win one until it delivers again. The optimistic slot is unaffected.
    pub fn set_snubbed(&self, id: u64, snubbed: bool, p: &ChokeParams, seeding: bool) {
        let mut s = self.st.lock().unwrap();
        let optimistic = s.optimistic;
        let Some(peer) = s.peers.get_mut(&id) else { return };
        if peer.snubbed == snubbed {
            return;
        }
        peer.snubbed = snubbed;
        let mut changed = false;
        if snubbed && !seeding && peer.unchoked && optimistic != Some(id) {
            peer.unchoked = false;
            changed = true;
        }
        // a slot may have opened up, either way
        changed |= Self::fill_free_slots(&mut s, p, seeding);
        if changed {
            self.changed.send_modify(|g| *g += 1);
        }
    }
    pub fn is_snubbed(&self, id: u64) -> bool {
        self.st.lock().unwrap().peers.get(&id).is_some_and(|p| p.snubbed)
    }
    pub fn snubbed_count(&self) -> usize {
        self.st.lock().unwrap().peers.values().filter(|p| p.snubbed).count()
    }

    pub fn is_unchoked(&self, id: u64) -> bool {
        self.st.lock().unwrap().peers.get(&id).is_some_and(|p| p.unchoked)
    }
    pub fn unchoked_count(&self) -> usize {
        self.st.lock().unwrap().peers.values().filter(|p| p.unchoked).count()
    }
    pub fn peer_count(&self) -> usize {
        self.st.lock().unwrap().peers.len()
    }

    /// Re-evaluate if `interval` has passed. Returns whether it ran.
    pub fn maybe_rechoke(&self, p: &ChokeParams, seeding: bool) -> bool {
        let now = Instant::now();
        let mut s = self.st.lock().unwrap();
        if now.saturating_duration_since(s.last) < p.interval {
            return false;
        }
        let changed = Self::rechoke_at(&mut s, p, seeding, now);
        drop(s);
        if changed {
            self.changed.send_modify(|g| *g += 1);
        }
        true
    }

    fn next_rand(s: &mut State) -> u64 {
        s.rng ^= s.rng << 13;
        s.rng ^= s.rng >> 7;
        s.rng ^= s.rng << 17;
        s.rng
    }

    /// Rank interested peers: best reciprocators first, ties go to the longest-connected.
    fn ranked(s: &State, seeding: bool) -> Vec<u64> {
        let mut c: Vec<(u64, f64, Instant)> = s
            .peers
            .iter()
            .filter(|(_, p)| p.interested)
            .map(|(id, p)| (*id, if seeding { p.up_rate } else { p.down_rate }, p.since))
            .collect();
        c.sort_by(|a, b| {
            b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.2.cmp(&b.2)).then(a.0.cmp(&b.0))
        });
        c.into_iter().map(|x| x.0).collect()
    }

    /// Peers that may hold a regular slot: while downloading, not the snubbed ones.
    fn eligible(s: &State, id: u64, seeding: bool) -> bool {
        seeding || !s.peers[&id].snubbed
    }

    /// Hand unused slots to the best interested peers (used when somebody leaves).
    fn fill_free_slots(s: &mut State, p: &ChokeParams, seeding: bool) -> bool {
        let mut free = p.slots.saturating_sub(s.peers.values().filter(|x| x.unchoked).count());
        let mut changed = false;
        for id in Self::ranked(s, seeding) {
            if free == 0 {
                break;
            }
            if !Self::eligible(s, id, seeding) {
                continue;
            }
            let peer = s.peers.get_mut(&id).unwrap();
            if !peer.unchoked {
                peer.unchoked = true;
                free -= 1;
                changed = true;
            }
        }
        changed
    }

    fn rechoke_at(s: &mut State, p: &ChokeParams, seeding: bool, now: Instant) -> bool {
        // fold the bytes moved since the last round into a smoothed rate
        for peer in s.peers.values_mut() {
            let (d, u) = (peer.stats.down.load(Ordering::Relaxed), peer.stats.up.load(Ordering::Relaxed));
            peer.down_rate = 0.5 * peer.down_rate + 0.5 * d.saturating_sub(peer.last_down) as f64;
            peer.up_rate = 0.5 * peer.up_rate + 0.5 * u.saturating_sub(peer.last_up) as f64;
            peer.last_down = d;
            peer.last_up = u;
        }
        s.last = now;
        s.round += 1;

        let ranked = Self::ranked(s, seeding);
        let regular: HashSet<u64> =
            ranked.iter().copied().filter(|id| Self::eligible(s, *id, seeding)).take(p.slots).collect();

        // optimistic slot: keep it unless it became useless, or it is time to rotate
        let valid =
            s.optimistic.is_some_and(|o| s.peers.get(&o).is_some_and(|x| x.interested) && !regular.contains(&o));
        let rotate = p.optimistic_rounds > 0 && s.round.is_multiple_of(p.optimistic_rounds);
        if p.optimistic_rounds == 0 {
            s.optimistic = None; // 0 disables optimistic unchoking
        } else if !valid || rotate {
            let pool: Vec<u64> = ranked
                .iter()
                .copied()
                .filter(|id| {
                    !regular.contains(id) && Some(*id) != s.optimistic.filter(|_| rotate && ranked.len() > p.slots + 1)
                })
                .collect();
            s.optimistic =
                if pool.is_empty() { None } else { Some(pool[(Self::next_rand(s) % pool.len() as u64) as usize]) };
        }

        let mut changed = false;
        let opt = s.optimistic;
        for (id, peer) in s.peers.iter_mut() {
            let want = peer.interested && (regular.contains(id) || Some(*id) == opt);
            if peer.unchoked != want {
                peer.unchoked = want;
                changed = true;
            }
        }
        changed
    }

    #[cfg(test)]
    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.st.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(slots: usize) -> ChokeParams {
        ChokeParams { slots, interval: Duration::from_secs(10), optimistic_rounds: 3 }
    }
    fn peer(c: &Choker) -> (u64, Arc<PeerStats>) {
        let st = Arc::new(PeerStats::default());
        (c.register(st.clone()), st)
    }
    fn unchoked(c: &Choker, ids: &[u64]) -> Vec<u64> {
        ids.iter().copied().filter(|i| c.is_unchoked(*i)).collect()
    }
    fn round(c: &Choker, params: &ChokeParams, seeding: bool) {
        let now = Instant::now();
        c.with(|s| Choker::rechoke_at(s, params, seeding, now));
    }

    #[test]
    fn free_slots_are_granted_immediately_and_then_run_out() {
        let c = Choker::new();
        let ids: Vec<u64> = (0..6).map(|_| peer(&c).0).collect();
        let params = p(4);
        for id in &ids {
            c.set_interested(*id, true, &params);
        }
        assert_eq!(unchoked(&c, &ids), ids[..4].to_vec(), "first four get the slots, the rest wait");
        assert_eq!(c.unchoked_count(), 4);
    }

    #[test]
    fn uninterested_peers_are_never_unchoked_and_lose_slots_at_once() {
        let c = Choker::new();
        let (a, _) = peer(&c);
        let (b, _) = peer(&c);
        let params = p(4);
        c.set_interested(a, true, &params);
        assert!(c.is_unchoked(a) && !c.is_unchoked(b));
        round(&c, &params, false);
        assert!(!c.is_unchoked(b), "a peer that never asked is not helped by a rechoke");
        c.set_interested(a, false, &params);
        assert!(!c.is_unchoked(a));
        c.set_interested(a, false, &params); // repeated message is harmless
        c.set_interested(999, true, &params); // unknown id is ignored
    }

    #[test]
    fn leeching_rewards_whoever_sends_us_the_most() {
        let c = Choker::new();
        let peers: Vec<_> = (0..8).map(|_| peer(&c)).collect();
        let params = p(3);
        for (id, _) in &peers {
            c.set_interested(*id, true, &params);
        }
        // peer i gave us i * 1000 bytes this round: 7, 6, 5 are the best three
        for (i, (_, st)) in peers.iter().enumerate() {
            st.down.store(i as u64 * 1000, Ordering::Relaxed);
        }
        round(&c, &params, false);
        let ids: Vec<u64> = peers.iter().map(|x| x.0).collect();
        let got = unchoked(&c, &ids);
        for best in [7usize, 6, 5] {
            assert!(got.contains(&ids[best]), "peer {best} must be unchoked: {got:?}");
        }
        assert_eq!(got.len(), 4, "three regular slots plus one optimistic");
        assert!(!got.contains(&ids[0]) || got.len() == 4);
    }

    #[test]
    fn seeding_rewards_whoever_downloads_the_most_from_us() {
        let c = Choker::new();
        let peers: Vec<_> = (0..6).map(|_| peer(&c)).collect();
        let params = ChokeParams { optimistic_rounds: 0, ..p(2) }; // no optimistic slot: isolate the ranking
        for (id, _) in &peers {
            c.set_interested(*id, true, &params);
        }
        for (i, (_, st)) in peers.iter().enumerate() {
            st.up.store([10, 500, 20, 900, 30, 40][i], Ordering::Relaxed);
            st.down.store(1_000_000 - i as u64, Ordering::Relaxed); // irrelevant while seeding
        }
        round(&c, &params, true);
        let ids: Vec<u64> = peers.iter().map(|x| x.0).collect();
        assert_eq!(unchoked(&c, &ids), vec![ids[1], ids[3]]);
    }

    #[test]
    fn rates_are_smoothed_across_rounds() {
        let c = Choker::new();
        let (a, sa) = peer(&c);
        let (b, sb) = peer(&c);
        let params = ChokeParams { optimistic_rounds: 0, ..p(1) };
        c.set_interested(a, true, &params);
        c.set_interested(b, true, &params);
        // a was great for a long time, then goes quiet; b is steady and modest
        for _ in 0..6 {
            sa.down.fetch_add(10_000, Ordering::Relaxed);
            sb.down.fetch_add(1_000, Ordering::Relaxed);
            round(&c, &params, false);
        }
        assert!(c.is_unchoked(a) && !c.is_unchoked(b));
        round(&c, &params, false); // a sends nothing
        assert!(c.is_unchoked(a), "one quiet round does not dethrone a long-term contributor");
        for _ in 0..6 {
            sb.down.fetch_add(1_000, Ordering::Relaxed);
            round(&c, &params, false);
        }
        assert!(c.is_unchoked(b) && !c.is_unchoked(a), "sustained silence does");
    }

    #[test]
    fn optimistic_slot_rotates_through_everyone_and_only_picks_interested_peers() {
        let c = Choker::new();
        let good = peer(&c);
        let others: Vec<_> = (0..5).map(|_| peer(&c)).collect();
        let lurker = peer(&c); // never interested
        let params = p(1);
        c.set_interested(good.0, true, &params);
        for (id, _) in &others {
            c.set_interested(*id, true, &params);
        }
        let mut ever = HashSet::new();
        // the pick is random, so allow far more rounds than it takes to meet all five (60 missed one too often)
        for r in 0..600 {
            good.1.down.fetch_add(1_000_000, Ordering::Relaxed); // always the best
            round(&c, &params, false);
            for (id, _) in &others {
                if c.is_unchoked(*id) {
                    ever.insert(*id);
                }
            }
            assert!(c.is_unchoked(good.0), "round {r}: the best peer keeps its slot");
            assert!(!c.is_unchoked(lurker.0), "round {r}: uninterested peers never get the optimistic slot");
            assert!(c.unchoked_count() <= 2, "round {r}: one regular + one optimistic at most");
        }
        assert_eq!(ever.len(), others.len(), "every waiting peer got its turn: {ever:?}");
    }

    #[test]
    fn a_leaving_peer_frees_its_slot_for_the_next_in_line() {
        let c = Choker::new();
        let peers: Vec<_> = (0..4).map(|_| peer(&c)).collect();
        let params = p(2);
        for (id, _) in &peers {
            c.set_interested(*id, true, &params);
        }
        let ids: Vec<u64> = peers.iter().map(|x| x.0).collect();
        assert_eq!(unchoked(&c, &ids), ids[..2].to_vec());
        let mut rx = c.subscribe();
        rx.mark_unchanged();
        c.unregister(ids[0], &params, false);
        assert!(rx.has_changed().unwrap(), "sessions are told");
        assert_eq!(c.unchoked_count(), 2, "slot refilled without waiting for the next round");
        assert!(!c.is_unchoked(ids[0]));
        c.unregister(ids[0], &params, false); // second removal is harmless
        assert_eq!(c.peer_count(), 3);
    }

    #[test]
    fn a_snubbed_peer_loses_its_regular_slot_at_once_and_the_next_in_line_takes_it() {
        let c = Choker::new();
        let ids: Vec<(u64, Arc<PeerStats>)> = (0..5).map(|_| peer(&c)).collect();
        let params = ChokeParams { slots: 2, interval: Duration::from_secs(10), optimistic_rounds: 0 };
        for (id, st) in &ids {
            c.set_interested(*id, true, &params);
            st.down.store(1_000, Ordering::Relaxed);
        }
        ids[0].1.down.store(900_000, Ordering::Relaxed); // the star
        ids[1].1.down.store(500_000, Ordering::Relaxed);
        ids[2].1.down.store(300_000, Ordering::Relaxed);
        round(&c, &params, false);
        let all: Vec<u64> = ids.iter().map(|x| x.0).collect();
        assert_eq!(unchoked(&c, &all), vec![ids[0].0, ids[1].0]);
        // the star stops delivering: choked now, not at the next round, and the best waiting peer moves up
        c.set_snubbed(ids[0].0, true, &params, false);
        assert!(c.is_snubbed(ids[0].0) && c.snubbed_count() == 1);
        assert_eq!(unchoked(&c, &all), vec![ids[1].0, ids[2].0]);
        // and it stays out round after round although its (smoothed) rate is still the highest
        for _ in 0..5 {
            round(&c, &params, false);
            assert!(!c.is_unchoked(ids[0].0), "a snubbed peer must not hold a regular slot");
            assert_eq!(c.unchoked_count(), 2);
        }
    }

    #[test]
    fn a_recovered_peer_is_eligible_again() {
        let c = Choker::new();
        let (a, sa) = peer(&c);
        let (b, sb) = peer(&c);
        let params = ChokeParams { slots: 1, interval: Duration::from_secs(10), optimistic_rounds: 0 };
        c.set_interested(a, true, &params);
        c.set_interested(b, true, &params);
        sa.down.store(1_000_000, Ordering::Relaxed);
        sb.down.store(10, Ordering::Relaxed);
        c.set_snubbed(a, true, &params, false);
        round(&c, &params, false);
        assert_eq!(unchoked(&c, &[a, b]), vec![b]);
        c.set_snubbed(a, false, &params, false);
        assert!(!c.is_snubbed(a));
        round(&c, &params, false);
        assert_eq!(unchoked(&c, &[a, b]), vec![a], "the better peer wins the slot back");
    }

    #[test]
    fn a_snubbed_peer_can_still_win_the_optimistic_slot() {
        let c = Choker::new();
        let healthy = peer(&c);
        let snubbed = peer(&c);
        let params = ChokeParams { slots: 1, interval: Duration::from_secs(10), optimistic_rounds: 1 };
        c.set_interested(healthy.0, true, &params);
        c.set_interested(snubbed.0, true, &params);
        c.set_snubbed(snubbed.0, true, &params, false);
        let mut got_it = false;
        for _ in 0..10 {
            healthy.1.down.fetch_add(1_000_000, Ordering::Relaxed);
            round(&c, &params, false);
            assert!(c.is_unchoked(healthy.0));
            got_it |= c.is_unchoked(snubbed.0);
        }
        assert!(got_it, "optimistic unchoking is how a snubbed peer gets another chance");
    }

    #[test]
    fn snubs_do_not_matter_while_seeding_and_free_slots_skip_snubbed_peers() {
        let c = Choker::new();
        let (a, sa) = peer(&c);
        let (b, _) = peer(&c);
        let params = ChokeParams { slots: 1, interval: Duration::from_secs(10), optimistic_rounds: 0 };
        c.set_interested(a, true, &params);
        c.set_interested(b, true, &params);
        sa.up.store(1_000_000, Ordering::Relaxed);
        c.set_snubbed(a, true, &params, true); // flagged, but we are seeding: ranking is by what we gave them
        round(&c, &params, true);
        assert_eq!(unchoked(&c, &[a, b]), vec![a]);
        // a snubbed peer that becomes interested is not handed a free slot while we download
        let c2 = Choker::new();
        let (x, _) = peer(&c2);
        c2.set_snubbed(x, true, &params, false);
        c2.set_interested(x, true, &params);
        assert!(!c2.is_unchoked(x));
        // unknown ids and repeats are harmless
        c2.set_snubbed(9999, true, &params, false);
        c2.set_snubbed(x, true, &params, false);
        assert_eq!(c2.snubbed_count(), 1);
        c2.unregister(x, &params, false);
        assert_eq!(c2.snubbed_count(), 0);
    }

    #[test]
    fn rechoke_respects_its_interval() {
        let c = Choker::new();
        let params = ChokeParams { interval: Duration::from_secs(3600), ..p(1) };
        assert!(!c.maybe_rechoke(&params, false), "just created: not due");
        let params = ChokeParams { interval: Duration::ZERO, ..p(1) };
        assert!(c.maybe_rechoke(&params, false));
    }

    #[test]
    fn zero_slots_still_serves_one_optimistic_peer() {
        let c = Choker::new();
        let (a, _) = peer(&c);
        let (b, _) = peer(&c);
        let params = p(0);
        c.set_interested(a, true, &params);
        c.set_interested(b, true, &params);
        assert_eq!(c.unchoked_count(), 0);
        round(&c, &params, false);
        assert_eq!(c.unchoked_count(), 1);
    }
}
