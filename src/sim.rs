//! Deterministic discrete-event simulation engine, link bandwidth model, and swarm runner.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::fmt;

use crate::dht::{DhtNetwork, NodeId, DEFAULT_ALPHA, DEFAULT_K};
use crate::peer::{Message, Outbound, Peer};
use crate::prng::Xorshift64Star;
use crate::sha256::{self, Hasher};

/// Deterministic peer identifier (`0..peer_count`).
pub type PeerId = u32;

/// Domain-separated XOR mask for deterministic torrent payload generation.
pub const TORRENT_SEED_MASK: u64 = 0xA5A5_5A5A_1234_5678;

/// Errors raised during simulation configuration or execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimError {
    InvalidConfig(&'static str),
    ClockMovedBackwards { current_ms: u64, target_ms: u64 },
    SequenceOverflow,
    TimeOverflow,
    MaxTimeExceeded { limit_ms: u64 },
}

impl fmt::Display for SimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid simulation config: {msg}"),
            Self::ClockMovedBackwards {
                current_ms,
                target_ms,
            } => write!(
                f,
                "simulation clock cannot move backwards from {current_ms}ms to {target_ms}ms"
            ),
            Self::SequenceOverflow => write!(f, "event queue sequence counter overflow"),
            Self::TimeOverflow => write!(f, "simulation timestamp arithmetic overflow"),
            Self::MaxTimeExceeded { limit_ms } => {
                write!(f, "simulation exceeded max_sim_time_ms ({limit_ms}ms)")
            }
        }
    }
}

impl std::error::Error for SimError {}

/// Monotonic millisecond simulation clock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimClock {
    now_ms: u64,
}

impl SimClock {
    /// Creates a new clock at `0` ms.
    #[must_use]
    pub fn new() -> Self {
        Self { now_ms: 0 }
    }

    /// Current monotonic simulation time in milliseconds.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Advances the clock to `target_ms`, rejecting backward time jumps.
    pub fn advance_to(&mut self, target_ms: u64) -> Result<(), SimError> {
        if target_ms < self.now_ms {
            return Err(SimError::ClockMovedBackwards {
                current_ms: self.now_ms,
                target_ms,
            });
        }
        self.now_ms = target_ms;
        Ok(())
    }
}

/// Event wrapper ordered strictly by `(time_ms, seq_id)` for deterministic tie-breaking.
#[derive(Debug, Clone)]
pub struct ScheduledEvent<T> {
    pub time_ms: u64,
    pub seq_id: u64,
    pub payload: T,
}

impl<T> PartialEq for ScheduledEvent<T> {
    fn eq(&self, other: &Self) -> bool {
        self.time_ms == other.time_ms && self.seq_id == other.seq_id
    }
}

impl<T> Eq for ScheduledEvent<T> {}

impl<T> PartialOrd for ScheduledEvent<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for ScheduledEvent<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.time_ms, self.seq_id).cmp(&(other.time_ms, other.seq_id))
    }
}

/// Deterministic min-heap event queue keyed by `(time_ms, seq_id)`.
#[derive(Debug, Clone)]
pub struct EventQueue<T> {
    heap: BinaryHeap<Reverse<ScheduledEvent<T>>>,
    next_seq: u64,
}

impl<T> Default for EventQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> EventQueue<T> {
    /// Creates an empty event queue.
    #[must_use]
    pub fn new() -> Self {
        Self {
            heap: BinaryHeap::new(),
            next_seq: 0,
        }
    }

    /// Schedules `payload` at `time_ms`, assigning the next monotonic `seq_id`.
    pub fn push(&mut self, time_ms: u64, payload: T) -> Result<u64, SimError> {
        let seq_id = self.next_seq;
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .ok_or(SimError::SequenceOverflow)?;
        self.heap.push(Reverse(ScheduledEvent {
            time_ms,
            seq_id,
            payload,
        }));
        Ok(seq_id)
    }

    /// Pops the earliest `(time_ms, seq_id)` event from the queue.
    pub fn pop(&mut self) -> Option<ScheduledEvent<T>> {
        self.heap.pop().map(|Reverse(ev)| ev)
    }

    /// Number of queued events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.heap.len()
    }

    /// Returns `true` if no events remain queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }
}

/// Maximum peer count allowed in a single swarm simulation (`4096` peers).
pub const MAX_PEER_COUNT: usize = 4096;

/// Maximum piece count allowed in memory (`1_048_576` pieces).
pub const MAX_PIECE_COUNT: usize = 1_048_576;

/// Maximum piece length allowed by [`TorrentMeta::generate`] and [`SwarmConfig`].
pub const MAX_PIECE_LEN: usize = 64 * 1024 * 1024;

/// Maximum aggregate torrent memory (payload + hashes + headers) allowed (`256 MiB`).
pub const MAX_TORRENT_BYTES: usize = 256 * 1024 * 1024;

/// Maximum aggregate neighbor bitfield tracker memory allowed across a swarm (`256 MiB`).
pub const MAX_SWARM_TRACKER_BYTES: usize = 256 * 1024 * 1024;

fn validate_torrent_memory(piece_count: usize, piece_len: usize) -> Result<(), SimError> {
    let per_piece_overhead = std::mem::size_of::<[u8; 32]>() + std::mem::size_of::<Vec<u8>>();
    let per_piece_total = piece_len
        .checked_add(per_piece_overhead)
        .ok_or(SimError::InvalidConfig("piece memory calculation overflow"))?;
    piece_count
        .checked_mul(per_piece_total)
        .filter(|&n| n <= MAX_TORRENT_BYTES)
        .ok_or(SimError::InvalidConfig(
            "aggregate torrent memory exceeds 256 MiB limit",
        ))?;
    Ok(())
}

/// Authoritative torrent metadata and SHA-256 piece hashes.
#[derive(Debug, Clone)]
pub struct TorrentMeta {
    pub piece_count: usize,
    pub piece_len: usize,
    pub piece_hashes: Vec<[u8; 32]>,
    pub root_hash: [u8; 32],
    pieces: Vec<Vec<u8>>,
}

impl TorrentMeta {
    /// Generates deterministic torrent pieces and FIPS 180-4 SHA-256 hashes from `seed`.
    pub fn generate(piece_count: usize, piece_len: usize, seed: u64) -> Result<Self, SimError> {
        if piece_count == 0 || piece_count > MAX_PIECE_COUNT || u32::try_from(piece_count).is_err()
        {
            return Err(SimError::InvalidConfig(
                "piece_count must be between 1 and MAX_PIECE_COUNT",
            ));
        }
        if piece_len == 0 || piece_len > MAX_PIECE_LEN {
            return Err(SimError::InvalidConfig(
                "piece_len must be between 1 and 64 MiB",
            ));
        }
        validate_torrent_memory(piece_count, piece_len)?;

        let mut rng = Xorshift64Star::new(seed ^ TORRENT_SEED_MASK);
        let mut pieces = Vec::new();
        pieces
            .try_reserve_exact(piece_count)
            .map_err(|_| SimError::InvalidConfig("cannot allocate piece storage"))?;
        let mut piece_hashes = Vec::new();
        piece_hashes
            .try_reserve_exact(piece_count)
            .map_err(|_| SimError::InvalidConfig("cannot allocate piece hash table"))?;
        let mut root_hasher = Hasher::new();

        for _ in 0..piece_count {
            let mut buf = Vec::new();
            buf.try_reserve_exact(piece_len)
                .map_err(|_| SimError::InvalidConfig("cannot allocate piece buffer"))?;
            buf.resize(piece_len, 0u8);
            rng.fill_bytes(&mut buf);
            let hash = sha256::digest(&buf);
            root_hasher.update(&hash);
            pieces.push(buf);
            piece_hashes.push(hash);
        }

        Ok(Self {
            piece_count,
            piece_len,
            piece_hashes,
            root_hash: root_hasher.finalize(),
            pieces,
        })
    }

    /// Returns the authoritative payload for piece `idx`, if in bounds.
    #[must_use]
    pub fn piece_bytes(&self, idx: usize) -> Option<&[u8]> {
        self.pieces.get(idx).map(Vec::as_slice)
    }

    /// Verifies that `data` matches the expected SHA-256 hash for piece `idx`.
    #[must_use]
    pub fn verify_piece(&self, idx: usize, data: &[u8]) -> bool {
        self.piece_hashes
            .get(idx)
            .is_some_and(|expected| sha256::digest(data) == *expected)
    }
}

/// Validated simulation configuration parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmConfig {
    pub peer_count: usize,
    pub piece_count: usize,
    pub piece_len: usize,
    pub up_kbps: u64,
    pub down_kbps: u64,
    pub rtt_ms: u64,
    pub unchoke_slots: usize,
    pub unchoke_interval_ms: u64,
    pub opt_unchoke_interval_ms: u64,
    pub max_pipeline_per_peer: usize,
    pub max_sim_time_ms: u64,
    pub seed: u64,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            peer_count: 20,
            piece_count: 64,
            piece_len: 4096,
            up_kbps: 64,
            down_kbps: 256,
            rtt_ms: 40,
            unchoke_slots: 4,
            unchoke_interval_ms: 10_000,
            opt_unchoke_interval_ms: 30_000,
            max_pipeline_per_peer: 2,
            max_sim_time_ms: 3_600_000,
            seed: 42,
        }
    }
}

impl SwarmConfig {
    /// Validates all configuration bounds and arithmetic safety invariants.
    pub fn validate(&self) -> Result<(), SimError> {
        if self.peer_count < 2
            || self.peer_count > MAX_PEER_COUNT
            || u32::try_from(self.peer_count).is_err()
        {
            return Err(SimError::InvalidConfig(
                "peer_count must be between 2 and MAX_PEER_COUNT",
            ));
        }
        if self.piece_count == 0
            || self.piece_count > MAX_PIECE_COUNT
            || u32::try_from(self.piece_count).is_err()
        {
            return Err(SimError::InvalidConfig(
                "piece_count must be between 1 and MAX_PIECE_COUNT",
            ));
        }
        if self.piece_len == 0 || self.piece_len > MAX_PIECE_LEN {
            return Err(SimError::InvalidConfig(
                "piece_len must be between 1 and 64 MiB",
            ));
        }
        validate_torrent_memory(self.piece_count, self.piece_len)?;
        let bitfield_words_bytes = self
            .piece_count
            .div_ceil(64)
            .checked_mul(std::mem::size_of::<u64>())
            .ok_or(SimError::InvalidConfig(
                "tracker memory calculation overflow",
            ))?;
        let per_neighbor_bytes = bitfield_words_bytes
            .checked_add(std::mem::size_of::<crate::piece::Bitfield>())
            .ok_or(SimError::InvalidConfig(
                "tracker memory calculation overflow",
            ))?;
        let neighbor_pairs =
            self.peer_count
                .checked_mul(self.peer_count - 1)
                .ok_or(SimError::InvalidConfig(
                    "tracker memory calculation overflow",
                ))?;
        neighbor_pairs
            .checked_mul(per_neighbor_bytes)
            .filter(|&n| n <= MAX_SWARM_TRACKER_BYTES)
            .ok_or(SimError::InvalidConfig(
                "aggregate swarm tracker memory exceeds 256 MiB limit",
            ))?;
        if self.up_kbps == 0 {
            return Err(SimError::InvalidConfig("up_kbps must be >= 1"));
        }
        if self.down_kbps == 0 {
            return Err(SimError::InvalidConfig("down_kbps must be >= 1"));
        }
        if self.unchoke_slots == 0 {
            return Err(SimError::InvalidConfig("unchoke_slots must be >= 1"));
        }
        if self.unchoke_interval_ms == 0 {
            return Err(SimError::InvalidConfig("unchoke_interval_ms must be >= 1"));
        }
        if self.opt_unchoke_interval_ms == 0 {
            return Err(SimError::InvalidConfig(
                "opt_unchoke_interval_ms must be >= 1",
            ));
        }
        if self.max_pipeline_per_peer == 0 {
            return Err(SimError::InvalidConfig(
                "max_pipeline_per_peer must be >= 1",
            ));
        }
        if self.max_sim_time_ms == 0 {
            return Err(SimError::InvalidConfig("max_sim_time_ms must be >= 1"));
        }
        Ok(())
    }
}

/// Per-peer upload/download link reservation timestamps guaranteeing bandwidth conservation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkState {
    pub up_free_at_ms: u64,
    pub down_free_at_ms: u64,
}

/// Scheduled transmission window and delivery timestamp for a payload transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferSchedule {
    pub start_ms: u64,
    pub tx_ms: u64,
    pub finish_ms: u64,
    pub deliver_ms: u64,
}

/// Computes ceiling serialization delay `ceil((bytes * 8 * 1000) / min(sender_up_bps, receiver_down_bps))`
/// which simplifies identically to `ceil((bytes * 8) / min(sender_up_kbps, receiver_down_kbps))`.
///
/// Ceiling rounding guarantees non-empty transfers consume at least 1 ms so links never exceed
/// their configured bandwidth caps via sub-millisecond transfers.
pub fn transfer_time_ms(
    bytes: usize,
    sender_up_kbps: u64,
    receiver_down_kbps: u64,
) -> Result<u64, SimError> {
    let min_kbps = sender_up_kbps.min(receiver_down_kbps);
    if min_kbps == 0 {
        return Err(SimError::InvalidConfig("link bandwidth must be > 0"));
    }
    let bits = (bytes as u128)
        .checked_mul(8)
        .ok_or(SimError::TimeOverflow)?;
    let tx_ms = bits.div_ceil(u128::from(min_kbps));
    u64::try_from(tx_ms).map_err(|_| SimError::TimeOverflow)
}

/// Computes one-way transfer latency `transfer_time_ms(...) + rtt_ms / 2`.
pub fn delivery_latency_ms(
    bytes: usize,
    sender_up_kbps: u64,
    receiver_down_kbps: u64,
    rtt_ms: u64,
) -> Result<u64, SimError> {
    let tx_ms = transfer_time_ms(bytes, sender_up_kbps, receiver_down_kbps)?;
    tx_ms.checked_add(rtt_ms / 2).ok_or(SimError::TimeOverflow)
}

/// Reserves a disjoint `[start_ms, finish_ms)` slot on sender uplink and receiver downlink.
pub fn reserve_transfer(
    now_ms: u64,
    bytes: usize,
    sender: &mut LinkState,
    receiver: &mut LinkState,
    config: &SwarmConfig,
) -> Result<TransferSchedule, SimError> {
    let tx_ms = transfer_time_ms(bytes, config.up_kbps, config.down_kbps)?;
    let start_ms = now_ms
        .max(sender.up_free_at_ms)
        .max(receiver.down_free_at_ms);
    let finish_ms = start_ms.checked_add(tx_ms).ok_or(SimError::TimeOverflow)?;
    let deliver_ms = finish_ms
        .checked_add(config.rtt_ms / 2)
        .ok_or(SimError::TimeOverflow)?;
    sender.up_free_at_ms = finish_ms;
    receiver.down_free_at_ms = finish_ms;
    Ok(TransferSchedule {
        start_ms,
        tx_ms,
        finish_ms,
        deliver_ms,
    })
}

/// Discrete-event payload variants processed by [`Swarm`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimEvent {
    /// Announces the initial seeder's bitfield to all peers.
    Bootstrap,
    /// Delivers a wire protocol message between two peers.
    DeliverMessage {
        from: PeerId,
        to: PeerId,
        msg: Message,
    },
    /// Notifies a peer that its upload link finished transmitting and can pump the next upload.
    UploadReady { peer: PeerId },
    /// Periodic `T_unchoke` Tit-for-Tat choking round across all peers.
    UnchokeTick,
    /// Periodic `T_opt` optimistic unchoke rotation across all peers.
    OptUnchokeTick,
}

/// Summary telemetry emitted at the end of a swarm simulation run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmSummary {
    pub seed: u64,
    pub peers: usize,
    pub pieces: usize,
    pub piece_len: usize,
    pub completed_peers: usize,
    pub all_complete: bool,
    pub completion_ms: u64,
    pub events_processed: u64,
    pub pieces_verified: u64,
    pub pieces_rejected: u64,
    pub cancels_sent: u64,
    pub unchoke_rounds: u64,
    pub opt_unchoke_rounds: u64,
    pub completion_order: Vec<PeerId>,
    pub completion_ticks_ms: Vec<u64>,
    pub torrent_root_hash: [u8; 32],
    pub swarm_state_hash: [u8; 32],
    pub dht_nodes: usize,
    pub dht_lookup_hops: usize,
    pub dht_lookup_found: bool,
}

/// Deterministic discrete-event swarm coordinator.
#[derive(Debug, Clone)]
pub struct Swarm {
    config: SwarmConfig,
    clock: SimClock,
    queue: EventQueue<SimEvent>,
    rng: Xorshift64Star,
    meta: TorrentMeta,
    peers: Vec<Peer>,
    dht: DhtNetwork,
    completion_order: Vec<PeerId>,
    events_processed: u64,
}

impl Swarm {
    /// Creates a bootstrapped swarm with peer `0` as initial seeder and `1..N` as leechers.
    pub fn new(config: SwarmConfig) -> Result<Self, SimError> {
        config.validate()?;
        let meta = TorrentMeta::generate(config.piece_count, config.piece_len, config.seed)?;
        let mut all_ids = Vec::new();
        all_ids
            .try_reserve_exact(config.peer_count)
            .map_err(|_| SimError::InvalidConfig("cannot allocate peer ID table"))?;
        all_ids.extend(0..config.peer_count as PeerId);

        let mut peers = Vec::new();
        peers
            .try_reserve_exact(config.peer_count)
            .map_err(|_| SimError::InvalidConfig("cannot allocate peer table"))?;

        peers.push(Peer::new_seeder(0, config.seed, &meta, &all_ids));
        for id in 1..config.peer_count as PeerId {
            peers.push(Peer::new_leecher(
                id,
                config.seed,
                config.piece_count,
                &all_ids,
            ));
        }

        let mut dht = DhtNetwork::new(DEFAULT_K, DEFAULT_ALPHA).map_err(SimError::InvalidConfig)?;
        let seeder_nid = NodeId(peers[0].node_id);
        dht.add_node(seeder_nid);
        for peer in peers.iter().skip(1) {
            dht.bootstrap_node(NodeId(peer.node_id), &seeder_nid);
        }

        let mut queue = EventQueue::new();
        queue.push(0, SimEvent::Bootstrap)?;
        queue.push(config.unchoke_interval_ms, SimEvent::UnchokeTick)?;
        queue.push(config.opt_unchoke_interval_ms, SimEvent::OptUnchokeTick)?;

        Ok(Self {
            rng: Xorshift64Star::new(config.seed),
            config,
            clock: SimClock::new(),
            queue,
            meta,
            peers,
            dht,
            completion_order: vec![0],
            events_processed: 0,
        })
    }

    /// Returns a reference to the generated torrent metadata.
    #[must_use]
    pub fn meta(&self) -> &TorrentMeta {
        &self.meta
    }

    /// Returns a read-only slice of swarm peers.
    #[must_use]
    pub fn peers(&self) -> &[Peer] {
        &self.peers
    }

    /// Returns a read-only reference to the swarm's Kademlia DHT overlay.
    #[must_use]
    pub fn dht(&self) -> &DhtNetwork {
        &self.dht
    }

    /// Runs the discrete-event loop until all peers complete or the queue drains.
    pub fn run(&mut self) -> Result<SwarmSummary, SimError> {
        if self.completion_order.len() == self.config.peer_count {
            return Ok(self.summary());
        }
        while let Some(ev) = self.queue.pop() {
            if ev.time_ms > self.config.max_sim_time_ms {
                return Err(SimError::MaxTimeExceeded {
                    limit_ms: self.config.max_sim_time_ms,
                });
            }
            self.clock.advance_to(ev.time_ms)?;
            self.events_processed = self.events_processed.saturating_add(1);

            match ev.payload {
                SimEvent::Bootstrap => {
                    let seeder_bf = self.peers[0].bitfield.clone();
                    let outbound: Vec<Outbound> = (1..self.config.peer_count as PeerId)
                        .map(|to| Outbound {
                            to,
                            msg: Message::Bitfield(seeder_bf.clone()),
                        })
                        .collect();
                    self.enqueue_control(0, outbound)?;
                }
                SimEvent::DeliverMessage { from, to, msg } => {
                    self.dispatch_message(from, to, msg)?;
                }
                SimEvent::UploadReady { peer } => {
                    self.peers[peer as usize].upload_busy = false;
                    self.try_start_upload(peer)?;
                }
                SimEvent::UnchokeTick => {
                    let slots = self.config.unchoke_slots;
                    for pid in 0..self.peers.len() {
                        let out = self.peers[pid].run_unchoke_round(slots, &mut self.rng);
                        self.enqueue_control(pid as PeerId, out)?;
                    }
                    if self.completion_order.len() < self.config.peer_count {
                        let next_t = self
                            .clock
                            .now_ms()
                            .checked_add(self.config.unchoke_interval_ms)
                            .ok_or(SimError::TimeOverflow)?;
                        self.queue.push(next_t, SimEvent::UnchokeTick)?;
                    }
                }
                SimEvent::OptUnchokeTick => {
                    for pid in 0..self.peers.len() {
                        let out = self.peers[pid].run_opt_unchoke_round(&mut self.rng);
                        self.enqueue_control(pid as PeerId, out)?;
                    }
                    if self.completion_order.len() < self.config.peer_count {
                        let next_t = self
                            .clock
                            .now_ms()
                            .checked_add(self.config.opt_unchoke_interval_ms)
                            .ok_or(SimError::TimeOverflow)?;
                        self.queue.push(next_t, SimEvent::OptUnchokeTick)?;
                    }
                }
            }

            if self.completion_order.len() == self.config.peer_count {
                break;
            }
        }

        Ok(self.summary())
    }

    fn dispatch_message(&mut self, from: PeerId, to: PeerId, msg: Message) -> Result<(), SimError> {
        let idx = to as usize;
        let max_pipe = self.config.max_pipeline_per_peer;
        let slots = self.config.unchoke_slots;
        let now_ms = self.clock.now_ms();
        let mut out = Vec::new();

        match msg {
            Message::Bitfield(bf) => {
                out.extend(self.peers[idx].handle_bitfield(from, bf));
                out.extend(self.peers[idx].fill_requests(max_pipe, &mut self.rng));
            }
            Message::Have { piece } => {
                out.extend(self.peers[idx].handle_have(from, piece));
                out.extend(self.peers[idx].fill_requests(max_pipe, &mut self.rng));
            }
            Message::Interested => {
                out.extend(self.peers[idx].handle_interested(from, slots));
            }
            Message::NotInterested => {
                out.extend(self.peers[idx].handle_not_interested(from, slots));
            }
            Message::Choke => {
                self.peers[idx].handle_choke(from);
                out.extend(self.peers[idx].fill_requests(max_pipe, &mut self.rng));
            }
            Message::Unchoke => {
                self.peers[idx].handle_unchoke(from);
                out.extend(self.peers[idx].fill_requests(max_pipe, &mut self.rng));
            }
            Message::Request { piece } => {
                if self.peers[idx].handle_request(from, piece) {
                    self.try_start_upload(to)?;
                }
            }
            Message::Cancel { piece } => {
                self.peers[idx].handle_cancel(from, piece);
            }
            Message::Piece { index, data } => {
                let was_complete = self.peers[idx].completed_at_ms.is_some();
                out.extend(self.peers[idx].handle_piece(from, index, data, &self.meta, now_ms));
                if !was_complete && self.peers[idx].completed_at_ms.is_some() {
                    self.completion_order.push(to);
                }
                out.extend(self.peers[idx].fill_requests(max_pipe, &mut self.rng));
            }
        }

        self.enqueue_control(to, out)
    }

    fn enqueue_control(&mut self, from: PeerId, messages: Vec<Outbound>) -> Result<(), SimError> {
        if messages.is_empty() {
            return Ok(());
        }
        let deliver_ms = self
            .clock
            .now_ms()
            .checked_add(self.config.rtt_ms / 2)
            .ok_or(SimError::TimeOverflow)?;
        for item in messages {
            self.queue.push(
                deliver_ms,
                SimEvent::DeliverMessage {
                    from,
                    to: item.to,
                    msg: item.msg,
                },
            )?;
        }
        Ok(())
    }

    fn try_start_upload(&mut self, sender_id: PeerId) -> Result<(), SimError> {
        let s = sender_id as usize;
        if self.peers[s].upload_busy {
            return Ok(());
        }
        let now_ms = self.clock.now_ms();
        let Some((to, piece, data)) = self.peers[s].pop_next_valid_upload() else {
            return Ok(());
        };
        let r = to as usize;
        let data_len = data.len();
        let mut sender_link = self.peers[s].link;
        let mut receiver_link = self.peers[r].link;
        let sched = reserve_transfer(
            now_ms,
            data_len,
            &mut sender_link,
            &mut receiver_link,
            &self.config,
        )?;
        self.peers[s].link = sender_link;
        self.peers[r].link = receiver_link;
        self.peers[s].upload_busy = true;
        self.peers[s].record_tx_bytes(to, data_len as u64);

        self.queue.push(
            sched.deliver_ms,
            SimEvent::DeliverMessage {
                from: sender_id,
                to,
                msg: Message::Piece { index: piece, data },
            },
        )?;
        self.queue
            .push(sched.finish_ms, SimEvent::UploadReady { peer: sender_id })?;
        Ok(())
    }

    fn summary(&self) -> SwarmSummary {
        let completed_peers = self
            .peers
            .iter()
            .filter(|p| p.completed_at_ms.is_some())
            .count();
        let all_complete = completed_peers == self.config.peer_count;
        let completion_ticks_ms: Vec<u64> = self
            .completion_order
            .iter()
            .map(|&pid| self.peers[pid as usize].completed_at_ms.unwrap_or(0))
            .collect();
        let completion_ms = completion_ticks_ms.iter().copied().max().unwrap_or(0);
        let pieces_verified = self.peers.iter().map(|p| p.pieces_verified).sum();
        let pieces_rejected = self.peers.iter().map(|p| p.pieces_rejected).sum();
        let cancels_sent = self.peers.iter().map(|p| p.cancels_sent).sum();
        let unchoke_rounds = self.peers.iter().map(|p| p.unchoke_rounds).sum();
        let opt_unchoke_rounds = self.peers.iter().map(|p| p.opt_unchoke_rounds).sum();

        let mut hasher = Hasher::new();
        hasher.update(&self.meta.root_hash);
        for &pid in &self.completion_order {
            hasher.update(&pid.to_le_bytes());
        }
        for &tick in &completion_ticks_ms {
            hasher.update(&tick.to_le_bytes());
        }
        for peer in &self.peers {
            for &word in peer.bitfield.words() {
                hasher.update(&word.to_le_bytes());
            }
        }

        let seeder_nid = NodeId(self.peers[0].node_id);
        let last_nid = NodeId(self.peers[self.peers.len() - 1].node_id);
        let lookup = self.dht.find_node(&seeder_nid, &last_nid);
        let dht_lookup_hops = lookup.as_ref().map_or(0, |r| r.hops);
        let dht_lookup_found = lookup.as_ref().is_some_and(|r| r.found_exact);

        SwarmSummary {
            seed: self.config.seed,
            peers: self.config.peer_count,
            pieces: self.config.piece_count,
            piece_len: self.config.piece_len,
            completed_peers,
            all_complete,
            completion_ms,
            events_processed: self.events_processed,
            pieces_verified,
            pieces_rejected,
            cancels_sent,
            unchoke_rounds,
            opt_unchoke_rounds,
            completion_order: self.completion_order.clone(),
            completion_ticks_ms,
            torrent_root_hash: self.meta.root_hash,
            swarm_state_hash: hasher.finalize(),
            dht_nodes: self.dht.len(),
            dht_lookup_hops,
            dht_lookup_found,
        }
    }
}
