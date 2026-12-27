//! Clean-room 160-bit XOR Kademlia DHT routing table and iterative `FIND_NODE` lookup.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::peer::derive_node_id;

/// Byte length of a 160-bit Kademlia node identifier.
pub const ID_BYTES: usize = 20;

/// Bit width of a 160-bit Kademlia node identifier.
pub const ID_BITS: usize = 160;

/// Default Kademlia k-bucket replication factor.
pub const DEFAULT_K: usize = 8;

/// Default Kademlia iterative lookup concurrency parameter.
pub const DEFAULT_ALPHA: usize = 3;

/// Maximum allowed k-bucket size to keep routing tables bounded.
pub const MAX_BUCKET_K: usize = 4096;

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
        for (slot, (&a, &b)) in out.iter_mut().zip(self.0.iter().zip(other.0.iter())) {
            *slot = a ^ b;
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

/// Outcome of inserting a contact into a [`KBucket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketInsertResult {
    /// Contact was added to a non-full bucket.
    Inserted,
    /// Existing contact was refreshed to the most-recently-seen tail.
    Updated,
    /// Bucket was full; least-recently-seen contact was evicted and replaced.
    Evicted(NodeId),
}

/// Fixed-capacity Kademlia k-bucket maintaining contacts in LRU order (front = oldest, back = newest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KBucket {
    capacity: usize,
    entries: VecDeque<NodeId>,
}

impl KBucket {
    /// Creates an empty k-bucket with capacity `1 <= k <= MAX_BUCKET_K`.
    pub fn new(k: usize) -> Result<Self, &'static str> {
        if k == 0 || k > MAX_BUCKET_K {
            return Err("k-bucket capacity must be between 1 and MAX_BUCKET_K");
        }
        Ok(Self {
            capacity: k,
            entries: VecDeque::new(),
        })
    }

    /// Maximum number of contacts retained in this bucket.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Current number of contacts stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no contacts are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns `true` if `id` is present in this bucket.
    #[must_use]
    pub fn contains(&self, id: &NodeId) -> bool {
        self.entries.contains(id)
    }

    /// Read-only view of stored contacts ordered from least-recently to most-recently seen.
    #[must_use]
    pub fn entries(&self) -> &VecDeque<NodeId> {
        &self.entries
    }

    /// Inserts or refreshes `id`, evicting the least-recently-seen head when full.
    pub fn insert(&mut self, id: NodeId) -> BucketInsertResult {
        if let Some(pos) = self.entries.iter().position(|existing| *existing == id) {
            self.entries.remove(pos);
            self.entries.push_back(id);
            return BucketInsertResult::Updated;
        }
        if self.entries.len() < self.capacity {
            self.entries.push_back(id);
            return BucketInsertResult::Inserted;
        }
        let evicted = self
            .entries
            .pop_front()
            .expect("capacity >= 1 guarantees non-empty full bucket");
        self.entries.push_back(id);
        BucketInsertResult::Evicted(evicted)
    }

    /// Removes `id` from this bucket, returning `true` if it was present.
    pub fn remove(&mut self, id: &NodeId) -> bool {
        if let Some(pos) = self.entries.iter().position(|existing| existing == id) {
            self.entries.remove(pos);
            true
        } else {
            false
        }
    }
}

/// 160-bucket Kademlia routing table rooted at `self_id`.
#[derive(Debug, Clone)]
pub struct RoutingTable {
    self_id: NodeId,
    k: usize,
    buckets: Vec<KBucket>,
}

impl RoutingTable {
    /// Creates an empty 160-bucket routing table for `self_id` with `1 <= k <= MAX_BUCKET_K`.
    pub fn new(self_id: NodeId, k: usize) -> Result<Self, &'static str> {
        if k == 0 || k > MAX_BUCKET_K {
            return Err("routing table bucket size k must be between 1 and MAX_BUCKET_K");
        }
        let mut buckets = Vec::with_capacity(ID_BITS);
        for _ in 0..ID_BITS {
            buckets.push(KBucket::new(k)?);
        }
        Ok(Self {
            self_id,
            k,
            buckets,
        })
    }

    /// Returns the local node ID owning this routing table.
    #[must_use]
    pub fn self_id(&self) -> NodeId {
        self.self_id
    }

    /// Returns the configured k-bucket capacity.
    #[must_use]
    pub fn k(&self) -> usize {
        self.k
    }

    /// Returns total contact count across all 160 k-buckets.
    #[must_use]
    pub fn len(&self) -> usize {
        self.buckets.iter().map(KBucket::len).sum()
    }

    /// Returns `true` if no contacts are stored in any bucket.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns a read-only reference to bucket `idx` (`0..160`).
    #[must_use]
    pub fn bucket(&self, idx: usize) -> Option<&KBucket> {
        self.buckets.get(idx)
    }

    /// Inserts `id` into its XOR-distance k-bucket, ignoring `self_id`.
    pub fn insert(&mut self, id: NodeId) -> Option<BucketInsertResult> {
        let idx = self.self_id.bucket_index(&id)?;
        Some(self.buckets[idx].insert(id))
    }

    /// Removes `id` from its k-bucket, returning `true` if removed.
    pub fn remove(&mut self, id: &NodeId) -> bool {
        let Some(idx) = self.self_id.bucket_index(id) else {
            return false;
        };
        self.buckets[idx].remove(id)
    }

    /// Returns up to `count` contacts sorted by ascending XOR distance to `target`.
    #[must_use]
    pub fn closest_k(&self, target: &NodeId, count: usize) -> Vec<NodeId> {
        if count == 0 {
            return Vec::new();
        }
        let mut scored: Vec<([u8; ID_BYTES], NodeId)> = self
            .buckets
            .iter()
            .flat_map(|bucket| bucket.entries().iter().copied())
            .map(|id| (target.xor_distance(&id), id))
            .collect();
        scored.sort_unstable();
        scored.truncate(count);
        scored.into_iter().map(|(_, id)| id).collect()
    }
}

/// Result of an iterative Kademlia `FIND_NODE` lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupResult {
    pub target: NodeId,
    pub closest: Vec<NodeId>,
    pub hops: usize,
    pub queries: usize,
    pub found_exact: bool,
}

/// Deterministic in-memory Kademlia DHT network supporting iterative `FIND_NODE` routing.
#[derive(Debug, Clone)]
pub struct DhtNetwork {
    k: usize,
    alpha: usize,
    nodes: BTreeMap<NodeId, RoutingTable>,
}

impl DhtNetwork {
    /// Creates an empty DHT network with bucket size `k` and concurrency `alpha`.
    pub fn new(k: usize, alpha: usize) -> Result<Self, &'static str> {
        if k == 0 || k > MAX_BUCKET_K {
            return Err("DHT bucket size k must be between 1 and MAX_BUCKET_K");
        }
        if alpha == 0 || alpha > MAX_BUCKET_K {
            return Err("DHT concurrency alpha must be between 1 and MAX_BUCKET_K");
        }
        Ok(Self {
            k,
            alpha,
            nodes: BTreeMap::new(),
        })
    }

    /// Configured replication factor `k`.
    #[must_use]
    pub fn k(&self) -> usize {
        self.k
    }

    /// Configured lookup concurrency `alpha`.
    #[must_use]
    pub fn alpha(&self) -> usize {
        self.alpha
    }

    /// Number of active nodes currently registered in the network.
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Returns `true` if no nodes are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Returns a read-only reference to `id`'s routing table, if online.
    #[must_use]
    pub fn routing_table(&self, id: &NodeId) -> Option<&RoutingTable> {
        self.nodes.get(id)
    }

    /// Registers a new node ID. Returns `false` if already present (preserving its routing table).
    pub fn add_node(&mut self, id: NodeId) -> bool {
        if self.nodes.contains_key(&id) {
            return false;
        }
        let table = RoutingTable::new(id, self.k).expect("validated k");
        self.nodes.insert(id, table);
        true
    }

    /// Removes `id` from active network nodes, simulating node departure/offline status.
    pub fn remove_node(&mut self, id: &NodeId) -> bool {
        self.nodes.remove(id).is_some()
    }

    /// Inserts `contact` into `from`'s routing table if `from` is online.
    pub fn connect_contact(
        &mut self,
        from: &NodeId,
        contact: NodeId,
    ) -> Option<BucketInsertResult> {
        self.nodes.get_mut(from)?.insert(contact)
    }

    /// Joins `node_id` via `bootstrap_peer`, running discovery before reciprocal bucket insertion
    /// so joining never evicts an existing discovery contact on `bootstrap_peer`.
    pub fn bootstrap_node(&mut self, node_id: NodeId, bootstrap_peer: &NodeId) -> bool {
        if !self.nodes.contains_key(bootstrap_peer) {
            return false;
        }
        if node_id == *bootstrap_peer {
            return true;
        }

        let discovered = self.lookup_with_visited(bootstrap_peer, &node_id).1;
        self.add_node(node_id);
        self.connect_contact(&node_id, *bootstrap_peer);
        self.connect_contact(bootstrap_peer, node_id);

        for contact in discovered {
            if contact != node_id {
                self.connect_contact(&node_id, contact);
                self.connect_contact(&contact, node_id);
            }
        }
        true
    }

    /// Performs an iterative `FIND_NODE(target)` starting at `origin` querying up to `alpha`
    /// closest unqueried nodes per hop until the top `k` live candidates converge.
    #[must_use]
    pub fn find_node(&self, origin: &NodeId, target: &NodeId) -> Option<LookupResult> {
        if !self.nodes.contains_key(origin) {
            return None;
        }
        if origin == target {
            return Some(LookupResult {
                target: *target,
                closest: vec![*origin],
                hops: 0,
                queries: 0,
                found_exact: true,
            });
        }
        Some(self.lookup_with_visited(origin, target).0)
    }

    fn lookup_with_visited(&self, origin: &NodeId, target: &NodeId) -> (LookupResult, Vec<NodeId>) {
        let mut shortlist: BTreeSet<([u8; ID_BYTES], NodeId)> = BTreeSet::new();
        let mut queried: BTreeSet<NodeId> = BTreeSet::new();
        let mut dead: BTreeSet<NodeId> = BTreeSet::new();
        let mut seen: BTreeSet<NodeId> = BTreeSet::new();

        queried.insert(*origin);
        seen.insert(*origin);
        shortlist.insert((target.xor_distance(origin), *origin));

        if let Some(table) = self.nodes.get(origin) {
            for contact in table.closest_k(target, table.len()) {
                seen.insert(contact);
                shortlist.insert((target.xor_distance(&contact), contact));
            }
        }

        let mut hops = 0usize;
        let mut queries = 0usize;

        loop {
            let batch: Vec<([u8; ID_BYTES], NodeId)> = shortlist
                .iter()
                .take(self.k)
                .filter(|(_, id)| !queried.contains(id))
                .take(self.alpha)
                .copied()
                .collect();

            if batch.is_empty() {
                break;
            }

            hops += 1;
            for (dist, node) in batch {
                queried.insert(node);
                queries += 1;
                if let Some(table) = self.nodes.get(&node) {
                    for cand in table.closest_k(target, self.k) {
                        if dead.contains(&cand) {
                            continue;
                        }
                        seen.insert(cand);
                        shortlist.insert((target.xor_distance(&cand), cand));
                    }
                } else {
                    dead.insert(node);
                    shortlist.remove(&(dist, node));
                }
            }
        }

        let closest: Vec<NodeId> = shortlist
            .into_iter()
            .filter(|(_, id)| self.nodes.contains_key(id))
            .take(self.k)
            .map(|(_, id)| id)
            .collect();
        let found_exact = closest.first() == Some(target);
        let visited: Vec<NodeId> = seen
            .into_iter()
            .filter(|id| self.nodes.contains_key(id))
            .collect();

        (
            LookupResult {
                target: *target,
                closest,
                hops,
                queries,
                found_exact,
            },
            visited,
        )
    }
}
