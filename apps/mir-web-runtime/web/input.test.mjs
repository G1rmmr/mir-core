// node --experimental-vm-modules --test web/input.test.mjs
// Drive the shipped modules without WebGPU, gamepad hardware or a real window.
// Rust tests cover the frame produced from the calls captured at the wasm boundary.
import assert from "node:assert/strict";
import {readFile} from "node:fs/promises";
import {test} from "node:test";
import vm from "node:vm";

class Surface {
  listeners = {};
  addEventListener(type, listener) { (this.listeners[type] ??= []).push(listener); }
  fire(type, event = {}) {
    for (const listener of this.listeners[type] ?? []) {
      listener({type, target: this, preventDefault() {}, ...event});
    }
  }
  contains(node) { return node === this; }
}

async function load(name, globals, wasm) {
  const context = vm.createContext(globals);
  const source = await readFile(new URL(name, import.meta.url), "utf8");
  const mod = new vm.SourceTextModule(source, {context});
  await mod.link(specifier => {
    assert.equal(specifier, "./wasm/mir_web_runtime.js");
    return new vm.SyntheticModule(["default", ...Object.keys(wasm)], function() {
      this.setExport("default", async () => {});
      for (const [key, value] of Object.entries(wasm)) this.setExport(key, value);
    }, {context});
  });
  await mod.evaluate();
  return mod.namespace;
}

async function browser(legacy = false) {
  let now = 0, tick, draw, ready;
  const calls = [], pads = [];
  class PlaySession {
    record_presentation() {}
    sound_cues() { return "[0,[]]"; }
    frame_json() { return "{}"; }
    play_camera() {}
    presentation_options() { return "{}"; }
    listener_echo() {}
    diagnostics() { return "[]"; }
    advance(_, input) { calls.push(["legacy", JSON.parse(input)]); }
  }
  if (!legacy) {
    for (const name of ["advance_frame", "key", "mouse_buttons", "touch", "pointer", "clear_pointer",
                        "wheel", "commit_text", "arrows", "pad", "disconnect_pad", "clear_input", "click"]) {
      PlaySession.prototype[name] = (...args) => calls.push([name, ...args]);
    }
  }
  const performance = {now: () => now};
  const self = {};
  await load("./runtime-worker.js", {
    self, performance, clearInterval() {}, setInterval(fn) { tick = fn; },
    postMessage(data) {
      if (data.type === "ready") ready = data;
      if (data.type === "error") assert.fail(data.message);
    },
  }, {PlaySession});

  const elements = new Map();
  const find = id => {
    if (!elements.has(id)) elements.set(id, new Surface());
    return elements.get(id);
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
  const worker = { postMessage: data => self.onmessage({data}) };
  const preview = await load("./preview.js", {
    window, document, console, performance, URLSearchParams, location: {search: ""},
    addEventListener: window.addEventListener.bind(window),
    navigator: {getGamepads: () => pads},
    ResizeObserver: class { observe() {} }, Worker: class { constructor() { return worker; } },
    setInterval() {}, requestAnimationFrame(fn) { draw = fn; }, devicePixelRatio: 2,
    fetch: async () => ({ok: true, json: async () => ({scene: {entities: []}})}),
  }, {create_viewport: async () => ({resize() {}, retain_textures() {}, render() {}, pick: () => null})});
  worker.onmessage({data: ready});
  return {canvas, window, document, calls, pads, preview, draw: () => draw(), step() { now += 17; tick(); }};
}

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
  const effects = [];
  const pad = index => ({
    index, connected: true, id: "pad-" + index, mapping: "standard", axes: [.1, -.5, -.2, .4],
    buttons: [{pressed:true}], vibrationActuator: {
      async playEffect(kind, params) { effects.push([index, kind, params.strongMagnitude]); return "complete"; },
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
