# Native player allocation audit coverage

Baseline e09dde39ec7a261822bdac1ea058b45a5b392edb. The controls in
[tests.rs](../apps/mir-player/src/allocation_audit/tests.rs) exercise the
player allocator independently of a game or device. Run the in-tree test with

```sh
cargo test --locked -j 4 -p mir-player --features allocation-audit --bin mir-player --test allocation_controls -- allocator_controls --nocapture
cargo test --locked -j 4 -p mir-player --features allocation-audit --test allocation_controls -- gpu_allocator_controls --ignored --exact --nocapture
```

Each child starts with fresh counters. The clean child makes requests before
start and after finish only. Each positive child adds one 37-byte box during
measurement or creates a 37-byte owned error message. A positive result requires one call, 37 bytes in the expected
bucket and rejection by finish. The worker is already running when the audit
starts and is released only after it ends.

| Path | What the counter observes | What remains unverified |
| --- | --- | --- |
| Loading and shutdown | start follows renderer setup, IME sync and damaged-save reporting. finish follows the event loop and GPU wait. Requests outside the interval are excluded. | Later worker completion, audio teardown and player destruction |
| Simulation | Tick, restart and transition share a scope classified after the step. | Game-specific paths and failure messages |
| Between ticks | Unscoped requests reach other without incrementing sample count. | Attribution to a specific callback or cache miss |
| Worker during a tick | Other receives the request. The initiating thread's tick sample stays empty. | Actual scheduler and streaming job lifetime |
| Presentation, render, audio | Each caller scope counts Rust requests on that thread. | Audio callbacks, native heaps and device output |
| Save and restore | Separate caller scopes count Rust requests. | Filesystem failure and deferred I/O |
| Wasm | The native VM counts explicit guest heap requests and successful increases to exported linear memory independently. | Uninstrumented allocators, unexported memory, browser Wasmi |
| GPU | The player reports startup and postload resource requests separately and rejects postload requests. The offscreen control creates one 256-byte buffer after the baseline. | Other resource types, backend-specific driver allocations and device memory consumption |

The simulation fixtures in [ci-allocations.sh](../scripts/ci-allocations.sh)
use deltas around selected operations in runtime_allocations. Those deltas
cannot certify the whole interval covered by the player. A missing probe or
a skipped scenario is unmeasured. Never infer a zero from it.

## Interpreting the controls

The player samples the process-wide Wasmtime counters at initial load and
after the final render wait. The native audit build accepts the optional
`mir_audit_v1.heap_request(i32)` import. An instrumented guest allocator calls
it once per allocation or reallocation with the requested unsigned byte size.
The import is for test modules only. Standard builds do not link it. The
presence of the import does not prove all allocator sites call it.

[The Wasm control](../apps/mir-player/tests/allocation_controls.rs) runs one
tick per module. A guest bump allocator reserves and writes into 37 bytes
within an existing page. A second guest grows by one 65,536-byte page with
no heap call. Failed growth adds no bytes. An opaque guest grows memory
without the hook or export and must produce both coverage warnings.
Two additional controls remove only the hook or only the export.
Growth is the size delta per callback, including callbacks that trap,
plus successful growth while carrying state. Multiple grows in one callback
are aggregated. A positive count fails verification. A missing baseline or
any callback without a heap hook or exported `memory` also fails
`--verify-no-allocations`, even when every observed count is zero.
This includes ordinary SDK scripts that do not import the audit hook.
A run with no guest activity is marked `not_exercised` and may still pass
the checks for other subsystems. It provides no Wasm coverage.

The Linux native CI job runs the Rust and Wasmtime controls plus the
offscreen buffer control on software Vulkan after the ordinary export smoke
test. This keeps the instrumented player out of the exported example.

The GPU control uses the same HAL probe as the player. Record the adapter
and backend from its output. Other counters can move along with buffers.
No adapter means no GPU result. Software adapters are separate evidence.

The owned error, cold cache and final wait controls test attribution with
synthetic operations. Follow up on the real diagnostic formatting in
`runtime/schedule.rs::finish_event_budgets` and decoding, Arc creation and
prefetch in `render/tile_stream.rs::TileStream::decode`. The control does
not certify these paths as allocation-free.

## Shutdown coverage gap

The final wait drains GPU work. The Rust audit then stops accepting requests
and waits only for allocator hooks already recording. It does not wait for
all producers to exit. The tile prefetch worker in `render/tile_stream.rs`
can still decode a PNG. Its thread handle is detached and dropping the queue
owner signals closure without joining the worker. The audio output stream in
`audio.rs` also outlives the measurement window. Its late callbacks and
teardown may request memory after recording ends.

Treat both paths as **unmeasured after the fence**. A successful exit covers
the observed window only. Before certifying shutdown, establish a worker
completion barrier and audio quiescence, then inject one request on each
path during teardown. The synthetic final wait does not exercise either.

## Windows x64 verification

Rust 1.100.1, working changes on the baseline above, locked dependencies,
`CARGO_INCREMENTAL=0`, `CARGO_PROFILE_TEST_DEBUG=0`. The in-tree player
test passed with 14 children. The clean run counted no Rust requests
and each of the 13 positive runs rejected exactly one 37-byte request.
The initial five Wasmtime cases matched the expected deltas, including the
two missing coverage markers for the opaque module. This Windows run
predates the stricter failure rule and the two single-gap cases.

The compiled integration test was run with `gpu_allocator_controls
--ignored --exact --nocapture` on an NVIDIA GeForce RTX 4060 Laptop GPU.
Both `WGPU_BACKEND=dx12` and `WGPU_BACKEND=vulkan` showed no requests
immediately after the baseline and exactly one additional buffer request
after creation. This was offscreen, with no player window. Other operating
systems and interactive presentation have not been verified here.

## macOS arm64 verification

On macOS 26.7.3 with Rust 1.100.1 and an Apple M4, both commands above
passed with the updated coverage checks. The Rust control ran 14 children.
The Wasmtime control exercised the clean, heap, growth, refused growth,
unhooked, unexported and opaque cases. A missing hook or missing export
now rejects the audit even in isolation. With `WGPU_BACKEND=metal`, the
offscreen counter started at zero and detected one buffer creation.
This verifies the instrumented window only. Late audio and prefetch work
remain outside it.
