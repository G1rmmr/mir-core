"""Exercise only the packaged player's normal Linux input path on an isolated runner."""
import json
from pathlib import Path
import subprocess
import tempfile
import time
from uuid import UUID

from evdev import AbsInfo, UInput, ecodes as e
from PIL import ImageChops, ImageGrab

first = "21aa0200-0000-4000-8000-000000000001"
second = "21aa0200-0000-4000-8000-000000000002"
title = "MIR virtual pad verification"
caps = {
    e.EV_KEY: [e.BTN_SOUTH, e.BTN_EAST, e.BTN_WEST, e.BTN_NORTH,
               e.BTN_SELECT, e.BTN_START, e.BTN_DPAD_UP, e.BTN_DPAD_DOWN,
               e.BTN_DPAD_LEFT, e.BTN_DPAD_RIGHT],
    e.EV_ABS: [(axis, AbsInfo(0, -32767, 32767, 0, 0, 0)) for axis in (e.ABS_X, e.ABS_Y)],
}

def button(entity_id, name, y):
    assert UUID(entity_id)
    return {
        "id": entity_id, "name": name,
        "transform": {"position": [0, y, .3], "rotation": [0, 0, 0, 1], "scale": [1, 1, 1]},
        "visual": {"shape": "sprite", "size": [4.0, 0.9, 1.0], "unlit": True,
                   "color": [.12, .24, .43, 1]},
        "ui": {"kind": "button", "caption": name},
    }

def xdotool(*args):
    return subprocess.check_output(["xdotool", *args], text=True, timeout=15).strip()

def press(pad, button_code):
    pad.write(e.EV_KEY, button_code, 1)
    pad.syn()
    time.sleep(.12)
    pad.write(e.EV_KEY, button_code, 0)
    pad.syn()
    time.sleep(.3)

def differences(before, after):
    return sum(pixel != (0, 0, 0) for pixel in ImageChops.difference(before, after).getdata())

with tempfile.TemporaryDirectory(prefix="mir-virtual-pad-") as root:
    root = Path(root)
    game = root / "game.json"
    trace = root / "trace.json"
    game.write_text(json.dumps({
        "schema_version": 2, "id": "21aa0200-0000-4000-8000-000000000003", "name": title,
        "settings": {"two_dimensional": True}, "scripts": {},
        "scene": {"id": "21aa0200-0000-4000-8000-000000000004", "name": title,
                  "entities": [button(first, "First", 2), button(second, "Second", -2)]},
    }))
    pad_name = "MIR virtual verification pad"
    with UInput(caps, name=pad_name, vendor=0x1209, product=0x4d49) as pad:
        for _ in range(40):
            event = next((path for path in Path("/sys/class/input").glob("event*")
                          if (path / "device/name").read_text().strip() == pad_name
                          and Path("/dev/input", path.name).exists()), None)
            if event:
                break
            time.sleep(.2)
        else:
            raise AssertionError("The input subsystem did not publish the virtual pad's event node")
        devnode = Path("/dev/input", event.name)
        runner = subprocess.check_output(["id", "-un"], text=True).strip()
        subprocess.run(["sudo", "setfacl", "-m", f"u:{runner}:rw", devnode], check=True)
        subprocess.run(["sudo", "udevadm", "settle", "--timeout=10"], check=True)
        print(subprocess.check_output(["udevadm", "info", "--query=property", str(devnode)], text=True))
        with subprocess.Popen(["openbox"]) as wm:
            try:
                with subprocess.Popen(["target/debug/mir-player", game, "--record-inputs", trace], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True) as player:
                    try:
                        window = xdotool("search", "--sync", "--onlyvisible", "--name", f"^{title}$").splitlines()[0]
                        xdotool("windowactivate", "--sync", window)
                        time.sleep(1.5)
                        geometry = dict(line.split("=", 1) for line in xdotool("getwindowgeometry", "--shell", window).splitlines() if "=" in line)
                        x, y, w, h = map(lambda key: int(geometry[key]), ("X", "Y", "WIDTH", "HEIGHT"))
                        def grab():
                            image = ImageGrab.grab().convert("RGB")
                            left, right = x + w // 2 - w // 12, x + w // 2 + w // 12
                            return (image.crop((left, y + h // 6, right, y + h // 2)),
                                    image.crop((left, y + h // 2, right, y + 5 * h // 6)))
                        initial = grab()
                        press(pad, e.BTN_SELECT)
                        selected = grab()
                        first_change, second_change = map(lambda pair: differences(*pair), zip(initial, selected))
                        print(f"Select focus pixel changes: first={first_change}, second={second_change}")
                        assert first_change > 100 and second_change < 30, "Select did not highlight the first control"
                        press(pad, e.BTN_DPAD_DOWN)
                        moved = grab()
                        first_change, second_change = map(lambda pair: differences(*pair), zip(selected, moved))
                        print(f"D-pad focus pixel changes: first={first_change}, second={second_change}")
                        assert first_change > 100 and second_change > 100, "D-pad did not visibly transfer focus"
                        press(pad, e.BTN_SOUTH)
                        xdotool("key", "alt+F4")
                        output, _ = player.communicate(timeout=12)
                        print(output)
                        assert player.returncode == 0, player.returncode
                        record = json.loads(trace.read_text())
                        clicks = [segment["frame"]["clicked_button"] for segment in record["segments"] if "clicked_button" in segment["frame"]]
                        assert clicks == [second], clicks
                        print(f"South activated only the second control: {clicks[0]}")
                    except Exception:
                        if player.poll() is None:
                            player.terminate()
                        print(player.communicate(timeout=10)[0])
                        print(subprocess.run(["xwininfo", "-root", "-tree"], capture_output=True, text=True).stdout)
                        raise
            finally:
                wm.terminate()
