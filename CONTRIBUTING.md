# Contributing to MIR Engine

Thank you for helping. This file covers how to build and test the core, what belongs in
this repository, the license of your contribution and the sign-off every commit needs.

## Build and test

You need Rust 1.100.1 (the minimum supported version is 1.100) with the
`wasm32-unknown-unknown` target, which compiles Rust game scripts:

```sh
rustup toolchain install 1.100.1 --profile minimal
rustup target add wasm32-unknown-unknown --toolchain 1.100.1
```

Ubuntu builds need audio, input and window-system headers. Wayland window titles use
FreeType and Fontconfig through the crossfont backend.

```sh
sudo apt-get install -y libasound2-dev libudev-dev pkg-config libxkbcommon-dev libwayland-dev libfontconfig1-dev libfreetype6-dev
```

The commands below are the ones CI runs (`.github/workflows/public-core.yml`):

```sh
# Build the mir command and the native player.
cargo build --locked -p mir-cli -p mir-player

# Core tests. Rust script tests use MIR_SCRIPT_RUSTC when it is set, otherwise rustc.
export MIR_SCRIPT_RUSTC="$(rustup which rustc)"
cargo test --locked -p mir-script -p mir-engine -p mir-editor-core -p mir-compiler \
  -p mir-project -p mir-cli -p mir-player -p mir-server --features mir-project/test-support

# An example end to end: check, build, replay, export with the player you built, run.
cp -R examples/pressure-plate-room /tmp/plate-room
target/debug/mir check /tmp/plate-room
target/debug/mir build /tmp/plate-room -o /tmp/plate-room.json
target/debug/mir replay /tmp/plate-room.json examples/pressure-plate-room/replay.json
target/debug/mir export /tmp/plate-room --target linux -o /tmp/plate-room-export \
  --template target/debug/mir-player   # --target windows or macos on those systems

# Fixed simulation ticks must not allocate once a scene is loaded.
cargo run --locked -p mir-engine --example runtime_allocations -- --logic-fixture --require-zero-simulation

# A program outside the workspace that depends only on mir-engine.
cargo build --locked --manifest-path examples/headless-runner/Cargo.toml

# Documentation: every public mir-engine item is documented and rustdoc has no warnings.
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p mir-engine
cargo rustc --locked -p mir-engine --all-features --lib -- -D missing_docs

# Dependencies, licenses and file origins.
python3 scripts/check-public-boundary.py
python3 -B scripts/test-runtime-boundary.py
python3 -B scripts/check-runtime-boundary.py
cargo deny --locked check
python3 scripts/third-party-licenses.py --check
python3 scripts/check-public-files.py
```

When bumping the workspace version, also refresh the independent
`examples/headless-runner/Cargo.lock` (for example with
`cargo metadata --manifest-path examples/headless-runner/Cargo.toml
--format-version 1`). Review the lockfile diff and run the standalone
`--locked` build and render-feature check before pushing. The workspace
lockfile alone does not cover this example.

The runtime boundary check resolves each of the four runtime roots independently
using the checked-in lockfile. It checks all 47 target/feature combinations,
including native default, minimal and optional feature profiles, wasm32, and
each runtime's all-target/all-feature graph. Normal and build dependencies into
authoring crates, private editor hosts or GPUI fail with the locked package IDs
and edge types of a dependency path. Development-only dependencies and the CLI's
authoring dependencies are allowed by this runtime rule. This checks the resolved
graphs; it does not build other target platforms. Add `--offline` to
`check-runtime-boundary.py` when all locked dependencies are cached. The
disposable local fixtures exercise allowed and rejected edges without using
the network.

Live hosts can query `Runtime::live_input_policy()` before sampling input
and advancing an update. Navigation capture does not imply a simulation pause:
title and victory menus keep stepping, while the open settings panel skips
live ticks and accepts paused controls. A live host consumes each update interval
even when simulation is skipped. Recorded playback, debugger stepping and
script-controlled clocks keep their existing contracts. The web bindings
(`advance` and `advance_frame`) are explicit-step APIs, and the authority
server uses `step_player_movement`; these paths do not apply native window
menu policy. The public `input_frames` tests exercise a title, loading scene,
settings, checkpoint restore and a won room. Run `cargo run --locked -p
mir-engine --example input_allocations` to measure capture, paused controls
and resumed stepping without tracing or hashing in the measured intervals.

### Real-browser script regression

The `web-shell` CI job runs the WASM guest cases in Node. That proves the
browser-target runtime, not Safari itself. To execute the same assertions in a
real Safari window, use temporary build and binding directories:

```sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
CARGO_TARGET_DIR="$work/target" CARGO_INCREMENTAL=0 \
  cargo build --locked -p mir-web-runtime --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir "$work/web" \
  "$work/target/wasm32-unknown-unknown/debug/mir_web_runtime.wasm"
node scripts/test-web-script.mjs "$work/web" --browser
python3 -m http.server 8765 --bind 127.0.0.1 --directory "$work/web"
```

Use the workspace-matching wasm-bindgen CLI version (currently 0.2.129).
Open `http://127.0.0.1:8765/browser-regression.html` in Safari and confirm
`PASS: valid, trap, spin` before closing the test tab and stopping the server.
The browser and Node share the same guest fixtures and assertions. This checks
script execution, trap rollback and fuel exhaustion, not WebGPU rendering or
physical input. A failed WebDriver startup is an automation infrastructure
failure, not a test failure: if its `/status` endpoint is unavailable, check
Safari's developer settings and run the page in the actual browser without
weakening browser or OS security. Record the browser version and observed
result separately from CI; do not treat `RUNNING` as a pass.

### Native macOS Metal verification

A missing Metal adapter in a restricted/headless process does not establish
that the hardware lacks Metal support. Run the native API preflight in a
logged-in macOS session using the Xcode Command Line Tools:

```sh
./scripts/probe-metal.sh
```

Exit 0 means that the native API returned a default device and enumerated at
least one device. Exit 2 means the preflight is blocked (wrong OS, SDK, user
context, or unavailable device). It does not check MIR rendering. Compare
results from the actual verification process and the login session before
treating an adapter failure as a product defect.

From a separate clean checkout of the exact reviewed revision, use a
task-specific Cargo home, target directory, and temporary directory; pin the
toolchain and disable incremental compilation. Then run:

```sh
cargo build --locked -p mir-player
"$CARGO_TARGET_DIR/debug/mir-player" --probe-graphics --graphics-api metal
```

Require a successful exit, the actual Metal backend, and a nonempty pixel
readback. Run the affected GPU regressions separately, including allocation
checks where relevant. Report the revision, OS/architecture, adapter, command,
exit status, and observed output. A GPU API probe, successful compilation,
or software-renderer result is not a native rendering pass. Offscreen Metal
does not verify real windows, IME, input or browser behavior.

For repeated local QA, a user-installed login-session launcher may accept
only fixed reviewed test suites and exact explicitly approved commits. Keep
its machine configuration, installed worker, job queue, and logs private;
never allow arbitrary command strings or launch unreviewed code on a
personal machine through public CI. Use one worker, unique run IDs,
heartbeat, and terminal evidence; do not replay uncertain or interrupted
runs. Release task-owned temporary outputs after retaining required evidence.
No security setting changes or administrator privileges are needed.

### Physical input verification (#7)

Automated tests exercise requests and mock devices, but cannot establish motor
output, OS IME behavior or physical touch. Use a project with two controller slots
and a script using the following callback:

```rust
use mir_script::prelude::*;

pub fn on_fixed_update(game: &mut Game) {
    for slot in 0..4 {
        if game.pad_pressed(slot, 0) {
            let _ = game.rumble(slot, 0.6, 0.2, 200);
        }
        if game.pad_pressed(slot, 1) {
            let _ = game.rumble(slot, 0.0, 0.0, 0);
        }
    }
}
```

Record the OS, browser version (for web), controller models, package hash and
player build. On each available configuration verify:

- Connect two distinguishable force-feedback controllers. Press each south face
  button in turn; only its own pad should vibrate. Disconnect/reconnect one while
  the other stays connected. Check that no other controller changes slot and no
  old request plays again; press again to verify reconnection.
- Test stop, focus loss, scene change, settings and debug pause. Replay and
  headless runs must not drive hardware. An unavailable/unsupported device is a
  no-op. The native backend intentionally refuses ambiguous same-model devices
  when it cannot identify a unique controller across both gilrs contexts.
- With a real touch device, tap a bound zone, drag, cancel and release; verify
  one-shot edges, no stuck input, and correct behavior with two touches.
- In a focused text field with Korean IME, compose and commit Hangul, then leave
  the field and use letter-key movement bindings. Composition must not drive
  gameplay; committed text should arrive once and the keys work outside the field.
- Run the same bindings through a current browser export. A legacy export can
  still run a default-binding project, but must refuse unsupported extended
  bindings and the new vibration import.

Log observations separately for each device and platform, including skipped
checks. The input allocation fixture checks the simulation and output queue,
not the OS driver's effect allocation.

For Renet sessions, start `mir-server serve-sessions` and wait for its listening address
before running `session-token`. Renet rejects tokens issued before the server started.
The matchmaking test uses `127.0.0.1:0` for both addresses so the OS picks a free port
and the server advertises that same port.
The original timeout occurred during the native client handshake. Issuing tokens
before startup could pass when the timestamps fell in the same second. With the
listening address read before token issuance, the three-client test passed with
the room, seat and movement assertions enabled on [macOS Public core](https://github.com/G1rmmr/mir-core/actions/runs/50229766572/job/154916763545).

For sprite or material changes, run the offscreen GPU tests on each available MIR
backend: DX12 and Vulkan on Windows, Vulkan on Linux, and Metal on macOS.
The following commands use PowerShell on Windows.

```powershell
$env:WGPU_BACKEND = "dx12"  # repeat with "vulkan"
cargo test --locked -p mir-engine --features render --lib render::tests:: -- --ignored --nocapture --test-threads=1
```

Check the adapter and sprite views printed by the tests. Adapters without `VIEW_FORMATS`
use `SrgbOnly` and recover the parameter bytes before filtering. Other adapters use
`SrgbAndLinear`. The tests compare both filter modes against reference values and check
atlas pixels against standalone textures.

The web-shell CI also runs the browser-target Wasm binary in Node with
`node scripts/test-web-script.mjs <wasm-bindgen-output-directory>`. This
compiles and runs Rust guest scripts through Wasmi, checks fixed-tick movement,
trap diagnostics, fuel exhaustion and rollback of queued commands. This tests
the actual WebAssembly runtime without a GPU; it is not an interactive browser
or physical-device test. Both workspace lockfiles must select a patched Wasmi
release: 0.47.2 or later compatible 0.47.x (GHSA-g4v2-cjqp-rfmq).

The browser shell of the web player is TypeScript in `apps/mir-web-runtime/web/src`. The
emitted `preview.js` and `runtime-worker.js` are committed, so Rust builds need no Node.
After changing the TypeScript, rebuild them with Node 26 and commit the result:

```sh
cd apps/mir-web-runtime/web
npm ci
npm run check   # strict type check of the page, the worker and the tests
npm run build   # rewrites preview.js and runtime-worker.js
npm test
```

Web export checks the browser player's Wasm and matching JavaScript capability
exports for extended input sources, gamepad/mouse bindings (including custom
deadzones), and touch-zone bindings. These checks run even for games without
scripts. Legacy two-key bindings still export to older browser players.
Run `cargo test --locked -p mir-engine web_input_sources_require_matching_capabilities`
and `cargo test --locked -p mir-project web_export_refuses_extra_input_sources_before_publishing`
to exercise the capability checks and publication failure.

If you change the `#[wasm_bindgen]` exports of `mir-web-runtime`, regenerate the
declarations the shell is checked against:

```sh
cargo build --locked -p mir-web-runtime --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir /tmp/bindings \
  target/wasm32-unknown-unknown/debug/mir_web_runtime.wasm
python3 scripts/web-bindings.py /tmp/bindings/mir_web_runtime.d.ts
```

If you change a dependency, run `python3 scripts/third-party-licenses.py` to rewrite
`THIRD_PARTY_LICENSES.md` and the notices that `mir export` puts next to every game, and
commit the result. The same package and input recording must give the same state hash
before and after your change unless the change is meant to alter gameplay; say so in the
pull request when it does.

## What belongs here

This repository holds the open-source core of MIR Engine: the engine runtime, the
project, compiler and edit-transaction crates, the Rust script SDK, the `mir` command,
the native player, the headless server, the web runtime, the examples and the vendored
crates they patch. The MIR editor user interface is developed in a separate, private
repository on top of this core and is not part of this project. Nothing here may depend
on the editor; `scripts/check-public-boundary.py` checks that public crates only depend on
public crates. Changes that the editor needs should be expressed as general core APIs.

Engine bugs and planned engine work are tracked in this repository's issues. Before you
start on something large, comment on its issue or open one, so the work is not done twice.

## License of contributions

The code is licensed under either of the [MIT license](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE), at your option. Unless you explicitly state
otherwise, any contribution you intentionally submit for inclusion in this repository is
licensed the same way (inbound = outbound), without additional terms or conditions.

Example game content under `examples/` (scenes, input recordings, artwork and audio) is
licensed under CC BY 4.0, as [examples/LICENSE.md](examples/LICENSE.md) describes. The
names and logos are not covered by either license; see [TRADEMARKS.md](TRADEMARKS.md).

## Developer Certificate of Origin

Every commit must be signed off. By adding a `Signed-off-by:` line you certify the
[Developer Certificate of Origin 1.1](https://developercertificate.org): that you wrote
the change or otherwise have the right to submit it under the licenses above. Use your
real name and the same email address as the commit author:

```sh
git commit -s -m "Describe the change"
```

The `dco` job in CI fails when a commit in a pull request has no sign-off for its author.
To sign off commits you already made, run `git rebase --signoff <base>` and push again.

## Pull request and release checks

The `merge-gate` job in Public core is the stable required status check. It
requires all applicable jobs, including the three-OS platform and allocation
matrices, runtime boundaries, independent engine/replay, web bindings, docs,
license/provenance and the PR's DCO check, to succeed. On push or manual runs,
the summary is named `public-core-summary` and only DCO is intentionally skipped. Cancelled, missing or unexpected skipped jobs
do not pass the gate. These checks do not replace required native/device QA.

After the workflow is deployed and has produced a successful PR check, configure
the default-branch ruleset to require pull requests and the `merge-gate` check
from GitHub Actions. Changes to the workflow, its gate, dependency policy and
vendored sources require maintainer review. A branch push still runs CI before
opening a PR; superseded runs for the same event and ref are cancelled.

Dependabot update PRs are proposals, not automatic approvals. Review vendored
patches, refresh affected lockfiles and generated notices, and preserve DCO. If a
bot's commit cannot satisfy DCO, a maintainer may submit a reviewed update in
their own signed-off commit if they can certify it; do not forge sign-offs or
bypass the DCO check.

The legal job checks both the workspace and the independent headless runner lock
graphs using the repository's deny policy. The cargo-deny executable is a
versioned upstream release asset with a pinned SHA-256 digest; update the version
and independently verified digest together when upgrading the tool.

For releases, merge first, wait for Public core on the exact main commit to
complete successfully, then push a cryptographically signed annotated version tag pointing to that
commit. The release gate checks ancestry, version, tag type and the main CI
result. If main CI is still running, wait and rerun the release workflow's failed
jobs after CI passes. The gate requires GitHub to verify the tag signature.
Manual runs build and test without publishing by default. To recover a failed
tag push whose workflow needs a fix, run the corrected Release workflow from
`main` with `recover_release` enabled. This selects the signed tag matching
the workspace version. Only the release workflow, its manifest helper and
offline test, and this guide may differ from the tag. Both assembly and
publication use the helper from the workflow revision, even if the tag
predates it. The gate checks the tagged commit's main CI and pins all builds
to that commit. Never move the tag or replace existing release assets.

Run `python3 scripts/test-release-manifest.py` for offline release checks with
Python 3.11+, Bash and GNU sha256sum. On Windows use Git for Windows in its
default location. The tests replace git and gh during the publication step.
To exercise real [GitHub attestations](https://github.com/actions/attest/releases/tag/v4.2.2)
without creating a tag or release, dispatch Release on `main` with only
`verify_attestation` enabled. This registers a public attestation for a unique
synthetic file, checks it against this workflow, then expects failures for a
different workflow and altered contents. It does not build or publish an SDK.

For a signed tag or recovery, the isolated attestation job covers the installers,
native and web binaries, notices, licenses, manifest and checksums. Any failure
blocks publication. Verify the workflow run, correct the problem and rerun the
failed jobs on the same tag, or use the recovery procedure above for a workflow
fix. Preserve the distinction between the workflow revision and the signed build
revision when reviewing a recovered release.

## Origin of files

`provenance.toml` records the origin and license of every file in this repository.
When you add a file that is not code you wrote yourself, such as an image, a sound, a
font, a fixture or vendored code, add or extend a `[[files]]` rule that says where it
came from and under which license. `python3 scripts/check-public-files.py` fails on a file
without a rule, on an unconfirmed origin, and on credentials or personal email addresses.
Do not add files whose origin you cannot state, and do not add AI-generated or third-party
assets without recording that in the rule.

### Runtime layout identity (opt-in)

The default package layout remains legacy: old game IDs and checkpoint lookups
must not change just because the compiler was upgraded. The core compiler's
`Target::with_runtime_layout(RuntimeLayout::CanonicalV1)` validates the
authoring project and normalizes a private build copy before scene-cache lookup.
It clears scene graph canvas positions and editor grid spacing, and sets logic
node canvas coordinates to zero, including additional scenes. It does not alter
the authored file, graph links, node operations, or entity transforms. The
runtime projection is not a per-frame operation.

Use `mir build <project> --canonical-layout -o <new-game.json>` to opt in to a
separate portable package. Keep the deployed legacy package and original saves.
Both layouts treat a scene graph containing only canvas positions as a
single-scene game. Legacy packages still serialize those positions and retain
their existing game identity. Cache entries are separated by layout policy, and
canonical build reports distinguish the source digest from the projected
project digest. Do not enable this mode by default for existing released games.

For offline recovery, `mir migrate-checkpoint <legacy-game.json>
<canonical-game.json> <checkpoint-copy> -o <new-copy>` accepts explicit detached
files only. Close the game and copy the checkpoint out of the slot first.
The command compares both complete portable packages after projection, validates
the old checkpoint, restores the new result, and publishes to a new file without
replacing any existing file. It does not select a save slot or automatically
install a migrated copy. V2/V5 replay state, V3/V4 saved progress and V6 named
progress are checked separately; V1 and changed scene routing are refused.

To install a verified detached copy into a **new, empty** native checkpoint
directory, run `mir-player <canonical-game.json> --import-checkpoint <new-copy>
--checkpoint-dir <new-directory>`. For a project using a named save schema,
select an unused `--save-slot <name>` instead (optionally under a custom
checkpoint root). This is a headless maintenance command and exits before
opening a window or sampling devices. It locks the destination, refuses either
existing A/B file even if damaged, restores the staged copy before publication,
and uses no-replace publication. It never opens a source slot or automatically
installs into the default slot. Reopen the game with the same destination
options to continue. Preserve the legacy package, original slot and detached
copy until the imported slot has been checked. The next normal save alternates
to the other A/B file at the next generation.

The legacy graph, state fingerprint and checkpoint formats remain unchanged;
Canonical V1 is a versioned compiler policy, not a new wire format or a
new runtime capability. Migration rejects a routing-mode change and V1
replays without a state hash. The source clone, validation and hash work
happen at build/maintenance time, never during a live simulation tick.

## Native CI and cache

Public Core uses only GitHub-hosted runners, including all PR checks, main
pushes and explicit manual dispatches. Branch pushes with an open PR are
covered by the PR event; before opening a PR, use a manual dispatch for the
same full check. This avoids running the same native suite twice for a push
and its PR. The required PR `merge-gate`, DCO, all platform/allocation tests,
web tests, legal checks and API documentation checks are unchanged.

Each platform can restore an exact OS, architecture, Rust, workspace
manifests/locks, vendor tree, cache script and workflow match. Only successful
main pushes and manual runs can populate a missing entry. GitHub scopes
manual branch entries to the branch. PR runs only read; release jobs use no
native binary cache. Cache service failures fall back to a normal build.
Only dependency build-package directories are staged after the final smoke
test; MIR workspace packages, executable exports and credentials are excluded.
Each platform skips uploads above 5 GiB uncompressed or with less than 3 GiB
free. Staging is removed after use; the GitHub repository cache quota and
eviction policy still apply to compressed entries. No production artifacts
are uploaded by this CI workflow.

Download retries are bounded (Cargo and apt); compile errors, assertions,
failed checks and cancelled jobs are never considered passing. A pending
hosted runner has no execution to retry. Use the Actions job log to determine
whether a run failed to provision or a test really failed. Rerun only the
affected failed job after confirming an infrastructure error. To compare
elapsed time separately from start lag, run:

```sh
python3 scripts/ci-report.py OWNER/REPOSITORY RUN_ID --runners
```

The report uses the existing local GitHub CLI login; runner listing requires
repository admin permission. No token is written into the repository.
Compare cold and warm runs by dispatching Public core twice on the same
trusted branch (the first saves; the second restores). Look at the restore
log as well as the job's duration. A build-package cache is already measured
on the supported Cargo version; an additional third-party compiler cache
is not required unless measurements establish a further benefit.

Actual native/device verification is separate: the developer coordinator
dispatches only reviewed exact revisions through the ignored local QA
configuration and records hardware evidence. Never connect a persistent
personal runner to the public repository or weaken fork/PR protections.
