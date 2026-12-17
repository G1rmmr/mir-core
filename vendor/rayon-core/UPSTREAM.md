# Rayon Core

MIR vendors the crates.io release `rayon-core` 1.13.0 under MIT OR Apache-2.0. The archive SHA-256 is `22e18b0f0062d30d4230b2e85ff77fdfe4326feb054b9783a3460d8435c8ab91`.

MIR changes one function. `Sleep::new` in `src/sleep/mod.rs` locks each worker's sleep mutex once and signals its condition variable once while the pool is built. On pthread targets such as macOS, `std::sync::Mutex` and `std::sync::Condvar` allocate their OS object on first use (64 and 48 bytes). Upstream creates them when a worker first goes to sleep or is first woken. A new worker spins for 32 rounds before its first sleep, so on a busy machine that first sleep could fall into the first game ticks after a scene load and allocate there. With the change the objects exist before `ThreadPoolBuilder::build` returns. Scheduling, job order and physics results are unchanged. On futex and SRWLOCK targets (Linux, Windows) the extra lock and signal do not allocate.

The `Cargo.lock` file, `Cargo.toml.orig` and `.cargo_vcs_info.json` of the release are left out.

[Upstream repository](https://github.com/rayon-rs/rayon)
