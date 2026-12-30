# CLI compatibility at the 1B baseline

[Issue #69](https://github.com/G1rmmr/mir-core/issues/69) tracks the full
compatibility matrix. This probe covers discovery, argument rejection and temporary projects
on Windows x64 (build 26300). Both binaries advertise the same version, so a
version string alone cannot select the right command set.

## Reproduce

Use the [v0.8.8 release](https://github.com/G1rmmr/mir-core/releases/tag/v0.8.8)
at `3efbeee48a6cdc3376c09765f86cbfb0acb479bd`. Check the Windows x64 CLI
and player against the release's `SHA256SUMS` before installing them as
`mir.exe` and `mir-player.exe` in an empty SDK directory. The checked digests were

- `mir-windows-x64.exe` — `6b0d3c81b8777a7639d7600d7fc66fb3bb052ab44965e76b95aaa73c60ac363e`
- `mir-player-windows-x64.exe` — `31557759f927756f290fded81ba14480dd544c869db95c990cb4d2919118db62`

Set `$core` to a clean development checkout at
`b11ebf5514baf19de310f80905d70a415b1564b6`, `$sdk` to the SDK directory,
and `$target` to an empty build directory. Run from the tree containing
the regression script with Python 3.11 or newer and Rust 1.100.1 MSVC.

```powershell
$env:CARGO_PROFILE_DEV_DEBUG = "0"
cargo +1.100.1 --config 'profile.dev.package.mir-engine.opt-level=0' build --locked --manifest-path "$core/Cargo.toml" --target-dir "$target" -p mir-cli
python scripts/test-cli-compat.py --sdk "$sdk/mir.exe" --dev "$target/debug/mir.exe"
```

The script emits JSON including the actual CLI digests, command names,
development options, sibling executable inventory, arguments and exit codes.
Each binary runs in its own temporary working directory. Only the MCP probe sends input on stdin.
Passing the public SDK for both arguments serves as a negative control.
It must fail because the SDK lacks `test` and `inspect`.

## Scope

The common commands are `new`, `check`, `ide`, `physics`, `build`, `dev`, `run`,
`replay`, `migrate-checkpoint`, `export` and `mcp`. The probe counts
`replay diff` as a subcommand. It checks both `--help` and `--invalid-option`
on all 13 names and on `replay diff`. Supported commands reject both options
with an unknown-option diagnostic followed by global usage. The SDK rejects
`test` and `inspect` as unknown commands. All such failures must return 1
with empty stdout. Top-level `--help` and `--version` must return 0 with empty
stderr. These 30 read-only calls must leave the working directory empty.

The project calls create a starter project and validate check JSON, IDE metadata,
gravity, successful build output and a missing-project failure with no output file.
Three recorded ticks of rightward movement are replayed with a 12-tick ceiling.
For each end policy the project, package, replay diff and headless run must
agree. Stop completes 3 ticks. Neutral and loop complete 12. Each CLI must
create its own project. For comparison the script then uses independent copies
of the original SDK starter so both runs share UUIDs. It compares recording
digests and state hashes across both CLIs within one run. The MCP handshake
must list the same 25 unique names on both builds. Enumeration alone does not
test every tool. The sibling inventory only describes the tested directories.

## Extended regression matrix

| Probe | Public SDK | Development CLI |
| --- | --- | --- |
| Existing project, missing project | Reject overwrite, preserve manifest, return schema 1 JSON with `project_open` for missing input | Same |
| Physics v2 | Save gravity `1,-8`, reject `9999,0`, read back saved value | Same |
| Detached checkpoint | Migrate generation 1, verify envelope and three-tick trace, reject overwrite | Same output digest |
| Windows export | Use adjacent SDK player, check executable and notices, reject missing template | Use same template and match executable bytes, report notice digest separately |
| `dev`, `dev --mcp` | Publish generation 1 to a player fixture, separately start the watcher with MCP stdin closed | Same |
| `dev --web` | Reject unknown option | Start loopback listener, reject simultaneous native tracing |
| `dev --trace` | Reject unknown option without creating a file | Publish generation 1, parse the trace JSON and refuse to replace it |
| `test`, `inspect` | Reject unknown commands | Assert two entities at tick 3, reject disconnected inspection, round-trip revision 7 with a mailbox fixture |

The migration inputs come from the compiler's frozen `identity-baseline`
fixture. Its canonical variant drops the editor grid and flow positions
and resets node positions. The script only writes to temporary copies.
The Windows export is marked unverified if the SDK player is missing or
the host is not Windows. A CLI-only development build does not install
`mir-player` or `mir-server`. The 25-tool MCP interface uses `mir mcp`.
No standalone `mir-mcp` was present in the two tested directories.

The MCP worker can observe EOF before or after the first package is ready.
Both tests supply a short-lived player fixture that checks the package path,
`--dev-session` argument and session directory. The run without MCP must
publish the first generation. The separate MCP run must start the watcher
and exit successfully regardless of scheduling. The web check establishes
listener startup only. The trace and inspection fixtures exercise CLI
protocols without measuring frame latency or rendering a browser frame.

## Extended Windows results

The SDK passed 62 calls and the development CLI passed 67. The process
returned 0. The development executable SHA-256 was
`cec45594f21eb198918e5faa1b3799257103d95801081ab020f7d27fc0d90a47`.
Both CLIs listed the same 25 MCP tools. The migrated checkpoint SHA-256 was
`6a5d4c132d2b57bfe5746ded5407a1eb7f25f6c68e06d4f6908632af5d97d1e2`.

| Shared input or output | Observed SHA-256 or state hash on both CLIs |
| --- | --- |
| Recording | `f17d460fd70f8a12689e9fcb2970eefbf6f94b740d4c897b05608f40eedd08e6` |
| Stop at tick 3 and neutral at tick 12 | `6d2ef3ff096c2354cf3e3c535773525fe68f3d430c028927dc22187998fa8d8a` |
| Loop at tick 12 | `810d034e0a718c304479fa80171ef1c64900f974b925921dfbcf78d88ec0abc6` |
| Windows executable | `544f17ae54c278687f0fed9d89694d9a91864686ee0b38cbf867ae0f54dae85a` |

These starter results describe one run. New project UUIDs can change
the outputs on a subsequent run. The notices differed again, with SHA-256
`cd0d66bf2de9effab1c21238bd3598cd026bf4cde9264992246f61c0a888a9a7`
for the SDK and
`b0f3cf38503ab2087ff676f33373278db7ee074f62f7b86dcb39628abd919f75`
for the development CLI. The export assertion compares executable bytes
and requires each notices file to exist and contain data.

## Earlier Windows discovery results (first 30 calls)

| Source | Commands | Successful help/version | Expected rejections | Total passing |
| --- | ---: | ---: | ---: | ---: |
| Public v0.8.8 | 11 | 2 | 28 | 30 |
| Development b11ebf5 | 13 | 2 | 28 | 30 |

Initial discovery build SHA-256 was
`02ecb2505bb51b31dd82718bee597340c2470e56ed68334ecf3986275837ec11`.
Using the public CLI as the development binary failed at command discovery
as expected. The first difference is the absence of test and inspect.


## Earlier Windows verification with project operations

Both binaries passed all 49 calls each (30 discovery and rejection, 19 project
operations) and returned the same 25 MCP tool names. The development binary
built with incremental compilation disabled had SHA-256
`0138cd6da137dd91ee12522bee6fc9ec99ca76cc0dfe335df1c36da4a8347243`.
At b11ebf5, mir-cli integration tests passed 23 default cases plus 3 explicitly
selected with `--ignored` and the wasm32-unknown-unknown target.

Extract each example from b11ebf5514baf19de310f80905d70a415b1564b6 into a
clean temporary directory. Run check and build with JSON reports. Replay the
project and game.json using the stated recording, tick count and
`--input-end stop`. Check replay diff JSON for a null first_hash_difference.
Also run both with `--headless --ticks 120` and no recording. Both CLIs and
both input formats produced the following identical hashes.

| Example and recording | Ticks | Replay state | 120 ticks without input |
| --- | ---: | --- | --- |
| pressure-plate-room/replay.json | 245 | bb77f443bf4c8b8c60022784f7e9527ec8293ef97708320166151c3182ebb204 | e2a1d26f940dc27e7e5c74b4a70488b6b887722eca998061e35d94c61a5034c5 |
| nightwatch-harbour/profile-inputs.json | 282 | f8e49c288fd1f156594bb608569fa5a9c0146b71d50b5e188c10bd596d3d910a | 08c94002264ab5599eedf28aca42ea7355a84f125ffee7b30d39ca1cf9dbe3a4 |

For one shared starter-2d project named PhaseOne, both Windows exports using
the v0.8.8 player template had identical executable bytes (SHA-256
`896954ac202a33aef1d29ac0e39bf486d7e2c88ff5d0f50e7df4f58d70cf5dc2`).
The accompanying notices were 782810 and 801231 bytes respectively.
This checks file generation only. Review notice contents against the shipped
template before release. Interactive launch, web preview and live tracing
are outside these tests.

## macOS arm64 cross-check

The same probe passed on macOS 26.7.3 using Python 3.14.3 and Rust 1.100.1.
The signed probe revision was `74c0f14aae66dda12359f5baf0052bbede962ecc`.
The development CLI was built from the same pinned development source
above with `cargo build --locked -p mir-cli`, incremental compilation off
and development debug information disabled. The ARM64 release CLI was
checked against the official v0.8.8 SHA256SUMS before running the test.

| CLI | SHA-256 | Calls | Commands | MCP tools |
| --- | --- | ---: | ---: | ---: |
| SDK | `05f56db80ca56fdcb9a9ac7b4fab7b826a27519b55b1f74bd4712ca29304f223` | 61 | 11 | 25 |
| Development | `0c5fd1de7c226ea3ef8899030a01430be795f138b290ae03e15903448a41c0d6` | 66 | 13 | 25 |

Both sides agreed on replay, input digest, checkpoint and tool names.
The Windows-only executable export comparison was skipped on macOS.
