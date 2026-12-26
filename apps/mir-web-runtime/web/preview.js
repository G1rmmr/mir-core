import init, { create_viewport } from "./wasm/mir_web_runtime.js";
const canvas = document.getElementById("game"), status = document.getElementById("status");
let viewport, worker, scene = null, particleDraws, ready = false, pending = null, parentOrigin = null, nonce = null, lastHeartbeat = performance.now(), lastDiagnostics = "";
const debug = document.querySelector("#debug");
const pauseButton = document.querySelector("#pause");
const stepButton = document.querySelector("#step");
const watch = document.querySelector("#watch");
let paused = false, tick = 0, frames = 0, renderMs = 0, sampleStart = 0;
function inspect() {
    if (!debug.open || !scene)
        return;
    const entity = JSON.parse(scene).entities.find(item => item.id === watch.value);
    document.querySelector("#values").textContent = entity
        ? JSON.stringify({ transform: entity.transform, components: entity.components }, null, 2)
        : "객체 없음";
    document.querySelector("#tick").textContent = String(tick) + " 틱";
}
debug.ontoggle = () => {
    frames = renderMs = 0;
    sampleStart = performance.now();
    worker?.postMessage({ type: "profile", enabled: debug.open });
    inspect();
};
const breakInput = document.querySelector("#break-at");
const breakState = document.querySelector("#break-state");
document.querySelector("#set-break").onclick = () => {
    const target = breakInput.valueAsNumber;
    if (!Number.isSafeInteger(target) || target <= tick) {
        breakState.textContent = "현재 틱보다 큰 정수를 입력하세요.";
        return;
    }
    worker.postMessage({ type: "breakpoint", target });
};
document.querySelector("#clear-break").onclick = () => worker.postMessage({ type: "breakpoint", target: null });
watch.onchange = inspect;
pauseButton.onclick = () => worker?.postMessage({ type: "pause", paused: !paused });
stepButton.onclick = () => worker?.postMessage({ type: "step" });
const keys = new Set(), touch = new Set();
let frameInput = false, mouseButtons = 0;
const fingers = new Set(), virtualArrows = new Map();
const mouseBits = [1, 4, 2, 8, 16]; // DOM button indices to MIR left, right, middle, back, forward.
function device(kind, fields = {}) {
    if (ready && pending && frameInput)
        worker.postMessage({ type: "device", kind, ...fields });
}
const defaults = [["KeyA", "ArrowLeft"], ["KeyD", "ArrowRight"], ["KeyW", "ArrowUp"], ["KeyS", "ArrowDown"], ["Space"], ["ShiftLeft", "ShiftRight"]];
const builtinNames = ["left", "right", "up", "down", "jump", "dash"];
// Each binding row is { name, sources, deadzone }; see mir-engine input/sources.rs for the names.
const toRow = (sources, deadzone = 0.5, name) => ({ name, sources: (sources ?? []).filter(Boolean), deadzone });
let bindings = defaults.map(pair => toRow(pair)), customBindings = [], usesPad = false;
const padNames = ["South", "East", "West", "North", "LeftShoulder", "RightShoulder", "LeftTrigger", "RightTrigger", "Select", "Start", "LeftStick", "RightStick", "DPadUp", "DPadDown", "DPadLeft", "DPadRight", "Mode"];
const axisNames = ["LeftStickX", "LeftStickY", "RightStickX", "RightStickY"];
const mouseNames = ["Mouse:Left", "Mouse:Middle", "Mouse:Right", "Mouse:Back", "Mouse:Forward"];
let pad = null;
const defaultView = {
    mode: "2d",
    center: [0, 0, 0],
    zoom: 6,
    yaw: 0.6,
    pitch: 0.5,
    grid: false,
};
let fallbackViewJson = JSON.stringify(defaultView);
let viewJson = fallbackViewJson;
const expectedParent = new URLSearchParams(location.search).get("parent");
function notify(message) {
    if (parentOrigin)
        parent.postMessage({ ...message, nonce }, parentOrigin);
}
let padButtons = 0, waitForPadRelease = true;
let gamepadsAvailable = true;
function held(source, deadzone) {
    if (source.startsWith("Pad:")) {
        const index = padNames.indexOf(source.slice(4));
        return pad != null && index >= 0 && pad.buttons[index];
    }
    if (source.startsWith("PadAxis:")) {
        const index = axisNames.indexOf(source.slice(8, -1));
        if (pad == null || index < 0)
            return false;
        return source.endsWith("+") ? pad.axes[index] >= deadzone : pad.axes[index] <= -deadzone;
    }
    return keys.has(source);
}
const rowHeld = (row) => row != null && row.sources.some(source => held(source, row.deadzone));
function active(action) {
    return (!usesPad && (padButtons & (1 << action)) !== 0) ||
        rowHeld(bindings[action]) ||
        (bindings[action] != null && touch.has(action));
}
// Compatibility path for exports using a pre-frame runtime template.
function disconnectLegacyPad() {
    pad = null;
    padButtons = 0;
    waitForPadRelease = true;
    input(true);
}
function pollLegacyGamepad() {
    if (!gamepadsAvailable)
        return;
    let buttons = 0, next = null;
    // Without focus the pad reads as released, and a pending release wait stays until a
    // focused sample shows every bound control let go.
    if (document.hidden || !document.hasFocus() || debug.contains(document.activeElement)) {
        if (pad)
            disconnectLegacyPad();
        return;
    }
    {
        let pads;
        try {
            pads = navigator.getGamepads?.();
        }
        catch {
            // Gamepad access can be denied to the editor's cross-origin preview.
            disconnectLegacyPad();
            gamepadsAvailable = false;
            return;
        }
        for (let i = 0; i < (pads?.length ?? 0); i++) {
            const pad = pads[i];
            if (pad?.mapping !== "standard" || !pad.connected)
                continue;
            const x = pad.axes[0], y = pad.axes[1];
            if (x <= -0.5 || pad.buttons[14]?.pressed)
                buttons |= 1;
            if (x >= 0.5 || pad.buttons[15]?.pressed)
                buttons |= 2;
            if (y <= -0.5 || pad.buttons[12]?.pressed)
                buttons |= 4;
            if (y >= 0.5 || pad.buttons[13]?.pressed)
                buttons |= 8;
            if (pad.buttons[0]?.pressed)
                buttons |= 16;
            if (pad.buttons[2]?.pressed || pad.buttons[5]?.pressed)
                buttons |= 32;
            // Standard gamepads report Y down; bindings use up as +.
            next = {
                index: i, id: pad.id,
                buttons: padNames.map((_, index) => !!pad.buttons[index]?.pressed),
                axes: [pad.axes[0] ?? 0, -(pad.axes[1] ?? 0), pad.axes[2] ?? 0, -(pad.axes[3] ?? 0)],
            };
            break;
        }
    }
    if (pad && (next?.index !== pad.index || next?.id !== pad.id))
        disconnectLegacyPad();
    if (!next)
        return;
    if (waitForPadRelease) {
        const previous = pad;
        pad = next;
        const boundHeld = next != null && [...bindings, ...customBindings].some(row => row?.sources.some(source => source.startsWith("Pad") && held(source, row.deadzone)));
        pad = previous;
        waitForPadRelease = buttons !== 0 || (next?.buttons.some(Boolean) ?? false) || boundHeld;
        return;
    }
    const changed = usesPad && JSON.stringify(next) !== JSON.stringify(pad);
    pad = next;
    if (buttons !== padButtons || changed) {
        padButtons = buttons;
        input();
    }
}
function input(disconnected = false) {
    if (frameInput)
        return;
    const local = (row) => row?.sources.some(source => keys.has(source));
    worker?.postMessage({
        type: "input",
        disconnected,
        local: { jump: local(bindings[4]), dash: local(bindings[5]), actions: customBindings.filter(local).map(r => r.name) },
        input: {
            move_x: Number(active(1)) - Number(active(0)),
            move_y: Number(active(2)) - Number(active(3)),
            jump: active(4), dash: active(5),
            actions: customBindings.filter(rowHeld).map(row => row.name),
        },
    });
}
// Preserve slot assignments across disconnects. The first free slot is
// assigned only to a new pad; a second player's pad never takes over slot 0.
const slots = Array.from({ length: 4 }, () => ({ index: -1, id: "", active: false, actuator: null }));
function stopRumble(pad) {
    try {
        pad.actuator?.reset?.()?.catch?.(() => { });
    }
    catch { }
    pad.actuator = null;
}
function stopPad(pad) {
    stopRumble(pad);
    pad.active = false;
}
function releasePad(slot) {
    const pad = slots[slot];
    if (pad.index < 0)
        return;
    stopPad(pad);
    pad.index = -1;
    pad.id = "";
    device("disconnect", { slot });
}
function releasePads() {
    for (let slot = 0; slot < slots.length; slot++)
        releasePad(slot);
}
function pollGamepad() {
    if (!ready || !pending || !gamepadsAvailable)
        return;
    if (!frameInput)
        return pollLegacyGamepad();
    if (document.hidden || !document.hasFocus() || debug.contains(document.activeElement)) {
        if (slots.some(pad => pad.active))
            clearGameInput();
        return;
    }
    let pads;
    try {
        pads = navigator.getGamepads?.();
    }
    catch {
        releasePads();
        gamepadsAvailable = false;
        return;
    }
    for (let slot = 0; slot < slots.length; slot++) {
        const previous = slots[slot];
        if (previous.index < 0)
            continue;
        const pad = pads?.[previous.index];
        if (!pad?.connected || pad.mapping !== "standard" || pad.id !== previous.id)
            releasePad(slot);
    }
    for (let index = 0; index < (pads?.length ?? 0); index++) {
        const pad = pads[index];
        if (!pad?.connected || pad.mapping !== "standard")
            continue;
        let slot = slots.findIndex(s => s.index === index);
        const fresh = slot < 0;
        if (fresh)
            slot = slots.findIndex(s => s.index < 0);
        if (slot < 0)
            continue;
        let buttons = 0;
        for (let i = 0; i < padNames.length; i++) {
            if (pad.buttons[i]?.pressed)
                buttons |= 1 << i;
        }
        const lx = pad.axes[0] || 0, ly = -(pad.axes[1] || 0);
        const rx = pad.axes[2] || 0, ry = -(pad.axes[3] || 0);
        const previous = slots[slot];
        if (previous.active && buttons === previous.buttons && lx === previous.lx && ly === previous.ly &&
            rx === previous.rx && ry === previous.ry)
            continue;
        Object.assign(previous, { index, id: pad.id, active: true, buttons, lx, ly, rx, ry });
        device("pad", { slot, buttons, lx, ly, rx, ry });
    }
}
// A replacement may reuse the same index and model name between two polls.
for (const type of ["gamepadconnected", "gamepaddisconnected"]) {
    addEventListener(type, ({ gamepad }) => {
        if (!frameInput && pad?.index === gamepad.index)
            disconnectLegacyPad();
        const slot = slots.findIndex(s => s.index === gamepad.index);
        if (slot >= 0)
            releasePad(slot);
    });
}
// Opt-in browser output. Never vibrate on connection or in response to parent messages.
export async function rumble(slot, strong, weak, durationMs) {
    const assigned = slots[slot];
    if (!Number.isInteger(slot) || !assigned?.active ||
        document.hidden || !document.hasFocus() || debug.contains(document.activeElement) ||
        ![strong, weak, durationMs].every(Number.isFinite))
        return false;
    try {
        const pad = navigator.getGamepads?.()?.[assigned.index];
        const actuator = pad?.vibrationActuator;
        if (!pad?.connected || pad.id !== assigned.id || !actuator?.playEffect)
            return false;
        if (durationMs <= 0 || (strong <= 0 && weak <= 0)) {
            if (actuator.reset) {
                assigned.actuator = null;
                await actuator.reset();
                return true;
            }
        }
        assigned.actuator = actuator;
        const clamp = (n) => Math.min(1, Math.max(0, n));
        const result = await actuator.playEffect("dual-rumble", {
            duration: Math.max(0, Math.min(durationMs, 5000)), startDelay: 0,
            strongMagnitude: clamp(strong), weakMagnitude: clamp(weak),
        });
        return result === "complete";
    }
    catch {
        return false;
    }
}
// One request per slot per published frame; ignore output from a replaced scene.
export function dispatchRumble(batches, generation) {
    if (!batches.length)
        return;
    const latest = [null, null, null, null];
    for (const [scene, requests] of batches) {
        if (scene !== generation)
            continue;
        for (let slot = 0; slot < latest.length; slot++) {
            if (requests[slot])
                latest[slot] = requests[slot];
        }
    }
    for (let slot = 0; slot < latest.length; slot++) {
        const request = latest[slot];
        if (request)
            void rumble(slot, request.strong, request.weak, request.duration_ms);
    }
}
let gameDebug = false, presentedSince = null, presentedCount = 0;
let gameSounds = {}, audioGeneration = null, renderSize = null;
let soundGains = new Map(), mix = {};
let soundContext, echoGain, echoMix = 0, pressedButton;
let soundScene;
function pickButton(event) {
    if (!scene || !viewport)
        return null;
    const r = canvas.getBoundingClientRect();
    const id = viewport.pick(scene, viewJson, event.clientX - r.left, event.clientY - r.top, r.width, r.height);
    return id && JSON.parse(scene).entities.some(e => e.id === id && e.ui?.kind === "button") ? id : null;
}
let pointerId = null, drag = null;
function clearPointer() { drag = pressedButton = pointerId = null; }
function point(event, phase) {
    if (!frameInput)
        return;
    const rect = canvas.getBoundingClientRect();
    const x = (event.clientX - rect.left) / Math.max(1, rect.width);
    const y = (event.clientY - rect.top) / Math.max(1, rect.height);
    const width = canvas.width, height = canvas.height;
    if (event.pointerType === "touch") {
        const id = event.pointerId;
        if (phase === 0) {
            if (fingers.size >= 8)
                return;
            fingers.add(id);
            canvas.setPointerCapture(id);
        }
        else if (!fingers.has(id))
            return;
        if (phase >= 2)
            fingers.delete(id);
        device("touch", { id, phase, x, y, width, height });
    }
    else {
        device("pointer", { x, y, width, height });
    }
}
canvas.addEventListener("pointerdown", e => {
    if (e.pointerType === "touch" && frameInput) {
        // Suppress compatibility mouse events for a finger, but keep game UI picking.
        e.preventDefault();
        canvas.focus({ preventScroll: true });
    }
    point(e, 0);
    if (e.button !== 0 || pointerId !== null)
        return;
    pointerId = e.pointerId;
    pressedButton = pickButton(e);
    if (pressedButton && viewport.is_debug_header(pressedButton)) {
        drag = { x: e.clientX, y: e.clientY };
        worker.postMessage({ type: "move-window", id: pressedButton, dx: 0, dy: 0 });
    }
    canvas.setPointerCapture(e.pointerId);
});
canvas.addEventListener("pointermove", e => {
    point(e, 1);
    if (e.pointerId !== pointerId || !drag)
        return;
    const scale = 10 / Math.max(1, canvas.getBoundingClientRect().height);
    worker.postMessage({ type: "move-window", id: pressedButton, dx: (e.clientX - drag.x) * scale, dy: (e.clientY - drag.y) * scale });
    drag = { x: e.clientX, y: e.clientY };
});
canvas.addEventListener("pointerup", e => {
    point(e, 2);
    if (e.pointerId !== pointerId)
        return;
    if (!drag && pressedButton && pressedButton === pickButton(e))
        worker?.postMessage({ type: "click", id: pressedButton });
    clearPointer();
});
// Mouse buttons are binding sources; a left press on a game button is a click instead.
const boundMouse = (name) => [...bindings, ...customBindings].some(row => row?.sources.includes(name));
canvas.addEventListener("mousedown", e => {
    const name = mouseNames[e.button];
    if (!name || (e.button === 0 && pickButton(e)))
        return;
    const bound = boundMouse(name);
    if (bound && e.button !== 0)
        e.preventDefault();
    if (frameInput) {
        mouseButtons |= mouseBits[e.button];
        device("mouse", { buttons: mouseButtons });
        return;
    }
    if (!bound)
        return;
    keys.add(name);
    input();
});
addEventListener("mouseup", e => {
    const name = mouseNames[e.button];
    if (frameInput && (mouseButtons & mouseBits[e.button])) {
        mouseButtons &= ~mouseBits[e.button];
        if (e.button > 2 && boundMouse(name))
            e.preventDefault();
        device("mouse", { buttons: mouseButtons });
        return;
    }
    if (name && keys.delete(name)) {
        if (e.button > 2)
            e.preventDefault();
        input();
    }
});
canvas.addEventListener("contextmenu", e => { if (boundMouse("Mouse:Right"))
    e.preventDefault(); });
canvas.addEventListener("pointerleave", e => {
    if (e.pointerType !== "touch")
        device("leave");
});
function cancelPointer(e) {
    if (fingers.has(e.pointerId))
        point(e, 3);
    if (e.pointerId === pointerId)
        clearPointer();
    if (e.type === "pointercancel" && e.pointerType !== "touch") {
        mouseButtons = 0;
        device("mouse", { buttons: 0 });
        device("leave");
    }
}
canvas.addEventListener("lostpointercapture", cancelPointer);
canvas.addEventListener("pointercancel", cancelPointer);
canvas.addEventListener("wheel", e => {
    if (!frameInput || e.ctrlKey || e.metaKey)
        return;
    e.preventDefault();
    point(e, 1);
    const unit = (size) => e.deltaMode === 1 ? 1 : e.deltaMode === 2 ? size / 40 : 1 / 40;
    // Like winit, both axes are positive when the content moves right or down.
    device("wheel", { x: -e.deltaX * unit(canvas.clientWidth), y: -e.deltaY * unit(canvas.clientHeight) });
}, { passive: false });
async function startAudio(activeScene, sounds) {
    soundGains = new Map();
    soundScene = null;
    const previous = soundContext;
    soundContext = echoGain = null;
    echoMix = 0;
    if (previous)
        void previous.close().catch(console.warn);
    if (!Object.keys(sounds).length)
        return;
    const ctx = new AudioContext();
    soundContext = ctx;
    const delay = ctx.createDelay(1), feedback = ctx.createGain(), wet = ctx.createGain();
    delay.delayTime.value = 0.18;
    feedback.gain.value = 0.34;
    wet.gain.value = 0;
    delay.connect(feedback).connect(delay);
    delay.connect(wet).connect(ctx.destination);
    echoGain = wet;
    const scene = {
        ctx, delay, sounds, decoded: new Map(), voices: 0,
        sources: new Map(activeScene.entities.filter(entity => entity.sound?.source)
            .map(entity => [entity.id, entity.sound])),
    };
    soundScene = scene;
    for (const [id, source] of scene.sources) {
        if (source.autoplay !== false)
            void playSound(scene, id, 1, true);
    }
}
async function playSound(scene, id, cueGain, autoplay) {
    const sound = scene.sources.get(id);
    const content = sound && scene.sounds[sound.source];
    if (!content || scene.voices >= 128)
        return;
    scene.voices++;
    let playing = false;
    try {
        const { ctx, delay, decoded } = scene;
        if (!decoded.has(sound.source)) {
            const data = Uint8Array.from(atob(content), char => char.charCodeAt(0));
            decoded.set(sound.source, ctx.decodeAudioData(data.buffer));
        }
        const buffer = await decoded.get(sound.source);
        if (soundScene !== scene)
            return;
        const clip = sound.clip ?? {};
        const start = clip.start ?? 0;
        const end = Math.min(buffer.duration, clip.breakpoint ?? clip.end ?? buffer.duration);
        if (end <= start)
            return;
        const source = ctx.createBufferSource(), gain = ctx.createGain();
        source.buffer = buffer;
        gain.gain.value = (mix[id] ?? sound.volume ?? 1) * cueGain;
        source.connect(gain);
        gain.connect(ctx.destination);
        gain.connect(delay);
        source.loop = Boolean(autoplay && clip.looping && clip.breakpoint == null);
        source.loopStart = start;
        source.loopEnd = end;
        source.onended = () => {
            scene.voices--;
            if (soundGains.get(id) === gain)
                soundGains.delete(id);
            gain.disconnect();
        };
        if (source.loop)
            source.start(0, start);
        else
            source.start(0, start, end - start);
        playing = true;
        if (autoplay)
            soundGains.set(id, gain);
    }
    catch (error) {
        console.warn(sound.source, error);
    }
    finally {
        if (!playing)
            scene.voices--;
    }
}
function resumeAudio() { if (!paused && soundContext?.state === "suspended")
    void soundContext.resume().catch(console.warn); }
addEventListener("pointerdown", resumeAudio);
addEventListener("keydown", resumeAudio);
function start(project, textures = {}, sounds = {}, atlas = null, fonts = {}, msdf = []) {
    const lightLimit = project.settings?.light_limit ?? 4;
    if (typeof viewport.set_light_limit === "function")
        viewport.set_light_limit(lightLimit);
    else if (lightLimit !== 4)
        throw new Error("This player cannot configure the 2D light limit.");
    const fontPaths = project.settings?.ui_fonts ?? [];
    if (typeof viewport.set_ui_fonts === "function") {
        viewport.set_ui_fonts(JSON.stringify(fontPaths), JSON.stringify(fonts));
    }
    else if (fontPaths.length) {
        throw new Error("This player cannot load the game's packaged UI fonts.");
    }
    if (typeof viewport.set_ui_msdf === "function")
        viewport.set_ui_msdf(JSON.stringify(msdf));
    clearGameInput();
    releasePads();
    gameSounds = sounds;
    audioGeneration = null;
    void startAudio({ entities: [] }, {}).catch(console.warn);
    // Exported packages may keep sprite images on atlas pages instead of separate PNGs.
    const packed = Object.keys(atlas?.placements ?? {});
    viewport.retain_textures(JSON.stringify([...Object.keys(textures), ...packed]));
    // Always replace the pages, so that a game without an atlas drops the previous one.
    // A player built before atlas support has no set_atlas; its exports carry no atlas.
    if (typeof viewport.set_atlas === "function")
        viewport.set_atlas(JSON.stringify(atlas ?? { pages: [], placements: {} }), JSON.stringify(project.textures ?? {}));
    for (const [id, data] of Object.entries(textures)) {
        viewport.set_texture(id, Uint8Array.from(atob(data), (c) => c.charCodeAt(0)));
    }
    const stored = project.settings?.bindings ?? defaults;
    if (Array.isArray(stored[0])) {
        bindings = stored.map(pair => toRow(pair));
        customBindings = [];
    }
    else {
        // A row holds two `keys` slots, or a `sources` list once it has more.
        const normal = (row) => row && toRow(row.keys ?? row.sources, (row.deadzone ?? 500) / 1000, row.name);
        bindings = builtinNames.map(name => normal(stored.find(row => row.name === name)));
        customBindings = stored.filter(row => !builtinNames.includes(row.name)).map(normal);
    }
    usesPad = [...bindings, ...customBindings].some(row => row?.sources.some(source => source.startsWith("Pad")));
    pending = project;
    scene = JSON.stringify(project.scene);
    particleDraws = undefined;
    viewJson = fallbackViewJson;
    if (ready) {
        worker.postMessage({ type: "start", project, aspect: canvas.width / canvas.height });
        lastHeartbeat = performance.now();
        status.textContent = "";
        canvas.focus();
    }
}
try {
    await init();
    viewport = await create_viewport(canvas);
    const resize = () => {
        const dpr = Math.min(devicePixelRatio, 2);
        const scale = renderSize ? Math.min(renderSize[0] / Math.max(1, canvas.clientWidth), renderSize[1] / Math.max(1, canvas.clientHeight)) : dpr;
        canvas.width = Math.max(1, Math.round(canvas.clientWidth * scale));
        canvas.height = Math.max(1, Math.round(canvas.clientHeight * scale));
        viewport.resize(canvas.width, canvas.height);
        worker?.postMessage({ type: "presentation", elapsed: 0, frames: 0, aspect: canvas.width / canvas.height });
    };
    new ResizeObserver(resize).observe(canvas);
    resize();
    worker = new Worker("./runtime-worker.js", { type: "module" });
    worker.onmessage = ({ data }) => {
        lastHeartbeat = performance.now();
        if (data.type === "ready") {
            frameInput = data.frames === true;
            ready = true;
            if (pending) {
                worker.postMessage({ type: "start", project: pending, aspect: canvas.width / canvas.height });
                status.textContent = "";
                canvas.focus();
            }
        }
        if (data.type === "frame" || data.type === "debug-state" || data.type === "sample") {
            tick = data.tick;
            if (paused !== data.paused) {
                paused = data.paused;
                if (paused) {
                    slots.forEach(stopRumble);
                    void soundContext?.suspend().catch(console.warn);
                }
                else
                    resumeAudio();
                pauseButton.textContent = paused ? "계속 실행" : "일시정지";
                stepButton.disabled = !paused;
            }
        }
        if (data.type === "breakpoint") {
            breakState.textContent = data.target ? data.target + " 틱에서 정지 예정" : "";
            document.querySelector("#clear-break").disabled = data.target === null;
        }
        if (data.type === "debug-state")
            inspect();
        if (data.type === "sample" && debug.open) {
            const now = performance.now();
            const fps = frames * 1000 / Math.max(1, now - sampleStart);
            const ms = (value) => value.toFixed(2) + " ms";
            const avg = data.samples ? ms(data.total / data.samples) : "—";
            document.querySelector("#profile").textContent = [
                "렌더 FPS  " + fps.toFixed(1),
                "렌더 호출 CPU 평균  " + (frames ? ms(renderMs / frames) : "—"),
                "시뮬레이션 틱 평균 / 최대  " + avg + " / " + (data.samples ? ms(data.peak) : "—"),
            ].join("\n");
            frames = renderMs = 0;
            sampleStart = now;
            inspect();
        }
        if (data.type === "frame") {
            if (debug.hidden && window.parent !== window) {
                debug.hidden = false;
                watch.replaceChildren(...pending.scene.entities.map(e => new Option(e.name, e.id)));
            }
            scene = data.scene;
            particleDraws = data.particleDraws;
            const opts = data.options;
            if (gameDebug !== opts.debug) {
                gameDebug = opts.debug;
                presentedSince = null;
                presentedCount = 0;
            }
            mix = opts.gains;
            if (audioGeneration !== opts.generation) {
                slots.forEach(stopRumble);
                audioGeneration = opts.generation;
                const active = [pending.scene, ...(pending.flow?.scenes ?? [])].find(s => s.id === opts.scene);
                if (active) {
                    void startAudio(active, gameSounds).catch(console.warn);
                    watch.replaceChildren(...active.entities.map(e => new Option(e.name, e.id)));
                }
            }
            for (const [id, gain] of soundGains) {
                const next = mix[id] ?? 0;
                if (gain.gain.value !== next)
                    gain.gain.value = next;
            }
            for (const batch of data.cues ?? []) {
                if (soundScene && batch.generation === audioGeneration) {
                    for (const cue of batch.sounds)
                        void playSound(soundScene, cue.sound, cue.gain, false);
                }
            }
            if (!paused)
                dispatchRumble(data.rumble ?? [], opts.generation);
            if (String(renderSize) !== String(opts.resolution)) {
                renderSize = opts.resolution;
                resize();
            }
            // A runtime view is a complete view value; missing optional fields reset on
            // a cut. Keep the Rust JSON opaque to preserve 64-bit integer camera masks.
            viewJson = data.camera ?? fallbackViewJson;
            if (echoGain && data.echo !== echoMix) {
                echoMix = data.echo;
                echoGain.gain.setTargetAtTime(echoMix * 0.72, soundContext.currentTime, 0.012);
            }
            if (paused)
                inspect();
            const current = JSON.stringify(data.diagnostics);
            if (current !== lastDiagnostics) {
                document.querySelector("#errors").textContent = data.diagnostics.map(d => [d.file, d.entity, d.message].filter(Boolean).join(" · ")).join("\n");
                lastDiagnostics = current;
                notify({ type: "diagnostics", items: data.diagnostics });
            }
        }
        if (data.type === "error") {
            status.textContent = data.message;
            notify(data);
        }
    };
    worker.onerror = (event) => {
        status.textContent = event.message;
        notify({ type: "error", message: event.message });
    };
    function frame() {
        pollGamepad();
        if (scene) {
            try {
                const start = debug.open ? performance.now() : 0;
                if (particleDraws !== undefined) {
                    if (typeof viewport.render_with_particles !== "function")
                        throw new Error("This browser renderer cannot receive particle rows.");
                    viewport.render_with_particles(scene, viewJson, particleDraws, undefined);
                }
                else {
                    viewport.render(scene, viewJson, undefined);
                }
                if (gameDebug && !document.hidden) {
                    const now = performance.now();
                    if (presentedSince === null) {
                        presentedSince = now;
                        worker.postMessage({ type: "presentation", elapsed: 0, frames: 0, aspect: canvas.width / canvas.height });
                    }
                    else {
                        presentedCount++;
                        const elapsed = now - presentedSince;
                        if (elapsed >= 400) {
                            worker.postMessage({ type: "presentation", elapsed, frames: presentedCount, aspect: canvas.width / canvas.height });
                            presentedSince = now;
                            presentedCount = 0;
                        }
                    }
                }
                if (debug.open) {
                    renderMs += performance.now() - start;
                    frames++;
                }
            }
            catch (error) {
                status.textContent = String(error);
            }
        }
        requestAnimationFrame(frame);
    }
    requestAnimationFrame(frame);
    setInterval(() => {
        if (ready &&
            pending &&
            !document.hidden &&
            performance.now() - lastHeartbeat > 10000) {
            worker.terminate();
            pending = null;
            status.textContent = "응답 없는 게임 실행을 중단했습니다.";
            notify({ type: "error", message: status.textContent });
        }
    }, 1000);
    if (window.parent === window) {
        const response = await fetch("./game.json");
        if (!response.ok)
            throw Error("game.json을 불러오지 못했습니다. HTTP(S) 서버로 실행하세요.");
        const game = await response.json();
        start(game.project || game, game.project ? game.textures : {}, game.sounds, game.atlas, game.ui_fonts, game.ui_msdf);
    }
    else if (expectedParent)
        parent.postMessage({ type: "preview-ready" }, expectedParent);
}
catch (error) {
    status.textContent = String(error);
    notify({ type: "error", message: String(error) });
}
let playShortcut = "";
window.addEventListener("message", ({ source, origin, data }) => {
    if (source === parent &&
        origin === expectedParent &&
        data?.type === "shortcuts" &&
        data.nonce === nonce) {
        playShortcut =
            typeof data.play_shortcut === "string" ? data.play_shortcut : "";
        return;
    }
    if (source !== parent ||
        !data ||
        data.type !== "start" ||
        typeof data.nonce !== "string")
        return;
    if (origin !== expectedParent)
        return;
    parentOrigin = origin;
    nonce = data.nonce;
    playShortcut =
        typeof data.play_shortcut === "string" ? data.play_shortcut : "";
    fallbackViewJson = JSON.stringify({ ...defaultView, ...data.view, grid: false });
    viewJson = fallbackViewJson;
    try {
        start(data.project, data.textures, data.sounds, data.atlas, data.ui_fonts, data.ui_msdf);
    }
    catch (error) {
        status.textContent = String(error);
        notify({ type: "error", message: String(error) });
    }
});
document.addEventListener("visibilitychange", () => { presentedSince = null; presentedCount = 0; });
// Only the game surface may commit text. Debugger edits and IME preedit must
// never become in-game text, including when a command shortcut is handled.
canvas.addEventListener("compositionend", event => {
    if (event.data && document.activeElement === canvas && !document.hidden && document.hasFocus()) {
        device("text", { text: event.data.slice(0, 64) });
    }
});
addEventListener("keydown", (event) => {
    if (event.isComposing || event.keyCode === 229 || debug.contains(event.target))
        return;
    if ((event.code === "F3" || event.code === "Escape") && !event.altKey && !event.ctrlKey && !event.metaKey && !event.shiftKey) {
        event.preventDefault();
        if (!event.repeat) {
            clearPointer();
            worker?.postMessage({ type: event.code === "Escape" ? "toggle-settings" : "toggle-debug" });
        }
        return;
    }
    const key = event.key.length === 1 ? event.key.toUpperCase() : event.key;
    const binding = `${event.ctrlKey || event.metaKey ? "Ctrl+" : ""}${event.altKey ? "Alt+" : ""}${event.shiftKey ? "Shift+" : ""}${key}`;
    if (event.isTrusted &&
        !event.isComposing &&
        playShortcut &&
        binding === playShortcut &&
        parentOrigin &&
        window.parent !== window) {
        event.preventDefault();
        event.stopPropagation();
        if (!event.repeat)
            notify({ type: "editor-shortcut", action: "play" });
        return;
    }
    if (frameInput && event.target === canvas && !event.metaKey &&
        ((!event.ctrlKey && !event.altKey) || event.getModifierState?.("AltGraph")) &&
        event.key && event.key.length <= 2 && Array.from(event.key).length === 1) {
        device("text", { text: event.key });
    }
    if ([...bindings, ...customBindings].some(row => row?.sources.includes(event.code))) {
        event.preventDefault();
        if (event.repeat || keys.has(event.code))
            return;
        keys.add(event.code);
        if (frameInput)
            device("key", { code: event.code, down: true });
        else
            input();
    }
});
addEventListener("keyup", (event) => {
    if (!keys.delete(event.code))
        return;
    if (frameInput)
        device("key", { code: event.code, down: false });
    else
        input();
});
function clearGameInput() {
    clearPointer();
    // Keep the physical slot reservation through a focus change, but reacquire
    // all levels and wait for neutral samples when the preview becomes active.
    slots.forEach(stopPad);
    padButtons = 0;
    pad = null;
    waitForPadRelease = true;
    mouseButtons = 0;
    keys.clear();
    touch.clear();
    fingers.clear();
    virtualArrows.clear();
    worker?.postMessage({ type: "clear-input" });
}
addEventListener("blur", clearGameInput);
debug.addEventListener("focusin", clearGameInput);
document.addEventListener("visibilitychange", () => {
    clearGameInput();
    lastHeartbeat = performance.now();
});
function updateArrows() {
    let directions = 0;
    touch.clear();
    for (const action of virtualArrows.values()) {
        touch.add(action);
        directions |= 1 << action;
    }
    if (frameInput)
        device("arrows", { directions });
    else
        input();
}
for (const button of document.querySelectorAll("[data-action]")) {
    button.addEventListener("pointerdown", (event) => {
        button.setPointerCapture(event.pointerId);
        virtualArrows.set(event.pointerId, Number(button.dataset.action));
        updateArrows();
    });
    for (const type of ["pointerup", "pointercancel", "lostpointercapture"])
        button.addEventListener(type, event => {
            if (virtualArrows.delete(event.pointerId))
                updateArrows();
        });
}
