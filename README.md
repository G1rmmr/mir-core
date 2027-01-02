<p align="left">
  <img src=".github/assets/mir-engine-header.gif" alt="MIR Engine" width="880">
</p>

<p align="left">
  <a href="https://github.com/G1rmmr/mir-core/actions/workflows/public-core.yml"><img src="https://github.com/G1rmmr/mir-core/actions/workflows/public-core.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/G1rmmr/mir-core/releases/latest"><img src="https://img.shields.io/github/v/release/G1rmmr/mir-core?sort=semver" alt="Release"></a>
</p>

MIR Engine is a game engine written in Rust. MIR stands for Maker Identity Rendering:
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

### Install the SDK (no Git or existing Rust required)

Download and review `install.ps1` (Windows x64) or `install.sh` (Linux x64 and macOS
Apple Silicon) from the [matching release](https://github.com/G1rmmr/mir-core/releases).

#### Optional provenance check before installation

For a release with `release-manifest.json`, download that file, `SHA256SUMS` and
your installer from the same release. With a current authenticated
[GitHub CLI](https://cli.github.com/manual/gh_attestation_verify), verify each
download. For example, run these commands for Linux or macOS. On Windows,
substitute `./install.ps1` for `./install.sh`.

```sh
gh attestation verify ./release-manifest.json --repo G1rmmr/mir-core --signer-workflow G1rmmr/mir-core/.github/workflows/release.yml --deny-self-hosted-runners
gh attestation verify ./SHA256SUMS --repo G1rmmr/mir-core --signer-workflow G1rmmr/mir-core/.github/workflows/release.yml --deny-self-hosted-runners
gh attestation verify ./install.sh --repo G1rmmr/mir-core --signer-workflow G1rmmr/mir-core/.github/workflows/release.yml --deny-self-hosted-runners
```

Check that `tag`, `tag_object` and `build_commit` in the verified manifest match
the intended signed tag, its annotated tag object and the commit it points to.
Compare the installer's SHA-256 with its manifest entry and `SHA256SUMS`.
Use `sha256sum`, `shasum -a 256` or `Get-FileHash -Algorithm SHA256`. For a
standalone CLI, player or web asset, repeat the same checks for that file.

- A tag push uses `refs/tags/vX.Y.Z` and the same commit for `workflow_sha`
  and `build_commit`.
- A recovery run uses `refs/heads/main`. Its `workflow_sha` identifies the
  corrected workflow. The SDK still comes from the signed `build_commit`.
  To enforce the run identity, add `--source-ref <workflow_ref>` and
  `--source-digest <workflow_sha>` from the verified manifest to each command.

Stop before running any file if verification fails or the identities or hashes
disagree. Provenance identifies the build source and workflow. It cannot guarantee
safe code. For older releases without attestations or systems without `gh`, the
existing checksum path remains available. Compare your installer with the matching
`SHA256SUMS` before running it and pin the same version when installing.

#### Run the reviewed installer

```powershell
powershell -NoProfile -File .\install.ps1
```

```sh
bash install.sh
```

The installer defaults to its own release version. It verifies release asset
SHA-256 hashes, installs prebuilt MIR tools and
the matching WASM compiler into a versioned user-owned directory, and prints the
command and PATH for the current shell. It does not change global Rust or require
Git, Cargo projects, MSVC or a native C compiler. Review OS execution-policy prompts
and use a supported system; Linux binaries require the release's compatible glibc
and native runtime libraries (on Ubuntu: `libasound2t64 libudev1 libvulkan1` and a
working graphics driver). On supported Ubuntu/Debian systems, explicitly pass
`--install-system-deps` to install the required runtime packages via sudo/apt.
The installer does not install system drivers or change
firewall/security settings. On Windows, use a trusted, locally reviewed script in
accordance with your normal PowerShell execution policy.

The native Player requires DX12 or Vulkan on Windows, Vulkan on Linux, and
Metal on macOS.

Use `--version vX.Y.Z` / `-Version vX.Y.Z` to select a release, or
`--no-toolchain` / `-NoToolchain` if you only need prebuilt tools and already manage
Rust yourself. Installed versions remain separate; repeat installation checks the
existing files rather than overwriting them. Use a new prefix if you need to replace
a damaged installation. No Git credentials or private machine configuration are used.

After adding the printed `bin` directory to your shell PATH:

```sh
mir new my-game
mir build my-game
mir run my-game --headless --ticks 120
mir run my-game
```

Native export for the current platform uses the installed adjacent player; web
export uses the bundled browser runtime when available. Other native targets still
need their matching release template. An exported game needs no Rust compiler.
Game package builds use a destination-specific lock in the OS temporary directory
without requiring a shared MIR-owned subdirectory. Do not remove locks during
a build or publish concurrently with older MIR versions. Use one verification
account and a consistent OS temp directory for any given shared output.

### Build from source

You need Rust 1.100.1 with the `wasm32-unknown-unknown` target. On Ubuntu, also install
`libasound2-dev libudev-dev pkg-config`.

```sh
cargo build --locked --release -p mir-cli -p mir-player
export PATH="$PWD/target/release:$PATH"

mir new my-game                       # templates: starter-2d (default), platformer-2d, empty
mir check my-game
mir check my-game --json              # structured source diagnostics
mir ide my-game                       # rust-analyzer project configuration
mir dev my-game                       # keep a development player open across saved edits
mir build my-game --report --json      # package dependencies and budget report
mir run my-game                       # opens a window
mir run my-game --headless --ticks 600

mir replay examples/pressure-plate-room examples/pressure-plate-room/replay.json
mir export my-game --target linux -o dist --template target/release/mir-player
```

For editor-less Rust development, install rust-analyzer and Rust's `rust-src`
component for the MIR compiler toolchain. `mir ide` produces a standalone
`rust-project.json` graph for the embedded game SDK and the actual Wasm target.
It never replaces an existing configuration: when it differs, the command
prints an alternative configuration under `.mir/ide/`. Link that path using
rust-analyzer's `linkedProjects` setting to use the updated graph.

`mir check --json` writes a JSON object to stdout with `schema_version`,
`ok`, `project` and `diagnostics`. Diagnostics contain a severity, code,
project-relative file, entity UUID(s) when known, and one-based line and
column ranges when the compiler or reader can locate them. Unknown positions
are null. The process exits unsuccessfully on errors; warnings do not fail
the check. Plain `mir check` still uses its original text output.

For browser development, run `scripts/build-web.sh` and then
`mir dev my-game --web --runtime target/mir-web-player`. If the distribution
includes a sibling `web` directory next to `bin`, omit `--runtime`. Open the
printed loopback URL. The page waits for a successful web export and checks
for a new generation every 350 ms. A failed edit leaves the previous game
running. Each new generation reloads the whole page and resets game state.
Only the current export is served. Use Ctrl+C to stop the server. After
replacing runtime files, restart the command. Live inspection, player overrides
and frame tracing require the native player.

For native development, `mir dev` watches the project source directories, debounces
saves, and keeps the last successful game while an invalid edit is being fixed.
A successful source change restarts the game state inside the existing player
window; state-preserving hot reload is a separate feature. Close the player to
end the session. A cleanup process removes the temporary packages when the
`mir dev` process exits, including if that process is forcibly terminated.
The development player closes when it detects that the session folder is gone.
Use `mir dev my-game --mcp --allow scripts,build,run` when
starting an MCP stdio client alongside the watcher: both paths use one project
lock and revision. An external edit that conflicts with an unsaved recovery
draft is refused; end the session before resolving such a draft. Normal
`mir run` and exported games do not watch files.

### Inspect a development player

Build the development tools with `cargo build --locked -p mir-cli -p mir-player --features live-inspect,render-profiling`.
Use a default player build for distribution. Start `mir dev my-game --inspect` and
run the printed `mir inspect <session-dir>` command in a second terminal. Add
`--entity <uuid> --watch` for JSON lines every 200 ms. Each sample includes
the session UUID, active package generation as `revision`, tick, pause state,
entity data and up to 256 recent events. A missing UUID returns `removed: true`.
Reconnect by rerunning the command. A timed-out control may have executed.
Inspect the current state before sending another command.

Start with `--inspect --control` to enable pause, step, resume and event breaks.
Pass the observed revision with every control, for example
`mir inspect <session-dir> --revision 1 --action break --event goal_reached`.
Step schedules one tick while paused. Inspect again to see the result.
With `--mcp`, use the `live` tool with the same fields for the native player.
The `debug` tool has a separate headless world. In inspection mode `--control`
also enables the regular editing tools. Project saves require the separate
`--save-project` flag. Existing script, build and run permissions still apply.
Keep the session directory private.

### Replay a test scenario

Run `mir test my-game checks.json --output results`. Paths in the JSON are
relative to the scenario file. Use a nonempty MIR input recording. It loops
until the last check. Checks run after each specified tick in ascending order
(1–36000). Each check can assert an active entity count, exact game variables
by UUID, an event on that tick, or a PNG. For example:

```json
{
  "inputs": "replay.json",
  "checks": [
    {"tick": 1, "entities": 2},
    {"tick": 15, "baseline": "frame-15.png"},
    {"tick": 60, "event": "goal_reached", "variables": {"00000000-0000-0000-0000-000000000001": 1}}
  ],
  "tolerance": {"macos/Metal": 2, "windows/Dx12": 3}
}
```

Logical assertions run headlessly. PNG checks launch a native player with the
same package and input bytes. Pass `--player <path>` to choose the executable.
The output directory contains a unique run folder with the renderer, baseline,
actual and absolute difference PNGs. The maximum RGBA channel error must be
within the OS/backend tolerance, then the OS fallback, then zero. Missing GPU
evidence is unverified. Mismatches and unverified runs exit nonzero. Recording
and checkpoint switches are intentionally unavailable in this command.

### Measure saved changes

Use `mir dev my-game --trace trace.json` with a new file outside watched
source directories. Open it in Perfetto. Durations use microseconds. The
timeline starts at the most recent changed file modification time when
available, otherwise at detection. For file saves, the `save` event includes
`args.detection` with the time before the scan (`wait_us`), the source
scan (`scan_us`) and session lock and reload checks (`refresh_us`).
The trace writer publishes cumulative snapshots in the background and
drains pending events on normal exit.

Native file notifications wake the coordinator. It verifies two matching
snapshots 25 ms apart, then signals the player over a private pipe only
after the complete package and generation marker are published. Both
processes recheck the filesystem every 200 ms if a notification is lost.
If the native watcher cannot start, the coordinator polls every 25–200 ms
for two seconds after a change. Expensive scans lengthen the delay.
Idle sessions return to the 200 ms interval.
On Windows, when native notifications are available, unchanged files are
checked by metadata on quiet polls to reduce conflicts with atomic saves.
The coordinator checks contents on every notification, every tenth quiet
poll, and before publication.
The detect interval includes the stability wait. The published interval
ends when the player begins reading the package. A player that observes
the marker before the publish call returns has zero handoff delay. In this
case the published event retains the return timestamp in `args.publish_return_us`.
The player reports package decode, resource preparation where applicable and
the first presented frame. With render profiling enabled, the frame number,
CPU upload and submit times are attached. These are host timestamps.
The summary groups successful presentations by file extension, batch,
startup or edit/deletion. Cache hit rate counts explicit compiler reuse flags.
A null rate means no reuse decisions were reported. Failed and superseded
generations are excluded from median and nearest-rank p95.

`mir build --report` lists dependencies and cache reuse alongside actual package
budgets. Add `--json` for machine-readable output. Authored pixels, packed pixels,
embedded PNG bytes, the 8 MiB project document, and portable output bytes have
separate budgets. A plain project JSON output uses the document's 8 MiB limit,
while an asset package has a 64 MiB output limit. The report also shows the
selected project entity capacity and this engine build's ceiling.

### Verify regional exports

For scenes saved with `ProjectSession::save_with_regions`, `mir build` and
`mir export` also publish `regions/<SHA-256 of the game file>/`. Ship that
directory beside the matching game data or Windows executable when distributing
the regional data. For Linux and macOS it is already inside the TAR. After
unpacking, run `mir verify-regions path/to/game.json` (or supply the actual
`game.mir` or EXE). This checks the release index, each scene manifest and
every referenced block. A missing or damaged file fails verification.

Existing players still load the original package with the same size limits.
The companion contains authored geometry and references for regional tools.
It does not enable runtime world streaming. Only the current generation's
blocks are copied from the project's incremental build cache. Earlier output
generations remain available for rollback. Keep the matching companion with
a regional patch and use a fresh output directory for a clean distribution.

In `mir dev`, same-size standalone PNGs and replacement font bytes can
refresh render resources without replacing the running world. For editing an
imported texture directly, place its editable PNG at
`assets/dev/<texture UUID>.png`; this overrides the logical texture only in
the development preview. Remove the alias to return to the saved texture.
The manifest, immutable texture store and ordinary builds are not changed.
Numeric game variables named `tuning_*` explicitly opt in to replacing their
current value when their initial value is edited (scripts may read these
for speed or cooldown). Other variables, positions and game progress stay
unchanged. Arbitrary code, atlas, size, physics or structural edits restart
the game in the same window, with a reason logged; a failed build retains the
last good world. This is not supported for recordings or checkpoints.

For deterministic `mir replay` and `mir run --headless`, set `--input-end stop`
to stop when recorded input ends, `--input-end neutral` to continue with neutral
input, or `--input-end loop` to repeat the recording. CLI playback defaults to
`loop` for compatibility, while MCP `run` defaults to `neutral`; use its
`input_end` parameter to choose the same policy. Both report the actual ticks
completed. MCP also reports the effective policy. An explicitly selected CLI
policy is reported on stderr; a default CLI invocation preserves both legacy
stdout and stderr.
With an explicit policy an empty recording stops at tick zero under `stop`,
or supplies neutral input under `neutral` and `loop`.

Compare two revisions by playing the same recording from each start scene:

```sh
mir replay diff before.json after.json replay.json --entity Bullet --variable Score --json
```

This is fresh playback, not checkpoint restoration. It samples tick zero and
every completed tick, reports the first differing hash, scene, bound input,
event batch, selected entity state/count and variable value independently,
and exits nonzero on a difference. Repeat `--entity` or `--variable` to select
more names or UUIDs. Results include package fingerprints, mappings and the
effective input-end policy; an equal final hash does not erase an earlier
difference. Sampling is outside the runtime fixed step.


`--target` takes `windows`, `linux`, `macos` or `web`. Windows exports are one EXE. Linux
and macOS exports are a TAR with `Game/mir-game` or `Game.app` inside. Every export ships
`THIRD-PARTY-NOTICES.txt`. Web exports need the runtime from `scripts/build-web.sh`
(`--runtime <dir>`). `mir --help` lists the rest.

Each [release](https://github.com/G1rmmr/mir-core/releases) has the `mir` command and player
templates for Windows x64, Linux x64 and macOS Apple Silicon, with `SHA256SUMS`. To export
for another platform, pass its `mir-player-*` file as `--template`.

### Try automatic native player selection

Build two players on the target host in a new directory. Both retain native audio
and preallocated runtime storage. The effects player also has post-processing.
The trial directory is separate from the published release assets.

```sh
python3 scripts/player_profiles.py target/trial/player-templates
mir export my-game --target macos -o dist --template target/trial/player-templates
```

Use the matching target on Windows or Linux. The CLI also discovers a catalog
beside the command or in its adjacent `player-templates` directory. It checks the
target, SDK version, byte count, SHA-256, executable markers and package
requirements, then chooses the smallest compatible file with profile ID as
the tie-breaker. A button that can enable Bloom requires the effects player
even if Bloom starts off. A single file passed to `--template` is checked
directly. Use only trusted SDKs. File hashes do not authenticate the publisher.

To compare local builds on the same GPU, build the example with
`mir build examples/pressure-plate-room -o target/trial/room.json` and run

```sh
python3 scripts/compare_player_profiles.py target/trial/player-templates/player-profiles-macos-arm64.json \
  target/trial/room.json examples/pressure-plate-room/replay.json --frames 245
```

This runs both executables and compares fixed-tick traces and the final 640×360
RGBA frame. Renderer setup includes device creation and texture loading through
the first GPU wait. The comparison records each player's peak resident memory
with macOS time, GNU time on Linux, or the Windows process peak working set.
Total bytes count the player and game data before packaging.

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
| [`ashwater-spillway`](examples/ashwater-spillway) | Platformer: physics props, joints, water, plates, animation, lights, replay |
| [`nightwatch-harbour`](examples/nightwatch-harbour) | Textures, sound, particles, lighting and post effects |
| [`twin-orbit`](examples/twin-orbit) | Scripts, local co-op, mouse and gamepad |
| [`top-down-shooter`](examples/top-down-shooter) | Prefabs spawned at runtime |
| [`pressure-plate-room-network`](examples/pressure-plate-room-network) | Two players over the network |
| [`headless-runner`](examples/headless-runner) | `mir-engine` from Rust |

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
