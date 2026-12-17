<p align="center">
  <img src=".github/assets/mir-engine-header.gif" alt="MIR Engine" width="880">
</p>

<p align="center">
  <a href="https://github.com/G1rmmr/mir-core/actions/workflows/public-core.yml"><img src="https://github.com/G1rmmr/mir-core/actions/workflows/public-core.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/G1rmmr/mir-core/releases/latest"><img src="https://img.shields.io/github/v/release/G1rmmr/mir-core?sort=semver" alt="Release"></a>
  <img src="https://img.shields.io/badge/rust-1.100%2B-orange" alt="Rust 1.100+">
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue" alt="License: MIT OR Apache-2.0"></a>
</p>

MIR Engine is a 2D game engine written in Rust. MIR stands for Maker Identity Rendering:
the game shows who made it.

This repository is the open-source core. The editor is a separate product; you don't need
it. The `mir` command creates, checks, builds, runs, replays and exports games on its own.

- **Deterministic.** The same game package and the same input recording always produce the
  same state hash.
- **No allocations per tick.** A loaded scene doesn't allocate during fixed simulation ticks.
- **Rust game scripts.** Scripts compile to WebAssembly and run in both the native and web
  players.

CI checks the first two on every push.

## Quick start

You need Rust 1.100.1 with the `wasm32-unknown-unknown` target. On Ubuntu, also install
`libasound2-dev libudev-dev pkg-config`.

```sh
cargo build --locked --release -p mir-cli -p mir-player
export PATH="$PWD/target/release:$PATH"

mir new my-game                       # templates: starter-2d (default), platformer-2d, empty
mir check my-game
mir run my-game                       # opens a window
mir run my-game --headless --ticks 600

mir replay examples/pressure-plate-room examples/pressure-plate-room/replay.json
mir export my-game --target linux -o dist --template target/release/mir-player
```

`--target` takes `windows`, `linux`, `macos` or `web`. Windows exports are one EXE. Linux
and macOS exports are a TAR with `Game/mir-game` or `Game.app` inside. Every export ships
`THIRD-PARTY-NOTICES.txt`. Web exports need the runtime from `scripts/build-web.sh`
(`--runtime <dir>`). `mir --help` lists the rest.

Each [release](https://github.com/G1rmmr/mir-core/releases) has the `mir` command and player
templates for Windows x64, Linux x64 and macOS Apple Silicon, with `SHA256SUMS`. To export
for another platform, pass its `mir-player-*` file as `--template`.

The scripting API is in [docs/scripting/API.md](docs/scripting/API.md) (Korean for now).

## Crates

| Crate | What it does |
| --- | --- |
| [`mir-engine`](crates/mir-engine) | Scene model, package format, fixed-tick runtime, physics, script hosts, rendering, audio |
| [`mir-script`](crates/mir-script) | `no_std` SDK for game scripts |
| [`mir-editor-core`](crates/mir-editor-core) | Validated edits, revisions, undo and redo, with no UI |
| [`mir-compiler`](crates/mir-compiler) | Bakes scenes into game packages |
| [`mir-project`](crates/mir-project) | Project folders, save journal, assets, script builds, export |
| [`mir-mcp-core`](crates/mir-mcp-core) | MCP tools and a headless MCP server |
| [`mir-cli`](apps/mir-cli) | The `mir` command |
| [`mir-player`](apps/mir-player) | Native player, also the template for exported games |
| [`mir-server`](apps/mir-server) | Headless authority server and replay |
| [`mir-web-runtime`](apps/mir-web-runtime) | Browser player |

`vendor/` holds wgpu, Rapier, parry, cpal and rayon-core with small patches. Each folder's
`UPSTREAM.md` lists the changes.

To use only the engine from your own program, see
[`examples/headless-runner`](examples/headless-runner). It depends on `mir-engine` alone
and prints the same state hash as `mir replay`.

## Examples

| Folder | Shows |
| --- | --- |
| [`pressure-plate-room`](examples/pressure-plate-room) | A plate, a door and an input recording |
| [`pressure-plate-room-network`](examples/pressure-plate-room-network) | The same room for two players |
| [`ashwater-spillway`](examples/ashwater-spillway) | A full platformer level with physics props and water |
| [`nightwatch-harbour`](examples/nightwatch-harbour) | Textures, sound and lighting |
| [`top-down-shooter`](examples/top-down-shooter) | Prefabs spawned at runtime with their own scripts |
| [`twin-orbit`](examples/twin-orbit) | Local co-op with mouse and gamepad aiming |
| [`headless-runner`](examples/headless-runner) | Using `mir-engine` from Rust |

## Platforms

Windows x64, Linux x64 and macOS Apple Silicon are built and tested in CI, which also exports
an example and runs it on each. The web player builds with `scripts/build-web.sh`. MIR is at
0.x, so minor versions can break the API.

## License

The code is yours to use under [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), whichever
you prefer. That covers commercial games, closed-source forks and engine changes you keep to
yourself. [NOTICE](NOTICE) says exactly which files that covers.

Other parts carry their own terms:

| What | License |
| --- | --- |
| Example scenes, art and audio in `examples/` | [CC BY 4.0](examples/LICENSE.md), credit "MIR Engine example content by The MIR Engine Authors" |
| Patched crates in `vendor/` | Their upstream licenses, listed in [NOTICE](NOTICE) |
| Other dependencies | [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) |
| The names "MIR" and "MIR Engine", the logo and the header image | Not licensed. See [TRADEMARKS.md](TRADEMARKS.md) |

Games you make with MIR are yours. Exported games include the notices they need.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Commits need a `Signed-off-by:` line.
