# Architecture Decisions

## ADR-001: Zero-Dependency Rust 2021 Core with `#![forbid(unsafe_code)]`
- **Status:** Accepted
- **Date:** 2026-12-27
- **Summary:** Build the BitTorrent swarm simulator, FIPS 180-4 SHA-256 hasher, xorshift64* PRNG, Kademlia DHT, and CLI using Rust 2021 standard library only (`[dependencies]` empty) and `#![forbid(unsafe_code)]`.
- **Rationale:** Guarantees memory safety, zero supply-chain footprint, fast reproducible builds, and offline determinism without external network or crypto crates.
- **Alternatives considered:** Adding `sha2`, `rand`, `clap`, or `serde` (rejected to preserve zero external crate dependencies).

## ADR-002: Deterministic Event Ordering & Ordered Collections
- **Status:** Accepted
- **Date:** 2026-12-27
- **Summary:** Drive simulation time with a monotonic `SimClock` (`u64` ms), a `BinaryHeap<Reverse<ScheduledEvent>>` keyed by `(time_ms, seq_id)`, deterministic `Xorshift64Star` PRNG with unbiased rejection sampling, and `BTreeMap`/`BTreeSet` for peer state.
- **Rationale:** Eliminates `HashMap`/`HashSet` iteration nondeterminism across runs and platforms, enabling bit-identical replay between Rust and pure-Python baselines.
- **Alternatives considered:** `HashMap`/`HashSet` with sorted snapshots (rejected due to subtle iteration-order bugs in protocol handlers).

## ADR-003: Link-Serialized Bandwidth Conservation & Per-Peer Upload Queues
- **Status:** Accepted
- **Date:** 2026-12-27
- **Summary:** Enforce configured `up_kbps` and `down_kbps` caps by reserving disjoint `[start_ms, start_ms + tx_ms)` intervals on sender uplink and receiver downlink via per-peer FIFO upload queues, with `tx_ms = (bytes * 8 * 1000) / min(sender_up_bps, receiver_down_bps)` and one-way propagation delay `rtt_ms / 2`.
- **Rationale:** Guarantees strict per-tick bandwidth conservation, lets `Cancel` and `Choke` drop queued transfers before consuming uplink capacity, and avoids floating-point drift.
- **Alternatives considered:** Unbounded concurrent sends or fixed-step tick polling (rejected for violating link caps or wasting CPU on idle ticks).

## ADR-004: Strict SHA-256 Piece Verification Before Bitfield Promotion
- **Status:** Accepted
- **Date:** 2026-12-27
- **Summary:** Peers store verified piece payloads and set `bitfield[i]` only after pure-Rust FIPS 180-4 `sha256::digest(data) == meta.piece_hashes[i]`. Corrupted payloads are rejected without crediting `rx_bytes_window`.
- **Rationale:** Preserves piece integrity and prevents poisoned peers from gaming Tit-for-Tat choking rounds.
- **Alternatives considered:** Trusting piece indices without hashing payload bytes (rejected because it omits integrity enforcement).

## ADR-005: Tit-for-Tat Choking, Rarest-First, and Endgame Mode
- **Status:** Accepted
- **Date:** 2026-12-27
- **Summary:** Rank interested peers every `T_unchoke` (10s) by window transfer volume (top `K = 4`), rotate 1 optimistic unchoke every `T_opt` (30s), pick rarest missing pieces with uniform PRNG tie-breaking, and switch to Endgame when remaining missing pieces `<= in_flight.len()`, emitting `Cancel` upon verified receipt.
- **Rationale:** Captures the core BitTorrent incentive, piece-diversity, and tail-latency algorithms faithfully in deterministic discrete-event form.
- **Alternatives considered:** Fixed round-robin piece selection (rejected because it causes last-piece starvation).

## ADR-006: 160-Bit XOR Kademlia DHT Routing
- **Status:** Accepted
- **Date:** 2026-12-27
- **Summary:** Represent node IDs as `[u8; 20]` with XOR distance metric, `160` LRU k-buckets indexed by `159 - leading_zeros(self XOR target)`, and iterative `FIND_NODE` querying `alpha = 3` closest unqueried peers per hop until the top `k` converge.
- **Rationale:** Provides standard logarithmic-hop peer routing with deterministic tie-breaking and bounded memory per bucket.
- **Alternatives considered:** Flat peer directory lookup (rejected as non-representative of decentralized DHT routing).

## ADR-007: Zero-Dependency CLI Telemetry & Cross-Language Benchmark Harness
- **Status:** Accepted
- **Date:** 2026-12-27
- **Summary:** Expose deterministic simulation parameters via `std::env::args()` in `src/main.rs` with hand-formatted JSON output (`--json`), and verify bit-identical replay against a pure-Python stdlib discrete-event baseline in `benchmarks/bench.py` using warmed subprocess wall-clock timing.
- **Rationale:** Avoids external CLI/JSON crate dependencies while giving an independent, language-agnostic oracle that catches subtle PRNG, tie-breaking, choking, Endgame, and DHT divergence.
- **Alternatives considered:** Adding `clap`/`serde_json` (rejected under zero-dependency constraint) or comparing only aggregate piece counts (rejected as insufficient to prove deterministic event-level equivalence).

## ADR-008: v0.2 Adversarial Memory Bounds & Sender Verification
- **Status:** Accepted
- **Date:** 2026-12-28
- **Summary:** Bound `SwarmConfig` peer count (`MAX_PEER_COUNT = 4096`), aggregate torrent storage (`256 MiB`), and quadratic neighbor bitfield tracker memory (`256 MiB`) during preflight validation; provide fallible `Bitfield::try_new`/`try_full` constructors; enforce neighbor membership on `Peer::handle_piece` and `Peer::handle_cancel`; and cover hostile/boundary inputs in `tests/adversarial.rs` and `SECURITY.md`.
- **Rationale:** Prevents quadratic OOM aborts from hostile CLI/config parameters and blocks spoofed piece/cancel accounting from non-neighbor peer IDs while preserving full deterministic replay and existing public APIs.
- **Alternatives considered:** Relying on allocator aborts on extreme CLI flags (rejected because CLI tools should fail fast with clean error messages and non-zero exit codes).
