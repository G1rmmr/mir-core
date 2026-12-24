// Execute real Rust guest modules through the browser-target MIR/Wasmi runtime.
// Node runs the fixed-step regression; --browser emits the same cases for real-browser QA.
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import { runGuestCases } from "./test-web-script-cases.mjs";

const bindings = resolve(process.argv[2] ?? "");
const browser = process.argv[3] === "--browser";
const root = fileURLToPath(new URL("../", import.meta.url));
const work = mkdtempSync(join(tmpdir(), "mir-web-script-"));
const path = "scripts/guest.rs";
const source = `#![no_std]
#[link(wasm_import_module = "mir_v1")]
unsafe extern "C" { fn move_by(x: f32, y: f32, z: f32); }
#[unsafe(no_mangle)]
pub extern "C" fn mir_fixed_update(_: f32, _: f32, _: f32, _: i32) {
    unsafe { move_by(1., 0., 0.) }
    #[cfg(trap)] core::arch::wasm32::unreachable();
    #[cfg(spin)] loop { core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst); }
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! { core::arch::wasm32::unreachable() }
`;

function compile(mode) {
  const guest = join(work, "guest.rs");
  const wasm = join(work, "guest.wasm");
  writeFileSync(guest, source);
  execFileSync(process.env.MIR_SCRIPT_RUSTC || "rustc", [
    guest, "--edition=2024", "--target", "wasm32-unknown-unknown",
    "--crate-type", "cdylib", "-C", "opt-level=s", "-C", "panic=abort",
    "-C", "link-arg=-zstack-size=65536", "-C", "link-arg=--strip-all",
    ...(mode ? ["--cfg", mode] : []), "-o", wasm,
  ], { stdio: "inherit" });
  return readFileSync(wasm).toString("base64");
}
function project(module) {
  const scene = JSON.parse(readFileSync(join(root, "examples/pressure-plate-room/scenes/main.mirscene"), "utf8"));
  const actor = scene.entities[0];
  Object.assign(actor, { name: "Script actor", body: null, components: {}, script: path });
  actor.transform.position = [0, 0, 0];
  scene.entities = [actor];
  return JSON.stringify({
    schema_version: 2, id: "93630000-0000-4000-8000-000000000015",
    name: "Web script regression", settings: { two_dimensional: true }, scene,
    scripts: { [path]: source }, rust_modules: { [path]: module },
  });
}
try {
  const projects = Object.fromEntries(["", "trap", "spin"].map(mode => [mode || "valid", project(compile(mode))]));
  if (browser) {
    // These files are temporary QA inputs, not exported game assets.
    copyFileSync(join(root, "scripts/test-web-script-cases.mjs"), join(bindings, "test-web-script-cases.mjs"));
    writeFileSync(join(bindings, "browser-regression-projects.json"), JSON.stringify(projects));
    writeFileSync(join(bindings, "browser-regression.html"), `<!doctype html>
<meta charset="utf-8"><title>MIR Web script regression</title>
<h1>MIR Web script regression</h1><pre id="result">RUNNING</pre>
<script>
  addEventListener("error", event => { document.getElementById("result").textContent = "FAIL: " + event.message; });
  addEventListener("unhandledrejection", event => { document.getElementById("result").textContent = "FAIL: " + event.reason; });
</script>
<script type="module">
  import init, { PlaySession } from "./mir_web_runtime.js";
  import { runGuestCases } from "./test-web-script-cases.mjs";
  const result = document.getElementById("result");
  try {
    await init();
    const response = await fetch("./browser-regression-projects.json");
    if (!response.ok) throw new Error("Fixture HTTP " + response.status);
    const passed = [];
    runGuestCases(PlaySession, await response.json(), mode => {
      passed.push(mode); result.textContent = "RUNNING: " + passed.join(", ");
    });
    result.textContent = "PASS: " + passed.join(", ");
    document.title = "PASS: MIR Web script regression";
  } catch (error) {
    result.textContent = "FAIL: " + (error.stack || error);
    document.title = "FAIL: MIR Web script regression";
  }
</script>`);
    console.log("Generated browser-regression.html; serve bindings over loopback HTTP and open in Safari.");
  } else {
    const { default: init, PlaySession } = await import(pathToFileURL(join(bindings, "mir_web_runtime.js")).href);
    await init({ module_or_path: readFileSync(join(bindings, "mir_web_runtime_bg.wasm")) });
    runGuestCases(PlaySession, projects, mode => console.log(`Web guest ${mode}: passed`));
  }
} finally {
  rmSync(work, { recursive: true, force: true });
}
