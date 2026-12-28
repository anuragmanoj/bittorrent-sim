//! Packed 64-bit word bitfield, neighbor piece availability tracker, Rarest-First, and Endgame.

use std::collections::{BTreeMap, BTreeSet};

use crate::prng::Xorshift64Star;

/// Maximum piece count allowed by fallible [`Bitfield::try_new`] and [`Bitfield::try_full`] (`16,777,216` bits / 2 MiB).
pub const MAX_BITFIELD_PIECES: usize = 16_777_216;

/// Compact bitset storing piece ownership in 64-bit words.
///
/// Unused trailing bits in the final word are strictly masked to `0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitfield {
    words: Vec<u64>,
    len: usize,
}

impl Bitfield {
    /// Creates an empty bitfield for `piece_count` pieces.
    #[must_use]
    pub fn new(piece_count: usize) -> Self {
        Self {
            words: vec![0u64; piece_count.div_ceil(64)],
            len: piece_count,
        }
    }

    /// Creates a completed bitfield with all `piece_count` bits set to `1`.
    #[must_use]
    pub fn full(piece_count: usize) -> Self {
        let mut words = vec![u64::MAX; piece_count.div_ceil(64)];
        if let Some(last) = words.last_mut() {
            *last &= last_word_mask(piece_count);
        }
        Self {
            words,
            len: piece_count,
        }
    }

    /// Fallibly creates an empty bitfield for `piece_count <= MAX_BITFIELD_PIECES`.
    pub fn try_new(piece_count: usize) -> Result<Self, &'static str> {
        if piece_count > MAX_BITFIELD_PIECES {
            return Err("bitfield piece_count exceeds MAX_BITFIELD_PIECES");
        }
        let word_count = piece_count.div_ceil(64);
        let mut words = Vec::new();
        words
            .try_reserve_exact(word_count)
            .map_err(|_| "cannot allocate bitfield words")?;
        words.resize(word_count, 0u64);
        Ok(Self {
            words,
            len: piece_count,
        })
    }

    /// Fallibly creates a completed bitfield for `piece_count <= MAX_BITFIELD_PIECES`.
    pub fn try_full(piece_count: usize) -> Result<Self, &'static str> {
        if piece_count > MAX_BITFIELD_PIECES {
            return Err("bitfield piece_count exceeds MAX_BITFIELD_PIECES");
        }
        let word_count = piece_count.div_ceil(64);
        let mut words = Vec::new();
        words
            .try_reserve_exact(word_count)
            .map_err(|_| "cannot allocate bitfield words")?;
        words.resize(word_count, u64::MAX);
        if let Some(last) = words.last_mut() {
            *last &= last_word_mask(piece_count);
        }
        Ok(Self {
            words,
            len: piece_count,
        })
    }

    /// Constructs a bitfield from packed words, validating bounds, word count, and masking trailing bits.
    pub fn from_words(mut words: Vec<u64>, len: usize) -> Result<Self, &'static str> {
        if len > MAX_BITFIELD_PIECES {
            return Err("bitfield piece_count exceeds MAX_BITFIELD_PIECES");
        }
        if words.len() != len.div_ceil(64) {
            return Err("bitfield word count does not match piece length");
        }
        if let Some(last) = words.last_mut() {
            *last &= last_word_mask(len);
        }
        Ok(Self { words, len })
    }

    /// Total number of pieces represented by this bitfield.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if `piece_count == 0`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the underlying packed 64-bit words.
    #[must_use]
    pub fn words(&self) -> &[u64] {
        &self.words
    }

    /// Returns `true` if piece `idx` is present, or `false` if unset or out of bounds.
    #[must_use]
    pub fn get(&self, idx: usize) -> bool {
        if idx >= self.len {
            return false;
        }
        let word = idx / 64;
        let bit = idx % 64;
        (self.words[word] & (1u64 << bit)) != 0
    }

    /// Marks piece `idx` as present. Returns `true` iff the bit transitioned from `0` to `1`.
    pub fn set(&mut self, idx: usize) -> bool {
        if idx >= self.len {
            return false;
        }
        let word = idx / 64;
        let mask = 1u64 << (idx % 64);
        let was_set = (self.words[word] & mask) != 0;
        self.words[word] |= mask;
        !was_set
    }

    /// Clears piece `idx`. Returns `true` iff the bit transitioned from `1` to `0`.
    pub fn clear(&mut self, idx: usize) -> bool {
        if idx >= self.len {
            return false;
        }
        let word = idx / 64;
        let mask = 1u64 << (idx % 64);
        let was_set = (self.words[word] & mask) != 0;
        self.words[word] &= !mask;
        was_set
    }

    /// Returns the number of set bits (verified pieces).
    #[must_use]
    pub fn count(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }

    /// Returns `true` if every piece in `0..self.len` is present.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.count() == self.len
    }

    /// Returns `true` if `donor` holds at least one piece that `self` is missing.
    #[must_use]
    pub fn has_interesting(&self, donor: &Bitfield) -> bool {
        let common = self.len.min(donor.len);
        if common == 0 {
            return false;
        }
        let word_count = common.div_ceil(64);
        let final_mask = last_word_mask(common);
        for w in 0..word_count {
            let mut diff = donor.words[w] & !self.words[w];
            if w + 1 == word_count {
                diff &= final_mask;
            }
            if diff != 0 {
                return true;
            }
        }
        false
    }

    /// Returns ascending piece indices present in `donor` that are missing in `self`.
    #[must_use]
    pub fn missing_from(&self, donor: &Bitfield) -> Vec<usize> {
        let common = self.len.min(donor.len);
        if common == 0 {
            return Vec::new();
        }
        let word_count = common.div_ceil(64);
        let final_mask = last_word_mask(common);
        let mut out = Vec::new();
        for w in 0..word_count {
            let mut diff = donor.words[w] & !self.words[w];
            if w + 1 == word_count {
                diff &= final_mask;
            }
            while diff != 0 {
                let tz = diff.trailing_zeros() as usize;
                out.push(w * 64 + tz);
                diff &= diff - 1;
            }
        }
        out
    }
}

fn last_word_mask(len: usize) -> u64 {
    let rem = len % 64;
    if rem == 0 {
        u64::MAX
    } else {
        (1u64 << rem) - 1
    }
}

/// Tracks neighbor bitfields and exact per-piece swarm availability without double-counting.
#[derive(Debug, Clone)]
pub struct PieceTracker {
    piece_count: usize,
    availability: Vec<u32>,
    neighbor_bits: BTreeMap<u32, Bitfield>,
}

impl PieceTracker {
    /// Creates an empty tracker initialized for all distinct neighbor IDs (excluding `self_id`).
    #[must_use]
    pub fn new(piece_count: usize, neighbors: &[u32], self_id: u32) -> Self {
        let mut neighbor_bits = BTreeMap::new();
        for &nb in neighbors {
            if nb != self_id {
                neighbor_bits.insert(nb, Bitfield::new(piece_count));
            }
        }
        Self {
            piece_count,
            availability: vec![0u32; piece_count],
            neighbor_bits,
        }
    }

    /// Returns the number of tracked pieces.
    #[must_use]
    pub fn piece_count(&self) -> usize {
        self.piece_count
    }

    /// Returns per-piece neighbor availability counts across `0..piece_count`.
    #[must_use]
    pub fn availability(&self) -> &[u32] {
        &self.availability
    }

    /// Returns the availability count for `piece_idx`, or `0` if out of bounds.
    #[must_use]
    pub fn count_for(&self, piece_idx: usize) -> u32 {
        self.availability.get(piece_idx).copied().unwrap_or(0)
    }

    /// Returns `true` if `neighbor` is tracked by this peer.
    #[must_use]
    pub fn has_neighbor(&self, neighbor: u32) -> bool {
        self.neighbor_bits.contains_key(&neighbor)
    }

    /// Returns a read-only reference to `neighbor`'s known bitfield.
    #[must_use]
    pub fn neighbor_bitfield(&self, neighbor: u32) -> Option<&Bitfield> {
        self.neighbor_bits.get(&neighbor)
    }

    /// Iterates tracked neighbor IDs in ascending deterministic order.
    pub fn neighbor_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.neighbor_bits.keys().copied()
    }

    /// Applies a full `Bitfield` announcement from `neighbor`, updating availability idempotently.
    pub fn on_bitfield(&mut self, neighbor: u32, bf: Bitfield) -> bool {
        if bf.len() != self.piece_count {
            return false;
        }
        let Some(old) = self.neighbor_bits.get_mut(&neighbor) else {
            return false;
        };

        let word_count = self.piece_count.div_ceil(64);
        let final_mask = last_word_mask(self.piece_count);
        for w in 0..word_count {
            let old_w = old.words()[w];
            let new_w = bf.words()[w];
            let mask = if w + 1 == word_count {
                final_mask
            } else {
                u64::MAX
            };
            let mut added = (new_w & !old_w) & mask;
            while added != 0 {
                let idx = w * 64 + added.trailing_zeros() as usize;
                self.availability[idx] = self.availability[idx].saturating_add(1);
                added &= added - 1;
            }
            let mut removed = (old_w & !new_w) & mask;
            while removed != 0 {
                let idx = w * 64 + removed.trailing_zeros() as usize;
                self.availability[idx] = self.availability[idx].saturating_sub(1);
                removed &= removed - 1;
            }
        }
        *old = bf;
        true
    }

    /// Applies an incremental `Have` announcement from `neighbor`, updating availability idempotently.
    pub fn on_have(&mut self, neighbor: u32, piece_idx: usize) -> bool {
        if piece_idx >= self.piece_count {
            return false;
        }
        let Some(nb_bf) = self.neighbor_bits.get_mut(&neighbor) else {
            return false;
        };
        if nb_bf.set(piece_idx) {
            self.availability[piece_idx] = self.availability[piece_idx].saturating_add(1);
        }
        true
    }

    /// Selects the rarest missing piece available from `neighbor` that is not yet in flight,
    /// breaking rarity ties uniformly with `rng`.
    pub fn select_rarest_for_neighbor(
        &self,
        local: &Bitfield,
        neighbor: u32,
        in_flight: &BTreeMap<u32, BTreeSet<u32>>,
        rng: &mut Xorshift64Star,
    ) -> Option<u32> {
        if local.is_complete() || local.len() != self.piece_count {
            return None;
        }
        let nb_bf = self.neighbor_bits.get(&neighbor)?;
        let mut min_avail = u32::MAX;
        let mut tied = Vec::new();

        for idx in local.missing_from(nb_bf) {
            let Ok(piece) = u32::try_from(idx) else {
                continue;
            };
            if in_flight.get(&piece).is_some_and(|peers| !peers.is_empty()) {
                continue;
            }
            let avail = self.availability[idx];
            if avail < min_avail {
                min_avail = avail;
                tied.clear();
                tied.push(piece);
            } else if avail == min_avail {
                tied.push(piece);
            }
        }

        match tied.len() {
            0 => None,
            1 => Some(tied[0]),
            n => rng.choose_index(n).map(|i| tied[i]),
        }
    }

    /// Returns `true` when remaining unverified pieces are `<=` distinct missing in-flight pieces
    /// (all remaining pieces are currently requested), triggering Endgame mode.
    #[must_use]
    pub fn should_enter_endgame(
        local: &Bitfield,
        in_flight: &BTreeMap<u32, BTreeSet<u32>>,
    ) -> bool {
        let remaining = local.len().saturating_sub(local.count());
        if remaining == 0 {
            return false;
        }
        let in_flight_missing = in_flight
            .iter()
            .filter(|(&piece, peers)| {
                !peers.is_empty()
                    && usize::try_from(piece).is_ok_and(|idx| idx < local.len() && !local.get(idx))
            })
            .count();
        remaining <= in_flight_missing
    }

    /// Returns ascending missing pieces held by `neighbor` not yet requested from `neighbor`.
    #[must_use]
    pub fn endgame_candidates_for_neighbor(
        &self,
        local: &Bitfield,
        neighbor: u32,
        in_flight: &BTreeMap<u32, BTreeSet<u32>>,
    ) -> Vec<u32> {
        if local.is_complete() || local.len() != self.piece_count {
            return Vec::new();
        }
        let Some(nb_bf) = self.neighbor_bits.get(&neighbor) else {
            return Vec::new();
        };
        local
            .missing_from(nb_bf)
            .into_iter()
            .filter_map(|idx| u32::try_from(idx).ok())
            .filter(|piece| !in_flight.get(piece).is_some_and(|s| s.contains(&neighbor)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_masks_trailing_bits() {
        let bf = Bitfield::full(65);
        assert_eq!(bf.words().len(), 2);
        assert_eq!(bf.count(), 65);
        assert!(bf.is_complete());
        assert!(bf.get(64));
        assert!(!bf.get(65));
        assert_eq!(bf.words()[1], 1);
    }

    #[test]
    fn missing_from_returns_ascending_needed_indices() {
        let mut local = Bitfield::new(130);
        let mut donor = Bitfield::new(130);
        for idx in [0, 3, 63, 64, 129] {
            donor.set(idx);
        }
        local.set(3);
        local.set(64);
        assert!(local.has_interesting(&donor));
        assert_eq!(local.missing_from(&donor), vec![0, 63, 129]);
    }
}
