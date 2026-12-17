# CPAL

MIR vendors [cpal 0.15.3](https://crates.io/crates/cpal/0.15.3) under Apache-2.0.
The published archive has SHA-256 `873dab07c8f743075e57f524c583985fbaf745602acbe916a01539364369a779`.
The release records [upstream commit ac6cbb2](https://github.com/RustAudio/cpal/tree/ac6cbb2ba55e61665a35ab88ae136a83380d1354).

In `src/host/wasapi/stream.rs`, MIR passes `Threading::GetCurrentThread()` to
`SetThreadPriority` and removes the unused thread ID and handle import.
Windows expects a thread handle. Casting a numeric thread ID can raise
`STATUS_INVALID_HANDLE` when the WASAPI worker starts. The requested priority
remains `THREAD_PRIORITY_TIME_CRITICAL`.

MIR keeps the library sources, build script and license. The local manifest
omits references to the README, examples and development dependencies excluded
from this copy. The library's dependencies and features are unchanged.

Two rustdoc lines in src/lib.rs have trailing spaces removed.
