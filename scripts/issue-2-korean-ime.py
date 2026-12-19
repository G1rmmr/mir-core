"""Exercise the real IBus/XIM stack with the native player in an isolated X11 session."""
import base64
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from PIL import ImageChops, ImageGrab

title = "MIR native Korean IME verification"
field = "21aa0200-0000-4000-8000-000000000011"

def run(*args):
    return subprocess.check_output(args, text=True, timeout=20).strip()

def xdotool(*args):
    return run("xdotool", *args)

os.environ["XMODIFIERS"] = "@im=ibus"
os.environ["LC_ALL"] = "C.UTF-8"
run("gsettings", "set", "org.freedesktop.ibus.engine.hangul", "initial-input-mode", "hangul")
print("Configured Hangul input mode")
with tempfile.TemporaryDirectory(prefix="mir-korean-ime-") as root:
    root = Path(root)
    game = root / "game.json"
    trace = root / "trace.json"
    script = "scripts/probe.rs"
    guest = root / "probe.wat"
    module = root / "probe.wasm"
    guest.write_text("""(module
      (import "mir_v2" "input_text" (func $read (param i32 i32) (result i32)))
      (memory (export "memory") 1)
      (func (export "mir_fixed_update") (param f32 f32 f32 i32)
        (drop (call $read (i32.const 0) (i32.const 64)))))
    """)
    run("wat2wasm", str(guest), "-o", str(module))
    game.write_text(json.dumps({
        "schema_version": 2, "id": "21aa0200-0000-4000-8000-000000000013", "name": title,
        "settings": {"two_dimensional": True, "bindings": [{"name": "probe", "keys": ["KeyG", "KeyH"]}]},
        "scripts": {script: "use mir_script::prelude::*; pub fn on_fixed_update(game: &mut Game) { let _ = game.input_text(); }"},
        "rust_modules": {script: base64.b64encode(module.read_bytes()).decode("ascii")},
        "scene": {"id": "21aa0200-0000-4000-8000-000000000014", "name": title,
                  "entities": [{"id": field, "name": "Input", "script": script, "transform": {"position": [0, 0, .3],
                                "rotation": [0, 0, 0, 1], "scale": [1, 1, 1]},
                                "visual": {"shape": "sprite", "size": [8, 1.2, 1], "unlit": True,
                                           "color": [.12, .24, .43, 1]},
                                "ui": {"kind": "text_field", "caption": ""}}]},
    }))
    with subprocess.Popen(["openbox"], stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT) as wm, subprocess.Popen(["ibus-daemon", "--xim", "--replace", "--panel=disable"], stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT) as ibus:
        try:
            for _ in range(20):
                check = subprocess.run(["ibus", "engine", "hangul"], capture_output=True, timeout=4)
                if check.returncode == 0:
                    break
                time.sleep(.25)
            else:
                raise AssertionError(check.stderr.decode())
            assert run("ibus", "engine") == "hangul"
            print("Started IBus XIM with Hangul engine")
            with subprocess.Popen(["target/debug/mir-player", game, "--record-inputs", trace], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True) as player:
                try:
                    window = xdotool("search", "--sync", "--onlyvisible", "--name", f"^{title}$").splitlines()[0]
                    xdotool("windowactivate", "--sync", window)
                    print("Activated native player window")
                    time.sleep(1)
                    geometry = dict(line.split("=", 1) for line in xdotool("getwindowgeometry", "--shell", window).splitlines() if "=" in line)
                    x, y, w, h = map(lambda key: int(geometry[key]), ("X", "Y", "WIDTH", "HEIGHT"))
                    xdotool("mousemove", str(x + w // 2), str(y + h // 2), "click", "1")
                    xdotool("mousemove", str(x + 80), str(y + h // 2))
                    time.sleep(.6)
                    def field_pixels():
                        return ImageGrab.grab().convert("RGB").crop((x + w // 4, y + 45 * h // 100,
                                                                    x + 45 * w // 100, y + 55 * h // 100))
                    # Start the IBus input context on this field before taking the baseline.
                    xdotool("key", "--delay", "80", "g", "k", "s", "Return")
                    time.sleep(.45)
                    empty = field_pixels()
                    xdotool("key", "--delay", "80", "r", "m", "f")
                    time.sleep(.45)
                    first_preedit = ImageChops.difference(empty, field_pixels()).getbbox()
                    print(f"Visible preedit before commit: {first_preedit}")
                    xdotool("key", "Return")
                    time.sleep(.45)
                    after_commit = field_pixels()
                    xdotool("key", "--delay", "80", "g", "k", "s")
                    time.sleep(.45)
                    second_preedit = ImageChops.difference(after_commit, field_pixels()).getbbox()
                    print(f"Visible preedit before cancellation: {second_preedit}")
                    xdotool("mousemove", str(x + 80), str(y + h // 2), "click", "1")
                    time.sleep(.45)
                    xdotool("key", "g")
                    time.sleep(.35)
                    xdotool("key", "alt+F4")
                    output, _ = player.communicate(timeout=10)
                    print(output)
                    assert player.returncode == 0, player.returncode
                    record = json.loads(trace.read_text())
                    frames = [segment["frame"] for segment in record["segments"]]
                    texts = [frame["device"]["text"] for frame in frames if frame.get("device", {}).get("text")]
                    print(f"Committed text segments: {texts!r}")
                    print(f"Clicked fields: {[frame.get('clicked_button') for frame in frames if frame.get('clicked_button')]}")
                    assert texts.count("글") == 1 and texts[-1] == "글", texts
                    assert any(int(frame.get("actions", 0)) & 1 for frame in frames), "Gameplay binding was not seen"
                    assert first_preedit and second_preedit, "Both compositions must be visible before commit/cancel"
                    print("Native Korean IME composed two syllables, committed 글, cancelled pending 한 by leaving text focus, and restored G.")
                finally:
                    if player.poll() is None:
                        player.terminate()
                        print(player.communicate(timeout=10)[0])
        finally:
            for service in (ibus, wm):
                if service.poll() is None:
                    service.terminate()
                    try:
                        service.wait(timeout=4)
                    except subprocess.TimeoutExpired:
                        service.kill()
