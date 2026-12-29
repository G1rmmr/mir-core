# Simultaneous timer and tween expiry

The time systems consume requests as before. Each list now has a read cursor and a
survivor count. The destination never exceeds the source index, so a write cannot
overwrite an unread element. Each iteration writes at most one retained element.
Truncating the tail moves none. At scale 1 with 1,024 one-shot entries per list,
the old and new relocation counts per list are 0 and 0 for all live, 262,144 and
512 for alternating expiry starting at index 0, and 523,776 and 0 for all expired.
These are counts from the index arithmetic, not CPU instruction counts.

## Reproduce

```sh
cargo +1.100.1 test --locked -p mir-engine --lib -- runtime::time runtime::events tween
cargo +1.100.1 test --locked -p mir-engine --lib measure_expiry -- --ignored --nocapture
cargo +1.100.1 run --locked --release -p mir-engine --example runtime_allocations -- --time-fixture --require-zero-simulation --require-zero-display --print-hash --tick-timings
```

The reference in `src/runtime/time/tests/expiry.rs` retains the removal loops from
core `b11ebf5`. The paired test runs 5 sizes × 3 expiry patterns × 3 scales
(0, 1, 4), mixing real and game clocks. It checks both steps, including a stale
target and a repeating timer where capacity permits. Published and next-tick
events, drops, positions and checkpoint hashes agreed. Neither implementation
allocated in the measured systems.

## Synthetic timing

Windows 11 x86-64, Intel Core i7-13700HX, Rust 1.100.1, default test profile
(mir-engine opt-level 2). Each sample covers timer expiry and tween evaluation
together for one tick at scale 1. The two versions alternate execution order in
one process. Setup, resetting buffers and cloning the input lists are excluded.
20 warmups and 200 timed samples per version. Values are microseconds. Sub-microsecond
measurements are limited by clock resolution. This is a synthetic workload.

| Entries per list | Pattern | Previous p50 | Previous p95 | New p50 | New p95 |
|---:|---|---:|---:|---:|---:|
| 0 | Live | 0.00 | 0.10 | 0.00 | 0.10 |
| 0 | Alternating | 0.00 | 0.10 | 0.00 | 0.10 |
| 0 | All | 0.00 | 0.10 | 0.00 | 0.10 |
| 1 | Live | 0.10 | 0.10 | 0.10 | 0.10 |
| 1 | Alternating | 0.10 | 0.10 | 0.10 | 0.10 |
| 1 | All | 0.10 | 0.10 | 0.10 | 0.10 |
| 32 | Live | 0.90 | 1.00 | 0.90 | 1.00 |
| 32 | Alternating | 1.90 | 2.10 | 1.20 | 1.30 |
| 32 | All | 2.60 | 2.80 | 1.20 | 1.30 |
| 256 | Live | 12.00 | 16.90 | 12.40 | 17.10 |
| 256 | Alternating | 62.20 | 135.20 | 15.30 | 30.70 |
| 256 | All | 107.70 | 171.70 | 14.30 | 25.30 |
| 1024 | Live | 79.20 | 113.50 | 79.00 | 110.50 |
| 1024 | Alternating | 1195.40 | 1617.10 | 91.60 | 144.10 |
| 1024 | All | 2198.30 | 3039.10 | 86.60 | 138.30 |

The separate release fixture includes 16 simultaneous timers and tweens alongside
the existing scripted workload. Over 720 ticks, simulation, play camera and reused
presentation frames allocated zero bytes. Owned snapshots allocate separately.
Three runs produced the same final state hash
`cb1f1863f2565ab279995d63a4ca10ea186b70a2470ceaa6435fd0b84468755c`.
