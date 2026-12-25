//! Bitfields and a rarest-first piece picker.
use core::fmt;
use std::collections::{HashMap, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitfield {
    bytes: Vec<u8>, // MSB-first, exactly the wire layout
    len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitfieldError {
    WrongLength { expected: usize, got: usize },
    SpareBitsSet,
}
impl fmt::Display for BitfieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BitfieldError::WrongLength { expected, got } => write!(f, "bitfield is {got} bytes, expected {expected}"),
            BitfieldError::SpareBitsSet => write!(f, "bitfield has bits set past the last piece"),
        }
    }
}
impl std::error::Error for BitfieldError {}

impl Bitfield {
    pub fn new(len: usize) -> Self {
        Bitfield { bytes: vec![0; len.div_ceil(8)], len }
    }
    pub fn full(len: usize) -> Self {
        let mut b = Bitfield { bytes: vec![0xff; len.div_ceil(8)], len };
        b.clear_spare();
        b
    }
    /// Validate a peer-supplied bitfield (length and zeroed spare bits, per BEP 3).
    pub fn from_wire(bytes: &[u8], len: usize) -> Result<Self, BitfieldError> {
        let expected = len.div_ceil(8);
        if bytes.len() != expected {
            return Err(BitfieldError::WrongLength { expected, got: bytes.len() });
        }
        let b = Bitfield { bytes: bytes.to_vec(), len };
        let mut c = b.clone();
        c.clear_spare();
        if c.bytes != b.bytes {
            return Err(BitfieldError::SpareBitsSet);
        }
        Ok(b)
    }
    fn clear_spare(&mut self) {
        let rem = self.len % 8;
        if rem != 0 {
            if let Some(last) = self.bytes.last_mut() {
                *last &= 0xffu8 << (8 - rem);
            }
        }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    #[inline]
    pub fn get(&self, i: usize) -> bool {
        i < self.len && self.bytes[i >> 3] & (0x80 >> (i & 7)) != 0
    }
    #[inline]
    pub fn set(&mut self, i: usize) {
        assert!(i < self.len);
        self.bytes[i >> 3] |= 0x80 >> (i & 7);
    }
    #[inline]
    pub fn clear(&mut self, i: usize) {
        assert!(i < self.len);
        self.bytes[i >> 3] &= !(0x80 >> (i & 7));
    }
    pub fn count_ones(&self) -> usize {
        self.bytes.iter().map(|b| b.count_ones() as usize).sum()
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
    /// Indices of set bits, skipping empty bytes quickly.
    pub fn iter_ones(&self) -> impl Iterator<Item = usize> + '_ {
        self.bytes
            .iter()
            .enumerate()
            .filter(|(_, b)| **b != 0)
            .flat_map(|(i, b)| (0..8).filter(move |k| b & (0x80 >> k) != 0).map(move |k| i * 8 + k))
    }
}

/// A per-picker seed: wall-clock nanoseconds mixed with a process-wide counter, so two pickers
/// created in the same instant still differ.
fn seed() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    (nanos ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1
}
/// xorshift64*: plenty for shuffling, no dependency.
fn next(s: &mut u64) -> u64 {
    *s ^= *s >> 12;
    *s ^= *s << 25;
    *s ^= *s >> 27;
    s.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

/// How much a piece (or a file) is wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Priority {
    /// Not downloaded.
    Skip,
    #[default]
    Normal,
    /// Requested before everything that is `Normal`.
    High,
}

/// What a piece is to us right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceState {
    Have,
    /// Some session is fetching it.
    Pending,
    Missing,
    /// Not wanted, so it will not be requested.
    Skipped,
}

/// How many connected peers have each piece, summarised.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Availability {
    /// Fewest peers that have any one piece (0 = some piece is nowhere to be had right now).
    pub min: u32,
    pub max: u32,
    pub mean: f64,
    /// Pieces no connected peer has.
    pub unavailable: usize,
    /// "Distributed copies": the whole copies of the torrent the swarm holds (`min`), plus the fraction of
    /// pieces that exist in one more. 3.40 = every piece has 3 holders and 40 % have a fourth.
    pub copies: f64,
}

/// Chooses which piece to ask for, among those still wanted: rarest first, or in index order
/// when [sequential](Picker::set_sequential). [`Priority::High`] pieces go before normal ones.
///
/// Pieces we want, do not have and have not requested ("active") live in
/// `buckets[class][availability]`, so a rarest-first pick only looks at the rarest buckets first,
/// and every update is O(1).
pub struct Picker {
    have: Bitfield,
    /// Wanted and not yet ours.
    need: Bitfield,
    prio: Vec<Priority>,
    sequential: bool,
    /// Every piece below this index is ours or skipped (where a sequential scan starts).
    low: usize,
    pending: Bitfield,
    avail: Vec<u32>,
    /// `[high, normal]`.
    buckets: [Vec<Vec<u32>>; 2],
    /// Active pieces of high priority.
    nhigh: usize,
    slot: Vec<u32>, // index of the piece inside its bucket (valid while active)
    /// Pieces wanted and not yet ours.
    missing: usize,
    rng: u64,
    /// How many sessions are working on each pending piece (more than one only in endgame).
    holders: Vec<u8>,
    /// Pieces with every block here, being hashed: not to be asked for again unless the hash fails.
    checking: Bitfield,
    /// Pieces that are pending, wanted and not yet ours.
    npending: usize,
    /// Free pieces of which some blocks have arrived, the longest waiting first: picked before anything new.
    partial: VecDeque<u32>,
    /// For each piece being fetched or partly here: who has been fetching it, or `None` once more than one has.
    sources: HashMap<u32, Option<u64>>,
}

impl Picker {
    pub fn new(num_pieces: usize) -> Self {
        // Equally rare pieces are taken in bucket order. If that order were 0,1,2... every client
        // would fetch the same pieces at the same time and have nothing to trade with its
        // neighbours, so each picker keeps its buckets in its own random order: shuffled here,
        // and every piece that later moves between buckets is inserted at a random position.
        let mut order: Vec<u32> = (0..num_pieces as u32).collect();
        let mut rng = seed();
        for i in (1..order.len()).rev() {
            order.swap(i, (next(&mut rng) % (i as u64 + 1)) as usize);
        }
        let mut slot = vec![0u32; num_pieces];
        for (i, &p) in order.iter().enumerate() {
            slot[p as usize] = i as u32;
        }
        Picker {
            have: Bitfield::new(num_pieces),
            need: Bitfield::full(num_pieces),
            prio: vec![Priority::Normal; num_pieces],
            sequential: false,
            low: 0,
            pending: Bitfield::new(num_pieces),
            avail: vec![0; num_pieces],
            buckets: [Vec::new(), vec![order]],
            nhigh: 0,
            slot,
            missing: num_pieces,
            rng,
            holders: vec![0; num_pieces],
            checking: Bitfield::new(num_pieces),
            npending: 0,
            partial: VecDeque::new(),
            sources: HashMap::new(),
        }
    }
    /// Per piece: ours, being fetched right now, or still missing.
    pub fn states(&self) -> Vec<PieceState> {
        (0..self.avail.len())
            .map(|i| {
                if self.have.get(i) {
                    PieceState::Have
                } else if self.pending.get(i) {
                    PieceState::Pending
                } else if self.prio[i] == Priority::Skip {
                    PieceState::Skipped
                } else {
                    PieceState::Missing
                }
            })
            .collect()
    }

    /// How well the connected peers cover the torrent (see [`Availability`]).
    pub fn swarm_availability(&self) -> Availability {
        let n = self.avail.len();
        if n == 0 {
            return Availability::default();
        }
        let min = *self.avail.iter().min().unwrap();
        let max = *self.avail.iter().max().unwrap();
        let total: u64 = self.avail.iter().map(|&a| u64::from(a)).sum();
        let above = self.avail.iter().filter(|&&a| a > min).count();
        Availability {
            min,
            max,
            mean: total as f64 / n as f64,
            unavailable: self.avail.iter().filter(|&&a| a == 0).count(),
            // whole copies every piece has, plus the share of pieces that have one more
            copies: f64::from(min) + above as f64 / n as f64,
        }
    }

    pub fn num_pieces(&self) -> usize {
        self.avail.len()
    }
    pub fn have(&self) -> &Bitfield {
        &self.have
    }
    /// Do we have every piece that is wanted?
    pub fn is_complete(&self) -> bool {
        self.missing == 0
    }
    pub fn priority(&self, i: usize) -> Priority {
        self.prio[i]
    }
    pub fn sequential(&self) -> bool {
        self.sequential
    }
    /// Pick pieces in index order (for playing a file while it arrives) instead of rarest first.
    pub fn set_sequential(&mut self, on: bool) {
        self.sequential = on;
    }
    /// Change how much a piece is wanted. A piece already being fetched is finished even if skipped.
    pub fn set_priority(&mut self, i: usize, p: Priority) {
        if i >= self.prio.len() || self.prio[i] == p {
            return;
        }
        if self.is_active(i) {
            self.bucket_remove(i);
        }
        let had_need = self.need.get(i);
        self.prio[i] = p;
        let needs = p != Priority::Skip && !self.have.get(i);
        if needs != had_need {
            let pending = usize::from(self.pending.get(i));
            if needs {
                self.need.set(i);
                self.missing += 1;
                self.npending += pending;
            } else {
                self.need.clear(i);
                self.missing -= 1;
                self.npending -= pending;
            }
        }
        if needs {
            self.low = self.low.min(i);
        }
        if self.is_active(i) {
            self.bucket_insert(i);
        }
    }
    pub fn availability(&self, i: usize) -> u32 {
        self.avail[i]
    }

    #[inline]
    fn is_active(&self, p: usize) -> bool {
        self.need.get(p) && !self.pending.get(p)
    }
    fn class(&self, p: usize) -> usize {
        usize::from(self.prio[p] != Priority::High)
    }
    fn bucket_insert(&mut self, p: usize) {
        let a = self.avail[p] as usize;
        let c = self.class(p);
        self.nhigh += usize::from(c == 0);
        let buckets = &mut self.buckets[c];
        if buckets.len() <= a {
            buckets.resize_with(a + 1, Vec::new);
        }
        let len = buckets[a].len();
        buckets[a].push(p as u32);
        // land somewhere random in the bucket: swap with a random member (O(1))
        let j = (next(&mut self.rng) % (len as u64 + 1)) as usize;
        buckets[a].swap(j, len);
        let moved = buckets[a][len];
        self.slot[moved as usize] = len as u32;
        self.slot[p] = j as u32;
    }
    fn bucket_remove(&mut self, p: usize) {
        let c = self.class(p);
        self.nhigh -= usize::from(c == 0);
        let b = &mut self.buckets[c][self.avail[p] as usize];
        let i = self.slot[p] as usize;
        let last = *b.last().expect("active piece must be in its bucket");
        b.swap_remove(i);
        if i < b.len() {
            self.slot[last as usize] = i as u32;
        }
    }
    fn bump(&mut self, p: usize, up: bool) {
        let active = self.is_active(p);
        if active {
            self.bucket_remove(p);
        }
        if up {
            self.avail[p] += 1;
        } else {
            self.avail[p] = self.avail[p].saturating_sub(1);
        }
        if active {
            self.bucket_insert(p);
        }
    }

    /// Does `peer` have any piece we want and do not have yet (requested or not)?
    pub fn wants(&self, peer: &Bitfield) -> bool {
        peer.bytes.iter().zip(&self.need.bytes).any(|(p, n)| p & n != 0)
    }

    /// A peer announced its full bitfield.
    pub fn peer_joined(&mut self, peer: &Bitfield) {
        for i in peer.iter_ones() {
            self.bump(i, true);
        }
    }
    /// The peer disconnected; remove its contribution.
    pub fn peer_left(&mut self, peer: &Bitfield) {
        for i in peer.iter_ones() {
            self.bump(i, false);
        }
    }
    pub fn peer_has(&mut self, index: usize) {
        if index < self.avail.len() {
            self.bump(index, true);
        }
    }

    /// The first active piece in index order that `peer` has, high priority first.
    fn first_in_order(&mut self, peer: &Bitfield) -> Option<usize> {
        let n = self.prio.len();
        while self.low < n && !self.need.get(self.low) {
            self.low += 1;
        }
        let usable = |p: usize| self.is_active(p) && peer.get(p);
        if self.nhigh > 0 {
            if let Some(p) = (self.low..n).find(|&p| self.prio[p] == Priority::High && usable(p)) {
                return Some(p);
            }
        }
        (self.low..n).find(|&p| usable(p))
    }

    /// Choose a wanted piece `peer` has that we neither have nor already requested and mark it pending: one
    /// that is partly here if there is one, otherwise the rarest (or the earliest when sequential).
    pub fn pick(&mut self, peer: &Bitfield) -> Option<usize> {
        debug_assert_eq!(peer.len(), self.avail.len());
        // finishing what is partly here beats starting anew, unless something more wanted waits
        let resumable = |&p: &u32| {
            let p = p as usize;
            self.is_active(p) && peer.get(p) && (self.nhigh == 0 || self.prio[p] == Priority::High)
        };
        let found = if let Some(p) = self.partial.iter().copied().find(resumable) {
            p as usize
        } else if self.sequential {
            self.first_in_order(peer)?
        } else {
            self.buckets.iter().flatten().find_map(|b| b.iter().copied().find(|&p| peer.get(p as usize)))? as usize
        };
        if let Some(at) = self.partial.iter().position(|&p| p as usize == found) {
            self.partial.remove(at);
        }
        self.bucket_remove(found);
        self.pending.set(found);
        self.holders[found] = 1;
        self.npending += 1;
        Some(found)
    }

    /// Is every piece we still miss already being fetched by some session? Then there is nothing
    /// new to ask for, and the only way to finish sooner is to fetch the stragglers from more peers.
    pub fn all_requested(&self) -> bool {
        self.missing > 0 && self.npending == self.missing
    }
    /// How many sessions are working on this piece right now.
    pub fn holders(&self, index: usize) -> usize {
        self.holders.get(index).copied().unwrap_or(0) as usize
    }

    /// Endgame: join another session in fetching a pending piece. Only when everything missing is
    /// pending already. Takes a piece `peer` has, that `skip` does not exclude (the caller's own
    /// pieces) and that fewer than `copies` sessions are working on; the least duplicated wins.
    /// The caller becomes one more holder and must give the piece back with [`Picker::release`].
    pub fn endgame_pick(&mut self, peer: &Bitfield, skip: impl Fn(usize) -> bool, copies: usize) -> Option<usize> {
        if !self.all_requested() || copies < 2 {
            return None;
        }
        let copies = copies.min(usize::from(u8::MAX));
        let mut best: Option<(u8, usize)> = None;
        for (byte, &need) in self.need.bytes.iter().enumerate() {
            let mut bits = need;
            while bits != 0 {
                let bit = bits.leading_zeros() as usize; // the wire layout is MSB-first
                bits &= !(0x80u8 >> bit);
                let i = byte * 8 + bit;
                if i >= self.avail.len() {
                    break;
                }
                let h = self.holders[i];
                if peer.get(i)
                    && self.pending.get(i)
                    && !self.checking.get(i)
                    && (h as usize) < copies
                    && !skip(i)
                    && best.is_none_or(|(bh, _)| h < bh)
                {
                    best = Some((h, i));
                    if h <= 1 {
                        break; // nobody does better than a single holder
                    }
                }
            }
            if best.is_some_and(|(h, _)| h <= 1) {
                break;
            }
        }
        let (_, i) = best?;
        self.holders[i] += 1;
        Some(i)
    }

    /// All of a piece's blocks are here and its hash is being checked (`true`), or that check is over.
    pub fn set_checking(&mut self, index: usize, on: bool) {
        if index >= self.avail.len() {
        } else if on {
            self.checking.set(index);
        } else {
            self.checking.clear(index);
        }
    }
    pub fn is_checking(&self, index: usize) -> bool {
        index < self.avail.len() && self.checking.get(index)
    }

    /// Remember that a released piece has some of its blocks, so that it is the next to be finished.
    /// `false` if the piece is no longer wanted: what arrived of it can go.
    pub fn keep_partial(&mut self, index: usize) -> bool {
        if index >= self.avail.len() || !self.is_active(index) {
            return false;
        }
        if !self.partial.contains(&(index as u32)) {
            self.partial.push_back(index as u32);
        }
        true
    }
    /// Like [`Picker::pick`], but leave the half-received pieces to others if there is anything else: for a
    /// peer that has gone quiet, which should not sit on a piece that is nearly done.
    pub fn pick_fresh(&mut self, peer: &Bitfield) -> Option<usize> {
        if self.partial.is_empty() {
            return self.pick(peer);
        }
        let mut fresh = peer.clone();
        for &p in &self.partial {
            fresh.clear(p as usize);
        }
        self.pick(&fresh).or_else(|| self.pick(peer))
    }
    /// While more than `keep` pieces wait half-received, give up the oldest and return it: its blocks can go.
    pub fn trim_partial(&mut self, keep: usize) -> Option<usize> {
        if self.partial.len() <= keep {
            return None;
        }
        let oldest = self.partial.pop_front()?;
        self.sources.remove(&oldest);
        Some(oldest as usize)
    }
    /// Nothing received of this piece is left.
    pub fn forget_data(&mut self, index: usize) {
        if index < self.avail.len() {
            self.partial.retain(|&p| p as usize != index);
            self.sources.remove(&(index as u32));
        }
    }
    /// Note that `who` (any number that tells connections apart) is fetching this piece.
    pub fn mark_source(&mut self, index: usize, who: u64) {
        let seen = self.sources.entry(index as u32).or_insert(Some(who));
        if *seen != Some(who) {
            *seen = None;
        }
    }
    /// Has more than one connection fetched this piece? Then a failed hash cannot be pinned on one.
    pub fn is_mixed(&self, index: usize) -> bool {
        self.sources.get(&(index as u32)) == Some(&None)
    }

    /// Give a requested piece back (peer choked us, disconnected, hash failed...). Returns whether
    /// the piece is free again: `false` when another session is still working on it (endgame),
    /// in which case what has been buffered for it must be kept.
    pub fn release(&mut self, index: usize) -> bool {
        if index < self.avail.len() && self.pending.get(index) && !self.have.get(index) {
            if self.holders[index] > 1 {
                self.holders[index] -= 1;
                return false;
            }
            self.holders[index] = 0;
            self.pending.clear(index);
            if self.need.get(index) {
                self.npending -= 1;
                self.bucket_insert(index);
            }
            return true;
        }
        false
    }

    /// Piece verified and written.
    pub fn complete(&mut self, index: usize) {
        if index < self.avail.len() && !self.have.get(index) {
            if self.is_active(index) {
                self.bucket_remove(index);
            }
            if self.need.get(index) {
                self.missing -= 1;
                self.npending -= usize::from(self.pending.get(index));
                self.need.clear(index);
            }
            self.holders[index] = 0;
            self.checking.clear(index);
            self.have.set(index);
            self.pending.clear(index);
            self.forget_data(index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bf(len: usize, ones: &[usize]) -> Bitfield {
        let mut b = Bitfield::new(len);
        ones.iter().for_each(|&i| b.set(i));
        b
    }

    #[test]
    fn bitfield_basics() {
        let mut b = Bitfield::new(10);
        assert_eq!(b.as_bytes().len(), 2);
        b.set(0);
        b.set(9);
        assert!(b.get(0) && b.get(9) && !b.get(5) && !b.get(10));
        assert_eq!(b.as_bytes(), &[0x80, 0x40]);
        assert_eq!(b.count_ones(), 2);
        assert_eq!(b.iter_ones().collect::<Vec<_>>(), vec![0, 9]);
        b.clear(0);
        assert!(!b.get(0));
        assert_eq!(Bitfield::full(10).count_ones(), 10);
    }

    #[test]
    fn wire_validation() {
        assert!(Bitfield::from_wire(&[0xff, 0xc0], 10).is_ok());
        assert_eq!(Bitfield::from_wire(&[0xff], 10), Err(BitfieldError::WrongLength { expected: 2, got: 1 }));
        assert_eq!(Bitfield::from_wire(&[0xff, 0xc1], 10), Err(BitfieldError::SpareBitsSet));
    }

    #[test]
    fn equally_rare_pieces_come_in_a_different_order_for_every_picker() {
        let all = Bitfield::full(200);
        // the realistic path: a peer's bitfield arrives first, moving every piece to availability 1
        let order = |mut p: Picker| -> Vec<usize> {
            p.peer_joined(&all);
            (0..200).map(|_| p.pick(&all).unwrap()).collect()
        };
        let (a, b) = (order(Picker::new(200)), order(Picker::new(200)));
        let mut sorted = a.clone();
        sorted.sort();
        assert_eq!(sorted, (0..200).collect::<Vec<_>>(), "still every piece exactly once");
        assert_ne!(a, b, "two clients must not request in lockstep");
        assert_ne!(a, (0..200).collect::<Vec<_>>(), "and not in index order");
    }

    #[test]
    fn a_piece_being_hashed_is_not_joined_in_endgame() {
        let mut p = Picker::new(1);
        let all = Bitfield::full(1);
        p.peer_joined(&all);
        p.pick(&all).unwrap();
        p.set_checking(0, true);
        assert_eq!(p.endgame_pick(&all, |_| false, 3), None, "every block is here already");
        p.set_checking(0, false); // the hash failed
        assert_eq!(p.endgame_pick(&all, |_| false, 3), Some(0));
    }

    #[test]
    fn endgame_starts_only_when_every_missing_piece_is_already_requested() {
        let mut p = Picker::new(4);
        let all = Bitfield::full(4);
        p.peer_joined(&all);
        assert!(!p.all_requested());
        assert_eq!(p.endgame_pick(&all, |_| false, 3), None, "unrequested pieces remain: not endgame");
        let got: Vec<usize> = (0..4).map(|_| p.pick(&all).unwrap()).collect();
        assert!(p.all_requested());
        assert_eq!(p.pick(&all), None);
        let dup = p.endgame_pick(&all, |_| false, 3).expect("everything is pending now");
        assert!(got.contains(&dup));
        assert_eq!(p.holders(dup), 2);
        // a finished piece no longer counts, and with nothing missing there is no endgame
        for i in 0..4 {
            p.complete(i);
        }
        assert!(!p.all_requested());
        assert_eq!(p.endgame_pick(&all, |_| false, 3), None);
    }

    #[test]
    fn endgame_picks_respect_the_peer_the_skip_list_and_the_copy_limit_and_prefer_the_least_duplicated() {
        let mut p = Picker::new(10);
        let all = Bitfield::full(10);
        p.peer_joined(&all);
        for _ in 0..10 {
            p.pick(&all).unwrap();
        }
        // the peer has only pieces 3, 7 and 9; we already work on 7 ourselves
        let mut peer = Bitfield::new(10);
        [3, 7, 9].iter().for_each(|&i| peer.set(i));
        let first = p.endgame_pick(&peer, |i| i == 7, 3).unwrap();
        assert!([3, 9].contains(&first));
        let second = p.endgame_pick(&peer, |i| i == 7, 3).unwrap();
        assert!([3, 9].contains(&second) && second != first, "the piece nobody else duplicates comes first");
        // now both candidates have 2 holders; the limit is 3 -> one more each, then nothing
        assert!(p.endgame_pick(&peer, |i| i == 7, 3).is_some());
        assert!(p.endgame_pick(&peer, |i| i == 7, 3).is_some());
        assert_eq!(p.endgame_pick(&peer, |i| i == 7, 3), None, "3 holders is the limit");
        assert_eq!((p.holders(3), p.holders(9)), (3, 3));
        // a limit below 2 means no duplication at all
        assert_eq!(p.endgame_pick(&all, |_| false, 1), None);
        assert_eq!(p.endgame_pick(&all, |_| false, 0), None);
        // a peer with none of the pending pieces gets nothing
        assert_eq!(p.endgame_pick(&Bitfield::new(10), |_| false, 3), None);
    }

    #[test]
    fn endgame_works_across_byte_boundaries_and_ignores_padding_bits() {
        // 13 pieces: the second byte has 3 padding bits that must never be returned
        let mut p = Picker::new(13);
        let all = Bitfield::full(13);
        p.peer_joined(&all);
        for _ in 0..13 {
            p.pick(&all).unwrap();
        }
        for i in 0..13 {
            if i != 12 {
                p.complete(i);
            }
        }
        assert_eq!(p.endgame_pick(&all, |_| false, 3), Some(12));
        p.complete(12);
        // and piece 8, the first of the second byte
        let mut q = Picker::new(13);
        q.peer_joined(&all);
        for _ in 0..13 {
            q.pick(&all).unwrap();
        }
        for i in 0..13 {
            if i != 8 {
                q.complete(i);
            }
        }
        assert_eq!(q.endgame_pick(&all, |_| false, 3), Some(8));
    }

    #[test]
    fn a_shared_piece_is_only_free_when_its_last_holder_lets_go() {
        let mut p = Picker::new(2);
        let all = Bitfield::full(2);
        p.peer_joined(&all);
        let a = p.pick(&all).unwrap();
        let b = p.pick(&all).unwrap();
        assert_ne!(a, b);
        assert_eq!(p.endgame_pick(&all, |i| i == b, 3), Some(a));
        assert_eq!(p.holders(a), 2);
        assert!(!p.release(a), "one holder left: the piece stays pending and its buffer must stay");
        assert_eq!(p.holders(a), 1);
        assert!(p.all_requested(), "still requested");
        assert!(p.release(a), "the last holder frees it");
        assert!(!p.all_requested());
        assert_eq!(p.pick(&all), Some(a), "and it can be picked normally again");
        // releasing what is not pending, finished or unknown does nothing
        assert!(!p.release(a + 100));
        p.complete(b);
        assert!(!p.release(b));
        assert_eq!(p.holders(b), 0);
    }

    #[test]
    fn endgame_bookkeeping_survives_random_churn() {
        let mut seed = 0xD1B54A32D192ED03u64;
        let mut rnd = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for round in 0..300 {
            let n = 1 + rnd(40);
            let mut p = Picker::new(n);
            let all = Bitfield::full(n);
            p.peer_joined(&all);
            // model: holders per piece (0 = free), done flags
            let mut holders = vec![0usize; n];
            let mut done = vec![false; n];
            for step in 0..400 {
                match rnd(4) {
                    0 => {
                        if let Some(i) = p.pick(&all) {
                            assert!(holders[i] == 0 && !done[i], "round {round} step {step}");
                            holders[i] = 1;
                        } else {
                            assert!(
                                (0..n).all(|i| holders[i] > 0 || done[i]),
                                "round {round}: pick missed a free piece"
                            );
                        }
                    }
                    1 => {
                        let copies = 2 + rnd(3);
                        let model_all_requested = (0..n).any(|i| !done[i]) && (0..n).all(|i| done[i] || holders[i] > 0);
                        assert_eq!(p.all_requested(), model_all_requested, "round {round} step {step}");
                        match p.endgame_pick(&all, |_| false, copies) {
                            Some(i) => {
                                assert!(
                                    model_all_requested && !done[i] && holders[i] > 0 && holders[i] < copies,
                                    "round {round}: bad endgame piece"
                                );
                                let least = (0..n)
                                    .filter(|&j| !done[j] && holders[j] > 0 && holders[j] < copies)
                                    .map(|j| holders[j])
                                    .min()
                                    .unwrap();
                                assert_eq!(holders[i], least, "round {round}: not the least duplicated");
                                holders[i] += 1;
                            }
                            None => assert!(
                                !model_all_requested || (0..n).all(|j| done[j] || holders[j] >= copies),
                                "round {round}: missed a candidate"
                            ),
                        }
                    }
                    2 => {
                        let i = rnd(n);
                        let freed = p.release(i);
                        if holders[i] > 0 && !done[i] {
                            holders[i] -= 1;
                            assert_eq!(freed, holders[i] == 0, "round {round}");
                        } else {
                            assert!(!freed);
                        }
                    }
                    _ => {
                        let i = rnd(n);
                        p.complete(i);
                        done[i] = true;
                        holders[i] = 0;
                    }
                }
                for (i, want) in holders.iter().enumerate() {
                    assert_eq!(p.holders(i), *want, "round {round} step {step}: holders of {i}");
                }
            }
        }
    }

    #[test]
    fn states_tell_have_from_pending_from_missing() {
        let mut p = Picker::new(5);
        let all = Bitfield::full(5);
        p.peer_joined(&all);
        let a = p.pick(&all).unwrap();
        let b = p.pick(&all).unwrap();
        p.complete(b);
        let s = p.states();
        assert_eq!(s.len(), 5);
        assert_eq!(s[a], PieceState::Pending);
        assert_eq!(s[b], PieceState::Have);
        assert_eq!(s.iter().filter(|x| **x == PieceState::Missing).count(), 3);
    }

    #[test]
    fn availability_counts_distributed_copies() {
        let mut p = Picker::new(4);
        assert_eq!(p.swarm_availability().copies, 0.0);
        assert_eq!(p.swarm_availability().unavailable, 4);
        // peer A has everything, peer B has pieces 0 and 1 only
        p.peer_joined(&Bitfield::full(4));
        let mut b = Bitfield::new(4);
        b.set(0);
        b.set(1);
        p.peer_joined(&b);
        let a = p.swarm_availability();
        assert_eq!((a.min, a.max, a.unavailable), (1, 2, 0));
        assert!((a.mean - 1.5).abs() < 1e-9);
        assert!((a.copies - 1.5).abs() < 1e-9, "one whole copy plus half the pieces a second time: {}", a.copies);
        p.peer_left(&b);
        assert_eq!(p.swarm_availability().copies, 1.0);
        assert_eq!(Picker::new(0).swarm_availability(), Availability::default());
    }

    #[test]
    fn sequential_picks_in_order_high_priority_first() {
        let all = Bitfield::full(8);
        let mut p = Picker::new(8);
        p.peer_joined(&all);
        p.set_sequential(true);
        p.set_priority(1, Priority::Skip);
        p.set_priority(5, Priority::High);
        p.set_priority(6, Priority::High);
        let order: Vec<_> = std::iter::from_fn(|| p.pick(&all)).collect();
        assert_eq!(order, [5, 6, 0, 2, 3, 4, 7]);
        // a piece handed back, and one wanted again, are picked up although the scan had passed them
        p.release(2);
        p.set_priority(1, Priority::Normal);
        assert_eq!(p.pick(&all), Some(1));
        assert_eq!(p.pick(&all), Some(2));
    }

    #[test]
    fn high_priority_beats_rarity() {
        let mut p = Picker::new(4);
        p.peer_joined(&bf(4, &[0, 1, 2, 3]));
        p.peer_joined(&bf(4, &[3])); // piece 3 is the most common
        p.set_priority(3, Priority::High);
        assert_eq!(p.pick(&Bitfield::full(4)), Some(3));
    }

    #[test]
    fn skipped_pieces_are_not_wanted_and_do_not_block_completion() {
        let all = Bitfield::full(4);
        let mut p = Picker::new(4);
        p.peer_joined(&all);
        p.set_priority(2, Priority::Skip);
        p.set_priority(3, Priority::Skip);
        assert_eq!(p.states()[2], PieceState::Skipped);
        assert!(!p.wants(&bf(4, &[2, 3])));
        p.pick(&all);
        p.pick(&all);
        assert_eq!(p.pick(&all), None);
        assert!(p.all_requested());
        p.complete(0);
        p.complete(1);
        assert!(p.is_complete());
        p.set_priority(3, Priority::Normal);
        assert!(!p.is_complete() && p.wants(&all) && !p.all_requested());
        assert_eq!(p.pick(&all), Some(3));
    }

    /// Whatever happens in whatever order, the counters agree with a count from scratch.
    #[test]
    fn priority_bookkeeping_survives_random_churn() {
        const N: usize = 40;
        let all = Bitfield::full(N);
        let mut p = Picker::new(N);
        p.peer_joined(&all);
        let mut s = 0x1234_5678u64;
        for step in 0..20_000 {
            let i = (next(&mut s) % N as u64) as usize;
            match next(&mut s) % 8 {
                0 => p.set_priority(i, Priority::Skip),
                1 => p.set_priority(i, Priority::Normal),
                2 => p.set_priority(i, Priority::High),
                3 => {
                    p.release(i);
                }
                4 if step % 7 == 0 => p.complete(i),
                5 => p.set_sequential(i.is_multiple_of(2)),
                6 => p.peer_has(i),
                _ => {
                    if let Some(got) = p.pick(&all) {
                        assert!(p.need.get(got));
                    }
                }
            }
            let need: Vec<usize> = (0..N).filter(|&i| !p.have.get(i) && p.prio[i] != Priority::Skip).collect();
            assert_eq!(p.need.iter_ones().collect::<Vec<_>>(), need);
            assert_eq!(p.missing, need.len());
            assert_eq!(p.npending, need.iter().filter(|&&i| p.pending.get(i)).count());
            let active: usize = p.buckets.iter().flatten().map(Vec::len).sum();
            assert_eq!(active, need.iter().filter(|&&i| !p.pending.get(i)).count());
            assert_eq!(p.nhigh, p.buckets[0].iter().map(Vec::len).sum::<usize>());
        }
    }

    #[test]
    fn a_half_received_piece_is_picked_before_anything_new() {
        let mut p = Picker::new(16);
        let all = Bitfield::full(16);
        p.peer_joined(&all);
        let (first, second) = (p.pick(&all).unwrap(), p.pick(&all).unwrap());
        assert!(!p.is_mixed(first));
        for i in [second, first] {
            assert!(p.release(i));
            assert!(p.keep_partial(i));
        }
        let fresh = p.pick_fresh(&all).unwrap();
        assert!(fresh != first && fresh != second, "a quiet peer leaves them alone");
        assert_eq!(p.pick(&all), Some(second), "the longest waiting first");
        assert_eq!(p.pick(&all), Some(first));
        // when there is nothing else, a quiet peer gets one too
        assert!(p.release(first) && p.keep_partial(first));
        while p.pick_fresh(&all) != Some(first) {}
    }

    #[test]
    fn only_a_piece_that_two_connections_fetched_counts_as_mixed() {
        let mut p = Picker::new(4);
        p.mark_source(1, 7);
        p.mark_source(1, 7);
        assert!(!p.is_mixed(1), "one connection, however often it comes back to it");
        p.mark_source(1, 8);
        p.mark_source(1, 8);
        assert!(p.is_mixed(1));
        p.forget_data(1);
        p.mark_source(1, 8);
        assert!(!p.is_mixed(1), "with its data gone it starts over");
    }

    #[test]
    fn half_received_pieces_are_given_up_oldest_first_and_when_unwanted() {
        let mut p = Picker::new(8);
        let all = Bitfield::full(8);
        p.peer_joined(&all);
        let got: Vec<usize> = (0..3).map(|_| p.pick(&all).unwrap()).collect();
        for &i in &got {
            assert!(p.release(i) && p.keep_partial(i));
        }
        assert_eq!(p.trim_partial(2), Some(got[0]));
        assert_eq!(p.trim_partial(2), None);
        p.set_priority(got[1], Priority::Skip);
        assert!(!p.keep_partial(got[1]), "not wanted any more: its blocks can go");
    }

    #[test]
    fn picks_rarest_first() {
        let mut p = Picker::new(16);
        let a = bf(16, &[0, 1, 2, 3]);
        let b = bf(16, &[0, 1, 2]);
        let c = bf(16, &[0, 1]);
        for x in [&a, &b, &c] {
            p.peer_joined(x);
        }
        // availability: 0,1 -> 3 ; 2 -> 2 ; 3 -> 1
        assert_eq!(p.pick(&a), Some(3));
        assert_eq!(p.pick(&a), Some(2));
        let mut tie = [p.pick(&a).unwrap(), p.pick(&a).unwrap()];
        tie.sort();
        assert_eq!(tie, [0, 1]);
        assert_eq!(p.pick(&a), None, "everything pending");
        p.release(2);
        assert_eq!(p.pick(&a), Some(2));
    }

    #[test]
    fn respects_peer_and_have() {
        let mut p = Picker::new(8);
        let peer = bf(8, &[2, 5]);
        p.peer_joined(&peer);
        p.complete(2);
        assert_eq!(p.pick(&peer), Some(5));
        assert_eq!(p.pick(&peer), None);
        assert_eq!(p.pick(&bf(8, &[0])), Some(0));
    }

    #[test]
    fn completion_and_churn() {
        let mut p = Picker::new(3);
        let peer = Bitfield::full(3);
        p.peer_joined(&peer);
        assert_eq!(p.availability(1), 1);
        p.peer_left(&peer);
        p.peer_left(&peer); // never underflows
        assert_eq!(p.availability(1), 0);
        for i in 0..3 {
            p.complete(i);
            p.complete(i); // idempotent
        }
        assert!(p.is_complete());
        assert_eq!(p.pick(&peer), None);
    }

    #[test]
    fn non_multiple_of_eight() {
        let mut p = Picker::new(13);
        let peer = Bitfield::full(13);
        p.peer_joined(&peer);
        let mut got: Vec<_> = core::iter::from_fn(|| p.pick(&peer)).collect();
        got.sort();
        assert_eq!(got, (0..13).collect::<Vec<_>>());
    }

    /// Random operation sequences, checked against a brute-force model.
    #[test]
    fn matches_reference_model() {
        let mut seed = 0x9E3779B97F4A7C15u64;
        let mut rnd = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for round in 0..200 {
            let n = 1 + rnd(70);
            let mut p = Picker::new(n);
            let mut avail = vec![0u32; n];
            let mut have = vec![false; n];
            let mut pend = vec![false; n];
            let mut peers: Vec<Bitfield> = Vec::new();
            for _ in 0..300 {
                match rnd(6) {
                    0 => {
                        let mut b = Bitfield::new(n);
                        (0..n).filter(|_| rnd(3) == 0).for_each(|i| b.set(i));
                        p.peer_joined(&b);
                        b.iter_ones().for_each(|i| avail[i] += 1);
                        peers.push(b);
                    }
                    1 if !peers.is_empty() => {
                        let b = peers.swap_remove(rnd(peers.len()));
                        p.peer_left(&b);
                        b.iter_ones().for_each(|i| avail[i] -= 1);
                    }
                    2 if !peers.is_empty() => {
                        let peer = peers[rnd(peers.len())].clone();
                        let want = (0..n).filter(|&i| peer.get(i) && !have[i] && !pend[i]).map(|i| avail[i]).min();
                        match p.pick(&peer) {
                            Some(i) => {
                                assert!(peer.get(i) && !have[i] && !pend[i], "round {round}: bad piece {i}");
                                assert_eq!(Some(avail[i]), want, "round {round}: not rarest");
                                pend[i] = true;
                            }
                            None => assert_eq!(want, None, "round {round}: missed a candidate"),
                        }
                    }
                    3 => {
                        let i = rnd(n);
                        if pend[i] {
                            p.release(i);
                            pend[i] = false;
                        }
                    }
                    4 => {
                        let i = rnd(n);
                        p.complete(i);
                        have[i] = true;
                        pend[i] = false;
                    }
                    _ => {
                        let i = rnd(n);
                        p.peer_has(i);
                        avail[i] += 1; // model a Have from some peer we track loosely
                                       // keep peers consistent: attribute it to a synthetic peer
                        let mut b = Bitfield::new(n);
                        b.set(i);
                        peers.push(b);
                    }
                }
                assert_eq!(p.is_complete(), have.iter().all(|&h| h));
            }
        }
    }
}
