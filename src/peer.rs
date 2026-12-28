//! Peer wire protocol messages, state tracking, and Tit-for-Tat choking mechanics.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::piece::{Bitfield, PieceTracker};
use crate::prng::Xorshift64Star;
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
    tracker: PieceTracker,
    pub choked_by: BTreeSet<PeerId>,
    pub am_interested_in: BTreeSet<PeerId>,
    pub interested_peers: BTreeSet<PeerId>,
    pub unchoked_peers: BTreeSet<PeerId>,
    pub opt_unchoke: Option<PeerId>,
    pub in_flight: BTreeMap<u32, BTreeSet<PeerId>>,
    pub peer_in_flight: BTreeMap<PeerId, BTreeSet<u32>>,
    pub rx_bytes_window: BTreeMap<PeerId, u64>,
    pub tx_bytes_window: BTreeMap<PeerId, u64>,
    upload_queue: VecDeque<(PeerId, u32)>,
    upload_queued_set: BTreeSet<(PeerId, u32)>,
    pub link: LinkState,
    pub upload_busy: bool,
    endgame: bool,
    pub endgame_activations: u64,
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
        let tracker = PieceTracker::new(piece_count, neighbors, id);
        let choked_by: BTreeSet<PeerId> = tracker.neighbor_ids().collect();
        Self {
            id,
            node_id: derive_node_id(seed, id),
            bitfield: Bitfield::new(piece_count),
            pieces: vec![None; piece_count],
            tracker,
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
            endgame: false,
            endgame_activations: 0,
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

    /// Returns `true` when this peer is currently in Endgame mode.
    #[must_use]
    pub fn is_endgame(&self) -> bool {
        self.endgame
    }

    /// Returns a read-only view of this peer's neighbor piece availability tracker.
    #[must_use]
    pub fn tracker(&self) -> &PieceTracker {
        &self.tracker
    }

    /// Returns per-piece neighbor availability counts tracked by this peer.
    #[must_use]
    pub fn availability(&self) -> &[u32] {
        self.tracker.availability()
    }

    /// Returns a read-only view of queued `(peer, piece)` upload requests.
    #[must_use]
    pub fn queued_uploads(&self) -> &VecDeque<(PeerId, u32)> {
        &self.upload_queue
    }

    /// Returns the number of queued upload requests.
    #[must_use]
    pub fn upload_queue_len(&self) -> usize {
        self.upload_queue.len()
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

impl Peer {
    /// Records uploaded payload bytes for Tit-for-Tat seeder ranking and telemetry.
    pub fn record_tx_bytes(&mut self, to: PeerId, bytes: u64) {
        let entry = self.tx_bytes_window.entry(to).or_insert(0);
        *entry = entry.saturating_add(bytes);
        self.tx_bytes_total = self.tx_bytes_total.saturating_add(bytes);
    }

    /// Processes an incoming `Bitfield` message from `from`.
    pub fn handle_bitfield(&mut self, from: PeerId, bf: Bitfield) -> Vec<Outbound> {
        if !self.tracker.on_bitfield(from, bf) {
            return Vec::new();
        }
        self.sync_interest_for(from).into_iter().collect()
    }

    /// Processes an incoming `Have` message from `from`.
    pub fn handle_have(&mut self, from: PeerId, piece: u32) -> Vec<Outbound> {
        if !self.tracker.on_have(from, piece as usize) {
            return Vec::new();
        }
        self.sync_interest_for(from).into_iter().collect()
    }

    /// Processes an incoming `Interested` message, granting an immediate slot if capacity allows.
    pub fn handle_interested(&mut self, from: PeerId, unchoke_slots: usize) -> Vec<Outbound> {
        if !self.tracker.has_neighbor(from) {
            return Vec::new();
        }
        self.interested_peers.insert(from);
        if !self.is_peer_unchoked(from) && self.unchoked_peers.len() < unchoke_slots {
            self.unchoked_peers.insert(from);
            return vec![Outbound {
                to: from,
                msg: Message::Unchoke,
            }];
        }
        Vec::new()
    }

    /// Processes an incoming `NotInterested` message, releasing and backfilling any regular slot.
    pub fn handle_not_interested(&mut self, from: PeerId, unchoke_slots: usize) -> Vec<Outbound> {
        self.interested_peers.remove(&from);
        let mut out = Vec::new();

        if self.unchoked_peers.remove(&from) {
            self.purge_upload_queue_for(from);
            out.push(Outbound {
                to: from,
                msg: Message::Choke,
            });
            if self.unchoked_peers.len() < unchoke_slots {
                if let Some(next_peer) = self.best_choked_interested_peer() {
                    self.unchoked_peers.insert(next_peer);
                    out.push(Outbound {
                        to: next_peer,
                        msg: Message::Unchoke,
                    });
                }
            }
        } else if self.opt_unchoke == Some(from) {
            self.opt_unchoke = None;
            self.purge_upload_queue_for(from);
            out.push(Outbound {
                to: from,
                msg: Message::Choke,
            });
        }
        out
    }

    /// Processes an incoming `Choke` message and clears in-flight requests to `from`.
    pub fn handle_choke(&mut self, from: PeerId) {
        if !self.tracker.has_neighbor(from) {
            return;
        }
        self.choked_by.insert(from);
        if let Some(pieces) = self.peer_in_flight.remove(&from) {
            for piece in pieces {
                if let Some(peers) = self.in_flight.get_mut(&piece) {
                    peers.remove(&from);
                    if peers.is_empty() {
                        self.in_flight.remove(&piece);
                    }
                }
            }
        }
    }

    /// Processes an incoming `Unchoke` message from `from`.
    pub fn handle_unchoke(&mut self, from: PeerId) {
        if self.tracker.has_neighbor(from) {
            self.choked_by.remove(&from);
        }
    }

    /// Queues a piece upload request iff `from` is unchoked and this peer owns the piece.
    pub fn handle_request(&mut self, from: PeerId, piece: u32) -> bool {
        let idx = piece as usize;
        if !self.is_peer_unchoked(from) || !self.bitfield.get(idx) {
            return false;
        }
        if self.upload_queued_set.insert((from, piece)) {
            self.upload_queue.push_back((from, piece));
            return true;
        }
        false
    }

    /// Cancels a previously queued upload request from `from`.
    pub fn handle_cancel(&mut self, from: PeerId, piece: u32) {
        if !self.tracker.has_neighbor(from) {
            return;
        }
        self.cancels_received = self.cancels_received.saturating_add(1);
        if self.upload_queued_set.remove(&(from, piece)) {
            self.upload_queue.retain(|&entry| entry != (from, piece));
        }
    }

    /// Pops the next still-valid upload from this peer's FIFO queue.
    pub fn pop_next_valid_upload(&mut self) -> Option<(PeerId, u32, Vec<u8>)> {
        while let Some((to, piece)) = self.upload_queue.pop_front() {
            self.upload_queued_set.remove(&(to, piece));
            if !self.is_peer_unchoked(to) {
                continue;
            }
            if let Some(bytes) = self.piece_bytes(piece as usize) {
                return Some((to, piece, bytes.to_vec()));
            }
        }
        None
    }

    /// Verifies an incoming `Piece` via SHA-256 before updating `bitfield` and `rx_bytes_window`.
    pub fn handle_piece(
        &mut self,
        from: PeerId,
        index: u32,
        data: Vec<u8>,
        meta: &TorrentMeta,
        now_ms: u64,
    ) -> Vec<Outbound> {
        if !self.tracker.has_neighbor(from) {
            self.pieces_rejected = self.pieces_rejected.saturating_add(1);
            return Vec::new();
        }
        self.remove_in_flight(from, index);
        let idx = index as usize;
        if idx >= meta.piece_count || idx >= self.pieces.len() {
            self.pieces_rejected = self.pieces_rejected.saturating_add(1);
            return Vec::new();
        }
        if self.bitfield.get(idx) {
            self.duplicate_pieces_ignored = self.duplicate_pieces_ignored.saturating_add(1);
            return Vec::new();
        }
        if !meta.verify_piece(idx, &data) {
            self.pieces_rejected = self.pieces_rejected.saturating_add(1);
            return Vec::new();
        }

        let len = data.len() as u64;
        self.pieces[idx] = Some(data);
        self.bitfield.set(idx);
        let rx = self.rx_bytes_window.entry(from).or_insert(0);
        *rx = rx.saturating_add(len);
        self.rx_bytes_total = self.rx_bytes_total.saturating_add(len);
        self.pieces_verified = self.pieces_verified.saturating_add(1);

        let mut out = Vec::new();
        if let Some(other_peers) = self.in_flight.remove(&index) {
            for other in other_peers {
                if let Some(set) = self.peer_in_flight.get_mut(&other) {
                    set.remove(&index);
                    if set.is_empty() {
                        self.peer_in_flight.remove(&other);
                    }
                }
                self.cancels_sent = self.cancels_sent.saturating_add(1);
                out.push(Outbound {
                    to: other,
                    msg: Message::Cancel { piece: index },
                });
            }
        }

        for nb in self.tracker.neighbor_ids() {
            out.push(Outbound {
                to: nb,
                msg: Message::Have { piece: index },
            });
        }

        let current_interested: Vec<PeerId> = self.am_interested_in.iter().copied().collect();
        for nb in current_interested {
            if let Some(msg) = self.sync_interest_for(nb) {
                out.push(msg);
            }
        }

        if self.bitfield.is_complete() {
            self.endgame = false;
            if self.completed_at_ms.is_none() {
                self.completed_at_ms = Some(now_ms);
            }
        }
        out
    }

    /// Runs a periodic `T_unchoke` Tit-for-Tat ranking round and resets window byte counters.
    pub fn run_unchoke_round(
        &mut self,
        unchoke_slots: usize,
        rng: &mut Xorshift64Star,
    ) -> Vec<Outbound> {
        self.unchoke_rounds = self.unchoke_rounds.saturating_add(1);
        let prev_allowed = self.allowed_peers();

        let mut ranked: Vec<(Reverse<u64>, u64, PeerId)> = self
            .interested_peers
            .iter()
            .copied()
            .map(|p| (Reverse(self.window_score(p)), rng.next_u64(), p))
            .collect();
        ranked.sort_unstable();

        self.unchoked_peers = ranked
            .into_iter()
            .take(unchoke_slots)
            .map(|(_, _, p)| p)
            .collect();

        if let Some(opt) = self.opt_unchoke {
            if !self.interested_peers.contains(&opt) || self.unchoked_peers.contains(&opt) {
                self.opt_unchoke = None;
            }
        }

        let new_allowed = self.allowed_peers();
        let mut out = Vec::new();
        for &peer in prev_allowed.difference(&new_allowed) {
            self.purge_upload_queue_for(peer);
            out.push(Outbound {
                to: peer,
                msg: Message::Choke,
            });
        }
        for &peer in new_allowed.difference(&prev_allowed) {
            out.push(Outbound {
                to: peer,
                msg: Message::Unchoke,
            });
        }

        self.rx_bytes_window.clear();
        self.tx_bytes_window.clear();
        out
    }

    /// Runs a periodic `T_opt` optimistic unchoke rotation among choked interested peers.
    pub fn run_opt_unchoke_round(&mut self, rng: &mut Xorshift64Star) -> Vec<Outbound> {
        self.opt_unchoke_rounds = self.opt_unchoke_rounds.saturating_add(1);
        let candidates: Vec<PeerId> = self
            .interested_peers
            .iter()
            .copied()
            .filter(|p| !self.unchoked_peers.contains(p) && self.opt_unchoke != Some(*p))
            .collect();

        let mut out = Vec::new();
        if let Some(idx) = rng.choose_index(candidates.len()) {
            let chosen = candidates[idx];
            if let Some(old) = self.opt_unchoke.replace(chosen) {
                if !self.unchoked_peers.contains(&old) {
                    self.purge_upload_queue_for(old);
                    out.push(Outbound {
                        to: old,
                        msg: Message::Choke,
                    });
                }
            }
            out.push(Outbound {
                to: chosen,
                msg: Message::Unchoke,
            });
        } else if let Some(old) = self.opt_unchoke {
            if !self.interested_peers.contains(&old) {
                self.opt_unchoke = None;
                self.purge_upload_queue_for(old);
                out.push(Outbound {
                    to: old,
                    msg: Message::Choke,
                });
            }
        }
        out
    }

    /// Issues Rarest-First requests (or Endgame duplicate broadcasts) to unchoked neighbors.
    pub fn fill_requests(
        &mut self,
        max_pipeline_per_peer: usize,
        rng: &mut Xorshift64Star,
    ) -> Vec<Outbound> {
        if self.is_seeder() || max_pipeline_per_peer == 0 {
            self.endgame = false;
            return Vec::new();
        }
        let unchoked_neighbors: Vec<PeerId> = self
            .tracker
            .neighbor_ids()
            .filter(|nb| !self.choked_by.contains(nb))
            .collect();

        let mut out = Vec::new();
        if !self.endgame {
            for &nb in &unchoked_neighbors {
                while self.peer_in_flight.get(&nb).map_or(0, BTreeSet::len) < max_pipeline_per_peer
                {
                    let Some(piece) = self.tracker.select_rarest_for_neighbor(
                        &self.bitfield,
                        nb,
                        &self.in_flight,
                        rng,
                    ) else {
                        break;
                    };
                    self.in_flight.entry(piece).or_default().insert(nb);
                    self.peer_in_flight.entry(nb).or_default().insert(piece);
                    out.push(Outbound {
                        to: nb,
                        msg: Message::Request { piece },
                    });
                }
            }
            if PieceTracker::should_enter_endgame(&self.bitfield, &self.in_flight) {
                self.endgame = true;
                self.endgame_activations = self.endgame_activations.saturating_add(1);
            }
        }

        if self.endgame {
            for &nb in &unchoked_neighbors {
                let current = self.peer_in_flight.get(&nb).map_or(0, BTreeSet::len);
                let budget = max_pipeline_per_peer.saturating_sub(current);
                if budget == 0 {
                    continue;
                }
                for piece in self
                    .tracker
                    .endgame_candidates_for_neighbor(&self.bitfield, nb, &self.in_flight)
                    .into_iter()
                    .take(budget)
                {
                    self.in_flight.entry(piece).or_default().insert(nb);
                    self.peer_in_flight.entry(nb).or_default().insert(piece);
                    out.push(Outbound {
                        to: nb,
                        msg: Message::Request { piece },
                    });
                }
            }
        }
        out
    }

    fn allowed_peers(&self) -> BTreeSet<PeerId> {
        let mut set = self.unchoked_peers.clone();
        if let Some(opt) = self.opt_unchoke {
            set.insert(opt);
        }
        set
    }

    fn best_choked_interested_peer(&self) -> Option<PeerId> {
        self.interested_peers
            .iter()
            .copied()
            .filter(|p| !self.is_peer_unchoked(*p))
            .min_by_key(|&p| (Reverse(self.window_score(p)), p))
    }

    fn sync_interest_for(&mut self, neighbor: PeerId) -> Option<Outbound> {
        let interesting = self
            .tracker
            .neighbor_bitfield(neighbor)
            .is_some_and(|nb_bf| self.bitfield.has_interesting(nb_bf));
        if interesting {
            if self.am_interested_in.insert(neighbor) {
                return Some(Outbound {
                    to: neighbor,
                    msg: Message::Interested,
                });
            }
        } else if self.am_interested_in.remove(&neighbor) {
            return Some(Outbound {
                to: neighbor,
                msg: Message::NotInterested,
            });
        }
        None
    }

    fn remove_in_flight(&mut self, peer: PeerId, piece: u32) {
        if let Some(peers) = self.in_flight.get_mut(&piece) {
            peers.remove(&peer);
            if peers.is_empty() {
                self.in_flight.remove(&piece);
            }
        }
        if let Some(pieces) = self.peer_in_flight.get_mut(&peer) {
            pieces.remove(&piece);
            if pieces.is_empty() {
                self.peer_in_flight.remove(&peer);
            }
        }
    }
}
