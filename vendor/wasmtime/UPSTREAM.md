# Wasmtime

MIR vendors [wasmtime 51.0.2](https://crates.io/crates/wasmtime/51.0.2)
by the Wasmtime Project Developers under Apache-2.0 WITH LLVM-exception.
The published crate archive has SHA-256
`165b619af78c258e1b1b33c3699ec415d04ca6ef99de1c917b624cb67192b21b`.
The crate records [upstream commit 64d947f](https://github.com/bytecodealliance/wasmtime/tree/64d947f7a7e9d4f7e57514242653738f63d19dce/crates/wasmtime).

MIR adds `TypedFunc::call_compact` for synchronous native script calls.
It returns guest trap codes directly when diagnostic context is disabled.
Host errors and traps with captured diagnostic context keep the outer error
path. Ordinary calls retain the upstream result type.

- `src/runtime/func/typed.rs` and `src/runtime/func.rs` select how to deliver
  a trap at the typed call boundary.
- `src/runtime/vm/traphandlers.rs`, `src/runtime/vm/libcalls.rs` and
  `src/runtime/trap.rs` pass the trap through the activation's unwind slot
  without a separate heap box.

The saved activation context in `traphandlers.rs` carries the non-null
invariant of the caller's mutable reference. In
`src/runtime/vm/stack_switching/stack/unix.rs`, zero-capacity GC payloads
are represented by `None` without constructing a nullable write target.

The local manifest omits the upstream integration tests and development
dependencies. MIR keeps the published library, build script, README,
original manifest, upstream revision record and license. The crate's own
lockfile, regression fixtures and integration tests are excluded.
