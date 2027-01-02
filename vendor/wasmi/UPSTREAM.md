# Wasmi

MIR vendors [wasmi 0.47.2](https://crates.io/crates/wasmi/0.47.2) by Robin Freyler
under MIT or Apache-2.0. The crate archive has SHA-256
`ee6af0b25ed89e2a797c714590a216ce05ce936a087083b35b462ce2b570eca7`
and records [revision 852223a](https://github.com/wasmi-labs/wasmi/tree/852223aee0503646a45a89866de6f348e02d15a4/crates/wasmi).
License texts are in MIR's third-party notices.

- `Engine::prepare_stack` caches one stack and reserves its value and call
  frames to the configured limits before synchronous gameplay.
- `Error` stores its kind inline. Only the recursive resumable host error
  needs indirection. Ordinary host errors retain resumable semantics.
- `Error::abort` delivers a deliberately non-resumable host rejection directly
  to the caller. MIR reuses its typed payload after recording the diagnostic.
- MIR retains the library sources, normalizes trailing whitespace in three
  test fixtures and omits the standalone benches, integration tests, lockfile
  and development dependencies.
