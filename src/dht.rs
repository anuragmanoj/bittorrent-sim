//! Clean-room 160-bit XOR Kademlia DHT routing table and iterative `FIND_NODE` lookup.

use crate::peer::derive_node_id;

/// Byte length of a 160-bit Kademlia node identifier.
pub const ID_BYTES: usize = 20;

/// Bit width of a 160-bit Kademlia node identifier.
pub const ID_BITS: usize = 160;

/// Default Kademlia k-bucket replication factor.
pub const DEFAULT_K: usize = 8;

/// Default Kademlia iterative lookup concurrency parameter.
pub const DEFAULT_ALPHA: usize = 3;

/// 160-bit Kademlia node identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub [u8; ID_BYTES]);

impl NodeId {
    /// Creates a `NodeId` from raw big-endian bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; ID_BYTES]) -> Self {
        Self(bytes)
    }

    /// Derives a deterministic 160-bit node ID from `(seed, index)`.
    #[must_use]
    pub fn from_seed_index(seed: u64, index: u32) -> Self {
        Self(derive_node_id(seed, index))
    }

    /// Returns the raw 20-byte identifier.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; ID_BYTES] {
        &self.0
    }

    /// Computes exact 160-bit XOR distance `self XOR other`.
    #[must_use]
    pub fn xor_distance(&self, other: &Self) -> [u8; ID_BYTES] {
        let mut out = [0u8; ID_BYTES];
        for i in 0..ID_BYTES {
            out[i] = self.0[i] ^ other.0[i];
        }
        out
    }

    /// Returns k-bucket index `159 - leading_zeros(self XOR other)`, or `None` when `self == other`.
    #[must_use]
    pub fn bucket_index(&self, other: &Self) -> Option<usize> {
        let lz = leading_zeros(&self.xor_distance(other));
        if lz >= ID_BITS as u32 {
            None
        } else {
            Some((ID_BITS - 1) - lz as usize)
        }
    }

    /// Formats this 160-bit node ID as a 40-character lowercase hex string.
    #[must_use]
    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(ID_BYTES * 2);
        for &b in &self.0 {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    }
}

/// Counts big-endian leading zero bits in a 160-bit XOR distance (`0..=160`).
#[must_use]
pub fn leading_zeros(distance: &[u8; ID_BYTES]) -> u32 {
    for (idx, &byte) in distance.iter().enumerate() {
        if byte != 0 {
            return (idx as u32) * 8 + byte.leading_zeros();
        }
    }
    ID_BITS as u32
}
