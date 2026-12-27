# bittorrent-sim

Clean-room, zero-dependency Rust 2021 (`#![forbid(unsafe_code)]`) discrete-event BitTorrent swarm and Kademlia DHT simulator.

## Highlights

- **Pure `std` Rust**: Empty `[dependencies]`, strict `#![forbid(unsafe_code)]`, zero external network I/O.
- **Deterministic Replay**: Monotonic millisecond clock, `(time_ms, seq_id)` event heap, xorshift64* PRNG, and ordered collections.
- **Cryptographic Piece Integrity**: Pure-Rust FIPS 180-4 SHA-256 verification before marking any piece complete.
- **Protocol Fidelity**: Tit-for-Tat choking (`T_unchoke`), optimistic unchoke (`T_opt`), Rarest-First selection, Endgame broadcast + `Cancel`, and 160-bit XOR Kademlia DHT (`FIND_NODE`).
- **Cross-Language Verification**: Pure-Python discrete-event baseline in `benchmarks/bench.py` verifying bit-identical completion order and swarm hashes alongside wall-clock speedup measurements.

## Quick Start

```bash
cargo test --release
cargo build --release
./target/release/bittorrent-sim --peers 20 --pieces 64 --seed 42 --json
python3 benchmarks/bench.py --peers 20 --pieces 64 --seed 42 --verify-match
```

## Architecture

See `DECISIONS.md` for architecture decision records and `contracts/CONTRACT.json` for the frozen verification contract.
