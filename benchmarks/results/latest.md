# Benchmark Results

- **Config:** `20 peers`, `64 pieces`, `4096 B/piece`, `seed=42`, `runs=5`
- **Exact Match:** `PASS` (`swarm_state_hash=2ae8dd5f69d12012b2d4dd07c44083d8a7be0f2f94b4d10db143fb5894e8e108`)
- **Torrent Root Hash:** `9e02bf0720267b0d7c0855bd036e0d432ff55845ef9ca6d76c3f2716dc3dbf03`
- **Simulated Completion:** `67240 ms` (`36191` events, `1216` verified pieces, `477` Endgame cancels)

| Implementation | Median Wall-Clock (ms) | Mean Wall-Clock (ms) | Speedup vs Python Subprocess |
|---|---:|---:|---:|
| Rust release CLI (`bittorrent-sim`) | 26.04 | 25.98 | 8.47x |
| Pure-Python subprocess baseline | 220.49 | 219.81 | 1.00x |
| Pure-Python in-process baseline | 180.78 | 180.78 | — |
