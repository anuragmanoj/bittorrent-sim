//! Peer wire protocol messages, state tracking, and Tit-for-Tat choking mechanics.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::piece::Bitfield;
use crate::sha256::Hasher;
use crate::sim::{LinkState, PeerId, TorrentMeta};

/// Wire messages exchanged between peers in the discrete-event simulation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Bitfield(Bitfield),
    Have { piece: u32 },
    Interested,
    NotInterested,
    Choke,
    Unchoke,
    Request { piece: u32 },
    Piece { index: u32, data: Vec<u8> },
    Cancel { piece: u32 },
}

/// Directed message queued for network delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outbound {
    pub to: PeerId,
    pub msg: Message,
}

/// Derives a deterministic 160-bit peer/DHT node ID from `(seed, peer_id)`.
#[must_use]
pub fn derive_node_id(seed: u64, peer_id: PeerId) -> [u8; 20] {
    let mut h = Hasher::new();
    h.update(b"bittorrent-sim-node-id");
    h.update(&seed.to_le_bytes());
    h.update(&peer_id.to_le_bytes());
    let digest = h.finalize();
    let mut id = [0u8; 20];
    id.copy_from_slice(&digest[..20]);
    id
}

/// Full BitTorrent peer state including bitfield, choking state, pipelines, and link stats.
#[derive(Debug, Clone)]
pub struct Peer {
    pub id: PeerId,
    pub node_id: [u8; 20],
    pub bitfield: Bitfield,
    pieces: Vec<Option<Vec<u8>>>,
    pub neighbor_bits: BTreeMap<PeerId, Bitfield>,
    pub choked_by: BTreeSet<PeerId>,
    pub am_interested_in: BTreeSet<PeerId>,
    pub interested_peers: BTreeSet<PeerId>,
    pub unchoked_peers: BTreeSet<PeerId>,
    pub opt_unchoke: Option<PeerId>,
    pub in_flight: BTreeMap<u32, BTreeSet<PeerId>>,
    pub peer_in_flight: BTreeMap<PeerId, BTreeSet<u32>>,
    pub rx_bytes_window: BTreeMap<PeerId, u64>,
    pub tx_bytes_window: BTreeMap<PeerId, u64>,
    pub upload_queue: VecDeque<(PeerId, u32)>,
    upload_queued_set: BTreeSet<(PeerId, u32)>,
    pub link: LinkState,
    pub upload_busy: bool,
    pub completed_at_ms: Option<u64>,
    pub rx_bytes_total: u64,
    pub tx_bytes_total: u64,
    pub pieces_verified: u64,
    pub pieces_rejected: u64,
    pub cancels_sent: u64,
    pub cancels_received: u64,
    pub duplicate_pieces_ignored: u64,
    pub unchoke_rounds: u64,
    pub opt_unchoke_rounds: u64,
}

impl Peer {
    /// Creates an initial seeder holding all verified pieces from `meta`.
    #[must_use]
    pub fn new_seeder(id: PeerId, seed: u64, meta: &TorrentMeta, neighbors: &[PeerId]) -> Self {
        let mut peer = Self::new_base(id, seed, meta.piece_count, neighbors);
        peer.bitfield = Bitfield::full(meta.piece_count);
        peer.pieces = (0..meta.piece_count)
            .map(|i| meta.piece_bytes(i).map(ToOwned::to_owned))
            .collect();
        peer.completed_at_ms = Some(0);
        peer
    }

    /// Creates a leecher starting with an empty bitfield.
    #[must_use]
    pub fn new_leecher(id: PeerId, seed: u64, piece_count: usize, neighbors: &[PeerId]) -> Self {
        Self::new_base(id, seed, piece_count, neighbors)
    }

    fn new_base(id: PeerId, seed: u64, piece_count: usize, neighbors: &[PeerId]) -> Self {
        let mut neighbor_bits = BTreeMap::new();
        let mut choked_by = BTreeSet::new();
        for &nb in neighbors {
            if nb != id {
                neighbor_bits.insert(nb, Bitfield::new(piece_count));
                choked_by.insert(nb);
            }
        }
        Self {
            id,
            node_id: derive_node_id(seed, id),
            bitfield: Bitfield::new(piece_count),
            pieces: vec![None; piece_count],
            neighbor_bits,
            choked_by,
            am_interested_in: BTreeSet::new(),
            interested_peers: BTreeSet::new(),
            unchoked_peers: BTreeSet::new(),
            opt_unchoke: None,
            in_flight: BTreeMap::new(),
            peer_in_flight: BTreeMap::new(),
            rx_bytes_window: BTreeMap::new(),
            tx_bytes_window: BTreeMap::new(),
            upload_queue: VecDeque::new(),
            upload_queued_set: BTreeSet::new(),
            link: LinkState::default(),
            upload_busy: false,
            completed_at_ms: None,
            rx_bytes_total: 0,
            tx_bytes_total: 0,
            pieces_verified: 0,
            pieces_rejected: 0,
            cancels_sent: 0,
            cancels_received: 0,
            duplicate_pieces_ignored: 0,
            unchoke_rounds: 0,
            opt_unchoke_rounds: 0,
        }
    }

    /// Returns `true` if `peer` is currently permitted to request pieces (regular or optimistic).
    #[must_use]
    pub fn is_peer_unchoked(&self, peer: PeerId) -> bool {
        self.unchoked_peers.contains(&peer) || self.opt_unchoke == Some(peer)
    }

    /// Returns verified bytes for `piece_idx`, if held by this peer.
    #[must_use]
    pub fn piece_bytes(&self, piece_idx: usize) -> Option<&[u8]> {
        self.pieces.get(piece_idx).and_then(|opt| opt.as_deref())
    }

    /// Returns `true` when this peer has verified every piece.
    #[must_use]
    pub fn is_seeder(&self) -> bool {
        self.bitfield.is_complete()
    }

    fn purge_upload_queue_for(&mut self, peer: PeerId) {
        self.upload_queue.retain(|&(target, piece)| {
            if target == peer {
                self.upload_queued_set.remove(&(target, piece));
                false
            } else {
                true
            }
        });
    }

    fn window_score(&self, peer: PeerId) -> u64 {
        if self.is_seeder() {
            self.tx_bytes_window.get(&peer).copied().unwrap_or(0)
        } else {
            self.rx_bytes_window.get(&peer).copied().unwrap_or(0)
        }
    }
}
