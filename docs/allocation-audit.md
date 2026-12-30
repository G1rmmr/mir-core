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
bucket and rejection by finish. The worker is running before measurement begins. The late controls release it
inside each shutdown step. The error control verifies that a failed render
shutdown still drains audio and closes the counters.

| Path | What the counter observes | What remains unverified |
| --- | --- | --- |
| Loading and shutdown | start follows renderer setup, IME sync and damaged-save reporting. finish follows GPU wait, prefetch join and audio stream shutdown. | Player destruction, driver internals and unrelated process threads |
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

## Shutdown coverage

With allocation-audit enabled, the player waits for GPU submission, closes
the prefetch queue, releases the lock and joins its worker. A decode already
in progress may complete without publishing its result. Replaced queues
also join on drop. The editor stdin debugger is disabled during verification.

Resident and decoder streams close before the counter stops. The player
checks that Rodio no longer accepts a source and that the bus and voice
references were released. Decoder failures persist across scene changes.
A surviving source fails verification even when the allocator count is zero.
A failed render shutdown still runs audio shutdown and finishes recording.
This measures Rust requests through the shutdown checks. It does not
certify OS driver cleanup or callbacks after a failed shutdown.

The tile_prefetch line distinguishes a joined worker from a missing one.
mixed_pcm_frames reports the change since recording began. A zero delta
cannot establish playback. Audio-disabled builds report disabled separately.
To run the engine controls as well as the player controls above, use

```sh
cargo test --locked -p mir-engine --features native-audio,render-allocation-audit --lib -- audio::deployed::tests:: render::tile_stream::tests::
```

On Windows x64, isolated probes at shutdown compared allocator calls against
an independent producer-thread counter. A one-pixel PNG published before
queue closure counted 11 requests (28,712 bytes). When closure prevented
publication the decode counted 10 (28,168 bytes). The silent mixer injection
counted one 37-byte request. The clean bus counted zero. A separate silent
output stream mixed frames and stopped without a new Rust allocation.
These are controlled schedules and do not establish production frequency.

## Earlier Windows x64 verification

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

## Earlier macOS arm64 verification

On macOS 26.7.3 with Rust 1.100.1 and an Apple M4, both commands above
passed with the updated coverage checks. The Rust control ran 14 children.
The Wasmtime control exercised the clean, heap, growth, refused growth,
unhooked, unexported and opaque cases. A missing hook or missing export
now rejects the audit even in isolation. With `WGPU_BACKEND=metal`, the
offscreen counter started at zero and detected one buffer creation.
These measurements predate the shutdown changes. Repeat on Metal and
CoreAudio before claiming macOS shutdown coverage.
