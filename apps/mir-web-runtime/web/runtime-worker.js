import init, { PlaySession } from "./wasm/mir_web_runtime.js";
const dt = 1 / 60;
let session, timer, previous, accumulator, tick;
let paused = false, profiling = false, breakAt = null;
let samples = 0, total = 0, peak = 0, since = 0;
const neutral = () => ({ move_x: 0, move_y: 0, jump: false, dash: false });
let clicks = [];
let cues = [];
let rumble = [];
let input = neutral(), local = neutral();
const taps = { actions: new Set() }, localTaps = { actions: new Set() };
function forget(taps) {
    taps.jump = taps.dash = false;
    taps.actions.clear();
}
function observe(previous, next, taps) {
    taps.jump ||= next.jump && !previous.jump;
    taps.dash ||= next.dash && !previous.dash;
    for (const name of next.actions ?? []) {
        if (!previous.actions?.includes(name))
            taps.actions.add(name);
    }
}
function clearLegacyInput() {
    input = neutral();
    local = neutral();
    clicks.length = 0;
    forget(taps);
    forget(localTaps);
}
// Older user-supplied browser players still expose only advance(dt, JSON).
const supportsFrames = typeof PlaySession.prototype.advance_frame === "function";
let frames = false;
function resetSample() {
    samples = total = peak = 0;
    since = performance.now();
}
function step() {
    const start = profiling ? performance.now() : 0;
    if (frames) {
        session.advance_frame(dt);
    }
    else {
        session.advance(dt, JSON.stringify({
            ...input,
            actions: [...new Set([...(input.actions ?? []), ...taps.actions, ...localTaps.actions])],
            clicked_button: clicks.shift() ?? null,
            jump: Boolean(input.jump || taps.jump || localTaps.jump),
            dash: Boolean(input.dash || taps.dash || localTaps.dash),
        }));
        forget(taps);
        forget(localTaps);
    }
    const [generation, sounds] = JSON.parse(session.sound_cues());
    if (sounds.length)
        cues.push({ generation, sounds });
    // Optional for compatible older runtimes. Consume even on a manual debug step.
    const requests = session.take_rumble_requests?.();
    if (requests && !paused && frames)
        rumble.push(JSON.parse(requests));
    if (profiling) {
        const elapsed = performance.now() - start;
        samples++;
        total += elapsed;
        peak = Math.max(peak, elapsed);
    }
    tick++;
    if (tick === breakAt) {
        paused = true;
        session.clear_pad_input?.();
        breakAt = null;
        postMessage({ type: "breakpoint", target: null });
    }
}
function publish() {
    const scene = session.frame_json();
    const particleDraws = session.particle_draws_json?.();
    postMessage({ type: "frame", scene, particleDraws, camera: session.play_camera(), tick, paused, options: JSON.parse(session.presentation_options()), echo: session.listener_echo(), diagnostics: JSON.parse(session.diagnostics()), cues, rumble: paused ? [] : rumble });
    cues = [];
    rumble = [];
}
function advance() {
    const now = performance.now();
    if (!paused) {
        accumulator += Math.min((now - previous) / 1000, 0.1);
        let advanced = false;
        for (let i = 0; i < 5 && !paused && accumulator >= dt; i++) {
            step();
            advanced = true;
            accumulator -= dt;
        }
        accumulator = Math.min(accumulator, dt);
        if (advanced)
            publish();
    }
    previous = now;
    if (now - since >= 500) {
        if (profiling || paused)
            postMessage({ type: "sample", samples, total, peak, tick, paused });
        resetSample();
    }
}
function fail(error) {
    clearInterval(timer);
    session?.free();
    session = null;
    postMessage({ type: "error", message: String(error) });
}
await init();
self.onmessage = ({ data }) => {
    try {
        if (data.type === "start") {
            clearInterval(timer);
            session?.free();
            clearLegacyInput();
            cues = [];
            rumble = [];
            frames = supportsFrames;
            session = new PlaySession(JSON.stringify(data.project));
            session.record_presentation(0, 0, data.aspect);
            previous = performance.now();
            accumulator = tick = 0;
            paused = profiling = false;
            breakAt = null;
            resetSample();
            timer = setInterval(() => { try {
                advance();
            }
            catch (error) {
                fail(error);
            } }, 1000 * dt);
        }
        else if (data.type === "click") {
            if (session && frames)
                session.click(data.id);
            else if (clicks.length < 32)
                clicks.push(data.id);
        }
        else if (data.type === "input") {
            frames = false;
            if (data.disconnected)
                forget(taps);
            observe(input, data.input, taps);
            observe(local, data.local ?? data.input, localTaps);
            local = data.local ?? data.input;
            input = data.input;
        }
        else if (data.type === "clear-input") {
            if (session && frames)
                session.clear_input();
            clearLegacyInput();
        }
        else if (session && frames && data.type === "device") {
            switch (data.kind) {
                case "key":
                    session.key(data.code, data.down);
                    break;
                case "arrows":
                    session.arrows(data.directions);
                    break;
                case "pointer":
                    session.pointer(data.x, data.y, data.width, data.height);
                    break;
                case "leave":
                    session.clear_pointer();
                    break;
                case "mouse":
                    session.mouse_buttons(data.buttons);
                    break;
                case "wheel":
                    session.wheel(data.x, data.y);
                    break;
                case "touch":
                    session.touch(data.id, data.phase, data.x, data.y, data.width, data.height);
                    break;
                case "text":
                    session.commit_text(data.text);
                    break;
                case "pad":
                    session.pad(data.slot, data.buttons, data.lx, data.ly, data.rx, data.ry);
                    break;
                case "disconnect":
                    session.disconnect_pad(data.slot);
                    break;
            }
        }
        else if (session && data.type === "pause") {
            paused = data.paused;
            session.clear_pad_input?.();
            previous = performance.now();
            accumulator = 0;
            postMessage({ type: "debug-state", paused, tick });
        }
        else if (session && data.type === "step" && paused) {
            step();
            publish();
        }
        else if (session && data.type === "breakpoint") {
            breakAt = Number.isSafeInteger(data.target) && data.target > tick ? data.target : null;
            postMessage({ type: "breakpoint", target: breakAt });
        }
        else if (session && data.type === "toggle-settings") {
            session.toggle_settings();
        }
        else if (session && data.type === "move-window") {
            session.move_debug_window(data.id, data.dx, data.dy);
        }
        else if (session && data.type === "toggle-debug") {
            session.toggle_debug();
        }
        else if (session && data.type === "presentation") {
            session.record_presentation(data.elapsed, data.frames, data.aspect);
        }
        else if (session && data.type === "profile") {
            profiling = data.enabled;
            resetSample();
        }
        else if (data.type === "stop") {
            clearInterval(timer);
            session?.free();
            session = null;
        }
    }
    catch (error) {
        fail(error);
    }
};
postMessage({ type: "ready", frames: supportsFrames });
