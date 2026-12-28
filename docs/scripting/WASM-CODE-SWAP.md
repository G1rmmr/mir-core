# Wasm code replacement experiment

**Decision: keep replacement out of normal hot reload.** A state transfer can
be defined for a known pair of modules. The VM cannot infer what a number,
memory offset or mutable global means in a new program. A normal development
session should restart on a code change. To compare versions from tick zero,
use the same input history with `mir replay diff before.json after.json inputs.json`.
For a new run use `mir run my-game --headless --inputs inputs.json --input-end stop`
with the appropriate tick limit. A replay under changed code may diverge.

## Scope and transaction

Run `cargo test --locked -p mir-engine --lib code_swap -- --nocapture`.
The test builds two real Wasmtime modules in the shooter fixture. It covers
the active and cached scenes, with two reserved prefab rows in each, including
one live projectile. The jump input creates that projectile. Both versions
use MIR v2 entity callbacks and the v1 state imports. The host validates
signatures at instantiation. The experiment requires matching lifecycle
exports, no system callback or random stream, and identical scene order,
script paths and row layout. Only these fixture modules are in scope.

The host explicitly authorizes counter schema 1 to 2. Slot 0 holds finite
nonnegative whole ticks and moves to slot 3. The new callback increments
by two instead of one. Slot 7 is scratch and must be zero immediately after
transfer. The new memory contains its own marker, checked by the callback.
Globals, guest memory, host handles and pending commands are never imported.
Each fresh VM keeps its own reset image for future spawns.

At a tick boundary the test prepares a separate runtime and stages every
row before swapping any live VM. A mismatched schema, path or lifecycle
callback rejects the candidate. The last standby row fails after the live
counter has been staged. The old checkpoint and subsequent old-code ticks
must remain valid. A successful run is repeated from the same input history
and switch tick and the final checkpoint hashes must match. The test also
enters the cached scene and spawns again. Restart and input replay are tested
as independent fallback paths.

This test does not change the runtime catalog, persistent carry buffers,
scene rebuilds, editor or player protocol. Production adoption would need a
module-bound schema, stable identity across reordered scenes and instances,
a policy for persistent entities and a way to update every future load.
It would also need a rollback policy for a new callback that traps *after*
publication. Network synchronization and verified recordings are excluded.

## Measurement

`allocation-counter` observes Rust allocator calls on the test thread.
The prepare phase includes building a second runtime. Counts exclude other
threads, Wasmtime virtual memory reservations and OS allocations. Four
one-page instances add 256 KiB of logical guest memory during staging plus
reset images and host structures. The fixture transfers four f64 values
(32 bytes). This is not a process peak memory measurement.

One Windows x64 run with Rust 1.100.1 and the default engine features
(base ec056bd, test profile, Wasmtime) gave the following results. Preparation
costs may vary with the allocator, dependency versions and thread scheduling.

| Phase | Allocation calls | Total bytes allocated | Peak net bytes |
| --- | ---: | ---: | ---: |
| Before, 60 ticks | 0 | 0 | 0 |
| Prepare revised runtime | 11,697 | 5,920,912 | 3,739,709 |
| Check, transfer and commit | 0 | 0 | 0 |
| After, 60 ticks | 0 | 0 | 0 |

The candidate retained 3,635,574 counted bytes at the end of preparation.
Dropping the old runtime is outside the measured commit. The test asserts
zero calls in the two tick windows and transaction, and prints preparation
costs without treating this sample as a fixed budget.
