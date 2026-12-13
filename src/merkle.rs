//! The SHA-256 merkle trees of BitTorrent v2 (BEP 52): one per file, over 16 KiB blocks, padded to a power of two
//! with zero hashes for the blocks that do not exist.
use crate::sha256::sha256;

pub type Hash = [u8; 32];

/// The block size the leaves cover.
pub const LEAF: usize = 16 * 1024;

fn parent(a: &Hash, b: &Hash) -> Hash {
    let mut both = [0u8; 64];
    both[..32].copy_from_slice(a);
    both[32..].copy_from_slice(b);
    sha256(&both)
}

/// The root of a tree of `height` levels above its leaves, all of whose leaves are zero.
pub fn zero_root(height: u32) -> Hash {
    (0..height).fold([0; 32], |h, _| parent(&h, &h))
}

/// Every level of the tree over `layer`, from the layer itself (padded to `width`, a power of two, with `pad`)
/// up to the root.
pub fn levels(mut layer: Vec<Hash>, width: usize, pad: Hash) -> Vec<Vec<Hash>> {
    debug_assert!(width.is_power_of_two() && layer.len() <= width);
    layer.resize(width, pad);
    let mut all = vec![layer];
    while all[all.len() - 1].len() > 1 {
        let up = all[all.len() - 1].as_chunks::<2>().0.iter().map(|[a, b]| parent(a, b)).collect();
        all.push(up);
    }
    all
}

/// The root over `layer` padded to `width` with `pad`, without keeping the levels between.
pub fn root(mut layer: Vec<Hash>, mut width: usize, mut pad: Hash) -> Hash {
    debug_assert!(width.is_power_of_two() && layer.len() <= width);
    while width > 1 {
        if layer.len() % 2 == 1 {
            layer.push(pad);
        }
        layer = layer.as_chunks::<2>().0.iter().map(|[a, b]| parent(a, b)).collect();
        pad = parent(&pad, &pad);
        width /= 2;
    }
    layer.first().copied().unwrap_or(pad)
}

/// The root over the blocks of `data`, as a tree of `leaves` leaves.
pub fn data_root(data: &[u8], leaves: usize) -> Hash {
    root(data.chunks(LEAF).map(sha256).collect(), leaves, [0; 32])
}

/// The piece layer of one file with every level above it, kept to answer hash requests.
pub struct Tree {
    levels: Vec<Vec<Hash>>,
    /// Level of `levels[0]` above the blocks.
    base: u32,
}

/// Most hashes one request may ask for.
pub const MAX_REQUEST: u32 = 512;

impl Tree {
    pub fn new(layer: Vec<Hash>, piece_length: u64) -> Self {
        let base = (piece_length / LEAF as u64).trailing_zeros();
        let width = layer.len().next_power_of_two();
        Tree { levels: levels(layer, width, zero_root(base)), base }
    }
    pub fn root(&self) -> Hash {
        self.levels[self.levels.len() - 1][0]
    }

    /// The reply to a request for `length` hashes from `index` of the piece layer: those, then the uncle hashes
    /// that lead towards the root. `None` for anything else, lower layers included: they were never kept.
    pub fn answer(&self, base_layer: u32, index: u32, length: u32, proof_layers: u32) -> Option<Vec<u8>> {
        let fits = base_layer == self.base
            && (2..=MAX_REQUEST).contains(&length)
            && length.is_power_of_two()
            && index.is_multiple_of(length)
            && u64::from(index) + u64::from(length) <= self.levels[0].len() as u64;
        if !fits {
            return None;
        }
        let (index, length) = (index as usize, length as usize);
        let mut out = self.levels[0][index..index + length].concat();
        // the requested hashes make up the levels below this one; the root has no sibling
        let first = length.trailing_zeros() as usize;
        let last = (proof_layers as usize).saturating_add(1).min(self.levels.len() - 1);
        for height in first..last {
            out.extend_from_slice(&self.levels[height][(index >> height) ^ 1]);
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_is_the_same_whether_spelled_out_or_not() {
        let data = vec![3u8; LEAF * 3 + 5];
        let mut leaves: Vec<Hash> = data.chunks(LEAF).map(sha256).collect();
        let short = data_root(&data, 8);
        leaves.resize(8, [0; 32]);
        assert_eq!(levels(leaves, 8, [0; 32])[3][0], short);
        assert_eq!(root(vec![], 4, [0; 32]), zero_root(2));
        assert_eq!(data_root(&data[..100], 1), sha256(&data[..100]));
    }

    #[test]
    fn a_reply_leads_from_its_hashes_to_the_root() {
        let layer: Vec<Hash> = (0..11u8).map(|i| [i; 32]).collect();
        let tree = Tree::new(layer.clone(), 4 * LEAF as u64);
        // hashes 4..8 of a tree 16 wide: two levels of them, so uncles at heights 2 and 3
        let reply = tree.answer(2, 4, 4, 10).unwrap();
        let hashes: Vec<Hash> = reply.as_chunks::<32>().0.to_vec();
        assert_eq!(hashes.len(), 4 + 2);
        assert_eq!(&hashes[..4], &layer[4..8]);
        let mut node = root(hashes[..4].to_vec(), 4, [0; 32]);
        node = parent(&hashes[4], &node); // we are the right child at height 2
        node = parent(&node, &hashes[5]);
        assert_eq!(node, tree.root());
        assert_eq!(tree.answer(2, 4, 4, 1).unwrap().len(), 4 * 32, "no uncle below log2(length)");
        for bad in [(0, 0, 4), (2, 2, 4), (2, 0, 3), (2, 16, 2), (2, 0, 32), (2, 0, 1)] {
            assert!(tree.answer(bad.0, bad.1, bad.2, 0).is_none(), "{bad:?}");
        }
    }
}
