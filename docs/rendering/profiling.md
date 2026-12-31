# Rendering profiling

Use the same built game and replay for the baseline and the profiled run. This
keeps scene identities and replay hashes comparable.

```sh
cargo run --locked -p mir-engine --example runtime_allocations --features render -- \
  game.json replay.json --render --print-hash

cargo run --locked -p mir-engine --example runtime_allocations --features render-profiling -- \
  game.json replay.json --render --profile-render --print-hash
```

Set `WGPU_BACKEND` to `dx12`, `vulkan` or `metal` on the corresponding host.
The replay report skips the first 30 rendered ticks of each scene. It gives
CPU p95 and p99 for sorting, geometry generation, instance and camera uploads,
encoding and queue submission. GPU percentiles use completed pass timestamps.
The report counts unavailable intervals, lost readbacks and submissions skipped
when all readback buffers were busy. Unsupported timestamp queries leave the CPU
report available. A pass whose two nonzero timestamps share the same clock tick
contributes a zero-duration sample.

Resource counters report scene draw batches, quads, bytes written to instance
buffers and logical bytes reserved by render targets and instance buffers. The
reservation excludes the swapchain, sampled asset textures, profiling buffers
and driver overhead. The baseline runs with an explicit fence after each frame
for allocation auditing. Add `--require-zero-render` to the baseline command
when the scene is expected to run allocation-free after warmup. The profiler
does asynchronous reads and drains the remaining samples after the replay.

For a native audit starting immediately after deployment preparation, run

```sh
cargo run --locked -p mir-engine --features render-allocation-audit --example runtime_allocations -- \
  --render-growth-fixture --render --print-hash --require-zero-simulation \
  --require-zero-display --require-zero-render-from-load
```

This also checks Rust allocations during rendering and fence waits in each
scene's warmup. The HAL counters cover the whole replay, split at the first
30 rendered frames across all scenes. Any tracked GPU request after preparation
fails this check. With the same feature, `--require-zero-render` prints these
extra measurements while retaining its original post-warmup pass criteria.
Offscreen runs do not exercise window presentation or count driver-internal
allocations.

## Tracy and frame capture

Build the development player with
`cargo build --locked -p mir-player --features render-profiling`. Start that
player with `MIR_RENDER_PROFILE=1` and connect Tracy on the same machine.
Tracy shows MIR render frame markers, CPU zones and the sum of valid GPU pass
durations per completed submission. Use the replay report for individual GPU
pass percentiles. Regular builds omit the profiling feature.

For a capture, launch the same development player under RenderDoc on Windows
DX12 or Vulkan, or Linux Vulkan. Use Xcode GPU Frame Capture for Metal. The
markers identify reflection source and mips, viewport, bloom, FXAA, camera
effects, authored post effects, controls and camera composition. Choose a
changing frame to see passes that frame retention can skip. Capture tools and
timing measurements should be run separately on the same scene and replay.

## Metal counter resolution

Metal can return zero, reversed or stale counter values when a resolve is
encoded before the sampling command buffer has completed (see
[wgpu #9414](https://github.com/gfx-rs/wgpu/issues/9414)). A GPU queue-order
dependency alone does not guarantee that the counter values are visible to
the resolve on affected devices.

MIR retains each profiling query batch until the sampling submission completes,
then encodes and submits the counter resolve separately. The readback buffer
is mapped only after that submission and recycled only after the result has
been consumed. The completion callback only sets a flag; ordinary rendering
and polling do not wait for the GPU. Visibility counts are copied in the
original submission so they remain associated with the same frame.

Poll `Renderer::poll_render_profile` regularly. Metal can require another
poll after the sampling submission finishes; at the end of a benchmark or
capture, use `Renderer::flush_render_profile` to drain both stages. The
explicit synchronous viewport and camera timing getters likewise wait for the
sampling work before encoding a resolve on Metal. DX12 and Vulkan retain the
single-submission resolve path. Missing or invalid samples are never estimated
or replaced with a previous duration.

## DX12 startup

Measure both the first image and the first frame that uses lighting, water or
post-processing. The game HUD uses its own pipeline. Packaged games prepare
world pipelines for authored scenes and spawnable prefabs before play. An
editor or offscreen caller that submits a scene without loading a package can
pay for new pipeline groups when it first draws them.

Use separate processes from the same build. Alternate the order of the two
configurations and use a new executable name for each cold sample. Report
same-path restarts separately. Copying an executable does not guarantee an
empty driver cache. Keep the adapter, driver, input, target format and output
resolution fixed. Compare pixels and replay hashes before comparing timings.

- Set `MIR_DX12_PARALLEL=0` to serialize independent color and emission
  pipeline builds. The default pairs them on multi-core Windows DX12 devices
  using FXC with `post-fx` and the vendored `zero-alloc` backend enabled.
  DXC and unknown compiler configurations stay serial. Custom materials and
  hot reload keep their own error scopes.
- Set `MIR_DX12_PSO_CACHE=1` to enable persistent pipeline libraries, or
  `MIR_DX12_PSO_CACHE=trace` to check storage and hits across restarts.
  Leave it unset for the default driver cache. Measure without tracing.
  On devices with a fast driver cache the extra I/O can cost more than a hit.
