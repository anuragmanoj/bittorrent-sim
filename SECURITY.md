# Security Policy

## Supported Versions

| Version | Supported |
| ------- | --------- |
| `main` (v0.2+) | Yes |
| Older snapshots | No |

## Reporting a Vulnerability

Please report security issues privately using GitHub Security Advisories on this repository rather than opening a public issue.

Include:
- Affected file, function, or CLI invocation
- Minimal deterministic reproduction input (flags, seed, or unit test)
- Observed behavior (panic, OOM, integer overflow, or invariant violation) and expected behavior

## Threat Model & Hardening Invariants

`bittorrent-sim` is an offline, deterministic discrete-event simulator with zero network I/O and zero external crate dependencies. Security hardening focuses on untrusted configuration, CLI inputs, and simulated hostile peers:

- **Memory safety:** `#![forbid(unsafe_code)]` is enforced across both the library and CLI binary.
- **Bounded allocation (OOM / DoS resistance):**
  - `SwarmConfig::validate` caps `peer_count <= MAX_PEER_COUNT` (`4096`), `piece_count <= MAX_PIECE_COUNT`, `piece_len <= MAX_PIECE_LEN` (`64 MiB`), aggregate torrent storage (`<= 256 MiB`), and quadratic neighbor bitfield tracker memory (`<= 256 MiB`) before allocating.
  - `Bitfield::try_new`, `Bitfield::try_full`, and `Bitfield::from_words` enforce explicit bounds and mask unused trailing bits in the final 64-bit word.
  - `KBucket` and `DhtNetwork` cap bucket capacity `k` and concurrency `alpha` at `MAX_BUCKET_K` (`4096`).
- **Arithmetic & clock safety:** Monotonic `SimClock` rejects backward jumps; link serialization uses `u128` ceiling arithmetic with checked `u64` timestamp conversions returning `SimError::TimeOverflow`.
- **Cryptographic piece integrity & sender checks:** Pure-Rust FIPS 180-4 SHA-256 verifies every piece payload against `TorrentMeta` before setting `Bitfield` bits or crediting `rx_bytes_window`; pieces and cancels from non-neighbor or self IDs are rejected.
- **CLI input validation:** Non-UTF-8 arguments, unexpected inline values, missing values, and out-of-range parameters exit cleanly with non-zero status codes (`2` for syntax, `1` for config/runtime errors).
