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

On Ubuntu, install the audio and input headers first:

```sh
sudo apt-get install -y libasound2-dev libudev-dev pkg-config libxkbcommon-dev libwayland-dev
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
cargo deny --locked check
python3 scripts/third-party-licenses.py --check
python3 scripts/check-public-files.py
```

For Renet sessions, start `mir-server serve-sessions` and wait for its listening address
before running `session-token`. Renet rejects tokens issued before the server started.
The matchmaking test uses `127.0.0.1:0` for both addresses so the OS picks a free port
and the server advertises that same port.
The original timeout occurred during the native client handshake. Issuing tokens
before startup could pass when the timestamps fell in the same second. With the
listening address read before token issuance, the three-client test passed with
the room, seat and movement assertions enabled on [macOS Public core](https://github.com/G1rmmr/mir-core/actions/runs/50229766572/job/154916763545).

For sprite or material changes, run the offscreen GPU tests on each available backend.
The following commands use PowerShell on Windows.

```powershell
$env:WGPU_BACKEND = "gl"  # repeat with "vulkan" and "dx12"
cargo test --locked -p mir-engine --features render --lib render::tests:: -- --ignored --nocapture --test-threads=1
```

Check the adapter and sprite views printed by the tests. Adapters without `VIEW_FORMATS`
use `SrgbOnly` and recover the parameter bytes before filtering. Other adapters use
`SrgbAndLinear`. The tests compare both filter modes against reference values and check
atlas pixels against standalone textures.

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

## Origin of files

`provenance.toml` records the origin and license of every file in this repository.
When you add a file that is not code you wrote yourself, such as an image, a sound, a
font, a fixture or vendored code, add or extend a `[[files]]` rule that says where it
came from and under which license. `python3 scripts/check-public-files.py` fails on a file
without a rule, on an unconfirmed origin, and on credentials or personal email addresses.
Do not add files whose origin you cannot state, and do not add AI-generated or third-party
assets without recording that in the rule.
