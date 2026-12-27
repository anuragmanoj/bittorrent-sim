//! Deterministic discrete-event simulation engine, link bandwidth model, and swarm runner.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::fmt;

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
        if piece_count == 0 {
            return Err(SimError::InvalidConfig("piece_count must be >= 1"));
        }
        if piece_len == 0 {
            return Err(SimError::InvalidConfig("piece_len must be >= 1"));
        }
        let mut rng = Xorshift64Star::new(seed ^ TORRENT_SEED_MASK);
        let mut pieces = Vec::with_capacity(piece_count);
        let mut piece_hashes = Vec::with_capacity(piece_count);
        let mut root_hasher = Hasher::new();

        for _ in 0..piece_count {
            let mut buf = vec![0u8; piece_len];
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
