// node --experimental-vm-modules --test input.test.ts (npm test)
// Drive the emitted preview.js and runtime-worker.js without WebGPU, gamepad hardware or a real window.
// Rust tests cover the frame produced from the calls captured at the wasm boundary.
import assert from "node:assert/strict";
import {readFile} from "node:fs/promises";
import {test} from "node:test";
import vm from "node:vm";

// The stubs stand in for browser objects, so their fields are loosely typed on purpose.
type Listener = (event: any) => void;
type Call = [string, ...any[]];
class Surface {
  [field: string]: any;
  listeners: Record<string, Listener[]> = {};
  addEventListener(type: string, listener: Listener) { (this.listeners[type] ??= []).push(listener); }
  fire(type: string, event: object = {}) {
    for (const listener of this.listeners[type] ?? []) {
      listener({type, target: this, preventDefault() {}, ...event});
    }
  }
  contains(node: unknown) { return node === this; }
  replaceChildren(..._children: unknown[]) {}
}

async function load(name: string, globals: object, wasm: Record<string, unknown>): Promise<any> {
  const context = vm.createContext(globals);
  const source = await readFile(new URL(name, import.meta.url), "utf8");
  const mod = new vm.SourceTextModule(source, {context});
  await mod.link((specifier: string) => {
    assert.equal(specifier, "./wasm/mir_web_runtime.js");
    return new vm.SyntheticModule(["default", ...Object.keys(wasm)], function() {
      this.setExport("default", async () => {});
      for (const [key, value] of Object.entries(wasm)) this.setExport(key, value);
    }, {context});
  });
  await mod.evaluate();
  return mod.namespace;
}

async function browser(legacy = false, packageData: object = {scene: {entities: []}}) {
  let now = 0, tick!: () => void, draw!: () => void, ready: unknown;
  const calls: Call[] = [], pads: any[] = [];
  const fontLoads: unknown[] = [];
  const msdfLoads: unknown[] = [];
  const published: any[] = [];
  const rendered: Call[] = [];
  let requests: string | undefined, camera: string | undefined, particleDraws: string | undefined;
  class PlaySession {
    [method: string]: any;
    record_presentation() {}
    sound_cues() { return "[0,[]]"; }
    frame_json() { return "{}"; }
    play_camera() { return camera; }
    presentation_options() { return "{}"; }
    listener_echo() {}
    diagnostics() { return "[]"; }
    advance(_: number, input: string) { calls.push(["legacy", JSON.parse(input)]); }
  }
  if (!legacy) {
    PlaySession.prototype.particle_draws_json = () => particleDraws;
    PlaySession.prototype.take_rumble_requests = () => {
      const output = requests;
      requests = undefined;
      return output;
    };
    for (const name of ["advance_frame", "key", "mouse_buttons", "touch", "pointer", "clear_pointer",
                        "wheel", "commit_text", "arrows", "pad", "disconnect_pad", "clear_input", "click"]) {
      PlaySession.prototype[name] = (...args: unknown[]) => calls.push([name, ...args]);
    }
  }
  const performance = {now: () => now};
  const self: { onmessage?: (event: { data: unknown }) => void } = {};
  await load("./runtime-worker.js", {
    self, performance, clearInterval() {}, setInterval(fn: () => void) { tick = fn; },
    postMessage(data: { type: string; message?: string }) {
      if (data.type === "ready") ready = data;
      if (data.type === "frame") published.push(data);
      if (data.type === "error") assert.fail(data.message);
    },
  }, {PlaySession});

  const elements = new Map<string, Surface>();
  const find = (id: string) => {
    if (!elements.has(id)) elements.set(id, new Surface());
    return elements.get(id)!;
  };
  const canvas = find("game");
  const document = Object.assign(new Surface(), {
    getElementById: find, querySelector: find, querySelectorAll: () => [],
    hidden: false, hasFocus: () => true,
  });
  Object.assign(canvas, {
    width: 800, height: 600, clientWidth: 400, clientHeight: 300,
    getBoundingClientRect: () => ({left: 10, top: 20, width: 400, height: 300}),
    focus() { document.activeElement = this; }, setPointerCapture() {},
  });
  const window = new Surface();
  window.parent = window;
  const worker: { postMessage(data: unknown): void; onmessage?: (event: { data: unknown }) => void } =
    { postMessage: data => self.onmessage!({data}) };
  const preview = await load("./preview.js", {
    window, document, console, performance, URLSearchParams, location: {search: ""},
    addEventListener: window.addEventListener.bind(window),
    navigator: {getGamepads: () => pads},
    ResizeObserver: class { observe() {} }, Worker: class { constructor() { return worker; } },
    setInterval() {}, requestAnimationFrame(fn: () => void) { draw = fn; }, devicePixelRatio: 2,
    fetch: async () => ({ok: true, json: async () => packageData}),
  }, {create_viewport: async () => ({
    resize() {}, retain_textures() {}, render(scene: string, view: string) { rendered.push(["plain", scene, view]); },
    ...(!legacy ? {render_with_particles(scene: string, view: string, particles: string) { rendered.push(["particles", scene, view, particles]); }} : {}),
    pick: () => null,
    set_ui_fonts(paths: string, assets: string) { fontLoads.push([JSON.parse(paths), JSON.parse(assets)]); },
    set_ui_msdf(pages: string) { msdfLoads.push(JSON.parse(pages)); },
  })});
  worker.onmessage!({data: ready});
  return {canvas, window, document, calls, pads, preview, fontLoads, msdfLoads, published, rendered,
    frameData(nextCamera?: string, nextParticles?: string) { camera = nextCamera; particleDraws = nextParticles; },
    deliverFrame() { worker.onmessage!({data: published.at(-1)}); },
    send(data: unknown) { self.onmessage!({data}); },
    rumbleOutput(data: unknown) { requests = JSON.stringify(data); },
    draw: () => draw(), step() { now += 17; tick(); }};
}

test("the renderer receives packaged fonts in project order", async () => {
  const paths = ["assets/ui.ttf", "assets/hangul.otf"];
  const assets = {"assets/hangul.otf": "dHdv", "assets/ui.ttf": "b25l"};
  const pages = [{glyphs: [], rgba: "AA=="}, null];
  const {fontLoads, msdfLoads} = await browser(false, {
    project: {scene: {entities: []}, settings: {ui_fonts: paths}},
    ui_fonts: assets,
    ui_msdf: pages,
  });
  assert.deepEqual(fontLoads, [[paths, assets]]);
  assert.deepEqual(msdfLoads, [pages]);
  assert.deepEqual((await browser()).msdfLoads, [[]]);
});

test("worker transfers particle sidecars and camera cuts clear optional view fields", async () => {
  const {published, rendered, draw, step, frameData, deliverFrame} = await browser();
  const camera = '{"mode":"2d","grid":false,"camera_id":"camera-a","framing":{"layer_mask":9223372036854775811},"effects":{"exposure_ev":1},"overlays":[{"camera_id":"camera-b"}]}';
  const particles = '[{"owner":"source","offset":[0,1],"size":0.5,"color":[1,1,1,1]}]';
  frameData(camera, particles);
  step();
  assert.equal(published.at(-1).particleDraws, particles);
  assert.equal(published.at(-1).camera, camera);
  deliverFrame(); draw();
  assert.deepEqual(rendered.at(-1), ["particles", "{}", camera, particles]);

  const neutral = '{"mode":"2d","grid":false}';
  frameData(neutral);
  step(); deliverFrame(); draw();
  assert.deepEqual(rendered.at(-1), ["plain", "{}", neutral]);

  frameData();
  step(); deliverFrame(); draw();
  const fallback = JSON.parse(rendered.at(-1)![2]);
  for (const field of ["camera_id", "framing", "effects", "overlays"]) assert.equal(fallback[field], undefined);
  assert.equal(fallback.grid, false);
});

test("legacy worker and viewport still render frames without a particle sidecar", async () => {
  const {published, rendered, step, deliverFrame, draw} = await browser(true);
  step();
  assert.equal(published.at(-1).particleDraws, undefined);
  deliverFrame(); draw();
  assert.equal(rendered.at(-1)![0], "plain");
});

test("browser samples reach the fixed-step worker with canvas coordinates and committed text", async () => {
  const {canvas, window, calls, step} = await browser();
  const position = {clientX: 110, clientY: 170, pointerType: "mouse"};
  canvas.fire("pointermove", position);
  canvas.fire("mousedown", {button: 2});
  window.fire("mouseup", {button: 2});
  canvas.fire("mousedown", {button: 1});
  canvas.fire("wheel", {...position, deltaMode: 0, deltaX: 40, deltaY: 80});
  const finger = {...position, pointerType: "touch", pointerId: 37, button: 0};
  canvas.fire("pointerdown", finger);
  canvas.fire("pointerup", finger);
  canvas.fire("lostpointercapture", finger);
  window.fire("keydown", {key: "a", code: "KeyA", target: canvas});
  window.fire("keyup", {code: "KeyA"});
  window.fire("keydown", {key: "g", code: "KeyG", isComposing: true, target: canvas});
  canvas.fire("compositionend", {data: "한"});
  step();
  assert.deepEqual(calls, [
    ["pointer", .25, .5, 800, 600],
    ["mouse_buttons", 2], ["mouse_buttons", 0], ["mouse_buttons", 4],
    ["pointer", .25, .5, 800, 600], ["wheel", -1, -2],
    ["touch", 37, 0, .25, .5, 800, 600], ["touch", 37, 2, .25, .5, 800, 600],
    ["commit_text", "a"], ["key", "KeyA", true], ["key", "KeyA", false],
    ["commit_text", "한"], ["advance_frame", 1/60],
  ]);
  window.fire("blur");
  assert.deepEqual(calls.at(-1), ["clear_input"]);
});

test("slot holes do not move a player; rumble is opt-in and stops on blur", async () => {
  const {window, calls, pads, preview, draw} = await browser();
  const effects: unknown[][] = [];
  const pad = (index: number) => ({
    index, connected: true, id: "pad-" + index, mapping: "standard", axes: [.1, -.5, -.2, .4],
    buttons: [{pressed:true}], vibrationActuator: {
      async playEffect(kind: string, params: { strongMagnitude: number }) { effects.push([index, kind, params.strongMagnitude]); return "complete"; },
      async reset() { effects.push([index, "reset"]); },
    },
  });
  pads.push(null, pad(1), pad(2));
  draw();
  draw();
  pads[1] = null;
  draw();
  assert.deepEqual(calls, [
    ["pad", 0, 1, .1, .5, -.2, -.4], ["pad", 1, 1, .1, .5, -.2, -.4], ["disconnect_pad", 0],
  ]);
  assert.equal(await preview.rumble(0, 1, 1, 100), false);
  assert.equal(await preview.rumble(1, 2, 0, 100), true);
  window.fire("blur");
  assert.deepEqual(effects, [[2, "dual-rumble", 1], [2, "reset"]]);
  assert.equal(await preview.rumble(1, 1, 1, 100), false);
  draw();
  assert.deepEqual(calls.at(-1), ["pad", 1, 1, .1, .5, -.2, -.4]);
});

test("worker delivers rumble once and suppresses manual debug steps", async () => {
  const {published, rumbleOutput, send, step} = await browser();
  const batch = [7, [{strong: .5, weak: .25, duration_ms: 100}, null, null, null]];
  rumbleOutput(batch);
  step();
  assert.deepEqual(JSON.parse(JSON.stringify(published.at(-1).rumble)), [batch]);
  step();
  assert.equal(published.at(-1).rumble.length, 0);
  send({type: "pause", paused: true});
  rumbleOutput(batch);
  send({type: "step"});
  assert.equal(published.at(-1).rumble.length, 0);
  send({type: "pause", paused: false});
  step();
  assert.equal(published.at(-1).rumble.length, 0);
});

test("script rumble coalesces per slot and discards replaced scenes", async () => {
  const {pads, preview, draw} = await browser();
  const effects: unknown[][] = [];
  for (let index = 0; index < 2; index++) {
    pads.push({index, connected: true, id: "pad-" + index, mapping: "standard",
      axes: [], buttons: [], vibrationActuator: {
        async playEffect(kind: string, params: {strongMagnitude: number}) {
          effects.push([index, kind, params.strongMagnitude]); return "complete";
        },
        async reset() { effects.push([index, "reset"]); },
      }});
  }
  draw();
  const request = (strong: number) => ({strong, weak: 0, duration_ms: 100});
  preview.dispatchRumble([
    [0, [null, request(1)]],
    [1, [request(.25), null]],
    [1, [request(.75), request(.5)]],
  ], 1);
  assert.deepEqual(effects, [[0, "dual-rumble", .75], [1, "dual-rumble", .5]]);
  preview.dispatchRumble([[1, [{strong: 0, weak: 0, duration_ms: 0}]]], 1);
  assert.deepEqual(effects.at(-1), [0, "reset"]);
  pads[1] = null;
  draw();
  preview.dispatchRumble([[1, [null, request(1)]]], 1);
  assert.equal(effects.filter(([index, kind]) => index === 1 && kind === "dual-rumble").length, 1);
});

test("a replacement at the same pad index resets the old button state before sampling", async () => {
  const {window, pads, calls, draw, step} = await browser();
  pads.push({index: 0, connected: true, id: "pad", mapping: "standard", axes: [], buttons: []});
  draw();
  pads[0].buttons.push({pressed: true});
  draw();
  window.fire("gamepadconnected", {gamepad: {...pads[0]}});
  draw();
  step();
  assert.deepEqual(calls.map(([method, slot, buttons]) => [method, slot, buttons]), [
    ["pad", 0, 0], ["pad", 0, 1], ["disconnect_pad", 0, undefined],
    ["pad", 0, 1], ["advance_frame", 1/60, undefined],
  ]);
});

test("legacy unplug before a tick cancels pad dash but keeps the local jump once", async () => {
  const {canvas, window, pads, calls, draw, step} = await browser(true);
  pads.push({index: 0, connected: true, id: "pad", mapping: "standard", axes: [], buttons: []});
  draw();
  pads[0].buttons = [{pressed: true}, null, {pressed: true}];
  draw();
  window.fire("keydown", {key: " ", code: "Space", target: canvas});
  window.fire("keyup", {code: "Space"});
  pads[0] = null;
  draw();
  step();
  step();
  assert.deepEqual(calls.map(([type, input]) => [type, input.jump, input.dash]),
                   [["legacy", true, false], ["legacy", false, false]]);
});
