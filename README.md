# bittorrent-sim

Clean-room, zero-dependency Rust 2021 (`#![forbid(unsafe_code)]`) discrete-event BitTorrent swarm and Kademlia DHT simulator.

## Highlights

- **Pure `std` Rust**: Empty `[dependencies]`, strict `#![forbid(unsafe_code)]`, zero external network I/O.
- **Deterministic Replay**: Monotonic millisecond clock, `(time_ms, seq_id)` event heap, xorshift64* PRNG, and ordered collections (`BTreeMap`/`BTreeSet`).
- **Cryptographic Piece Integrity**: Pure-Rust FIPS 180-4 SHA-256 verification before promoting any piece to a peer's `Bitfield` or crediting `rx_bytes_window`.
- **Protocol Fidelity**: Tit-for-Tat choking (`T_unchoke`), optimistic unchoke (`T_opt`), idempotent Rarest-First selection, pipeline-bounded Endgame broadcast + `Cancel`, and 160-bit XOR Kademlia DHT (`FIND_NODE`).
- **Cross-Language Verification**: Pure-Python discrete-event baseline in `benchmarks/bench.py` asserting bit-identical completion order, completion ticks, verified piece counts, DHT lookup hops, and SHA-256 swarm state hashes alongside subprocess wall-clock speedup.

## Crate Layout

```text
bittorrent-sim/
├── Cargo.toml
├── src/
│   ├── lib.rs              # #![forbid(unsafe_code)] crate root
│   ├── main.rs             # CLI: --peers, --pieces, --seed, --json
│   ├── prng.rs             # Deterministic xorshift64* PRNG
│   ├── sha256.rs           # Zero-dep FIPS 180-4 SHA-256
│   ├── piece.rs            # Packed Bitfield, PieceTracker, Rarest-First, Endgame
│   ├── peer.rs             # Wire messages, Tit-for-Tat choking, upload queues
│   ├── dht.rs              # 160-bit XOR Kademlia routing & iterative FIND_NODE
│   └── sim.rs              # Discrete-event heap, SimClock, link model, Swarm
├── tests/                  # Unit, protocol, DHT, determinism, and CLI tests
├── benchmarks/
│   ├── bench.py            # Pure-Python baseline + Rust vs Python benchmark
│   └── results/            # Recorded JSON & Markdown benchmark telemetry
├── contracts/CONTRACT.json # Frozen verification contract
└── DECISIONS.md            # Architecture decision records
```

## Quick Start

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --release
cargo build --release
./target/release/bittorrent-sim --peers 20 --pieces 64 --seed 42 --json
python3 benchmarks/bench.py --peers 20 --pieces 64 --seed 42 --verify-match
```

## Verified Benchmark (`20 peers`, `64 pieces`, `4096 B/piece`, `seed=42`, `runs=5`)

See `benchmarks/results/latest.json` and `benchmarks/results/latest.md`:

- **Bit-exact cross-language match:** `PASS` (`36,191` events, `1,216` verified pieces, `477` Endgame cancels, `67,240 ms` simulated completion, `swarm_state_hash=2ae8dd5f69d12012b2d4dd07c44083d8a7be0f2f94b4d10db143fb5894e8e108`)
- **Rust release CLI (`bittorrent-sim`):** `27.39 ms` median (`27.59 ms` mean)
- **Pure-Python subprocess baseline:** `226.49 ms` median (`228.15 ms` mean)
- **Pure-Python in-process baseline:** `174.72 ms` median (`174.62 ms` mean)
- **Measured speedup:** `8.27x` vs Python subprocess (`6.38x` vs in-process Python)

## Architecture & Security

See `DECISIONS.md` for architecture decision records, `SECURITY.md` for hardening invariants and vulnerability reporting, and `contracts/CONTRACT.json` for the frozen verification contract.
