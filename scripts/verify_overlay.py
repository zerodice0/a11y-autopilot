#!/usr/bin/env python3
"""Verify annotations and cursor in Xvfb, KWin, headless Umbriel or on macOS.

Run Linux with the system Python (GTK3 and Pillow), --x11 or --umbriel as needed.
On macOS run from a desktop-locked terminal. --no-input skips the physical click.
"""

import argparse
import base64
import io
import os
from pathlib import Path
import re
import statistics
import struct
import subprocess
import sys
import tempfile
import time
import zlib

from mcp_client import McpClient
import verify_live as live
import verify_wayland_input as wayland

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
MAGENTA = [255, 13, 196, 255]
GREEN = [12, 255, 63, 255]
YELLOW = [255, 221, 11, 255]
CURSOR = [137, 55, 250]


def image(result):
    assert not result.get("isError"), result
    png = next(c["data"] for c in result["content"] if c["type"] == "image")
    data = base64.b64decode(png)
    try:
        from PIL import Image
    except ImportError:
        return image_rows(data)
    pic = Image.open(io.BytesIO(data)).convert("RGBA")
    return pic.size, pic.tobytes()


def image_rows(data):
    """Decode the server's 8-bit straight RGBA PNG without macOS packages."""
    chunks, index = [], 8
    while index < len(data):
        length, kind = struct.unpack_from(">I4s", data, index)
        body = data[index + 8:index + 8 + length]
        if kind == b"IHDR":
            width, height, depth, color, _, _, interlaced = struct.unpack(">2I5B", body)
            assert depth == 8 and color in (2, 6) and interlaced == 0, (depth, color, interlaced)
        if kind == b"IDAT":
            chunks.append(body)
        index += 12 + length
    scan = zlib.decompress(b"".join(chunks))
    channels = 4 if color == 6 else 3
    stride = width * channels
    previous, out = bytes(stride), bytearray()
    for start in range(0, len(scan), stride + 1):
        kind = scan[start]
        row = bytearray(scan[start + 1:start + 1 + stride])
        if kind:
            for i, value in enumerate(row):
                a, b, c = (row[i-channels] if i >= channels else 0), previous[i], (previous[i-channels] if i >= channels else 0)
                if kind == 1:
                    add = a
                elif kind == 2:
                    add = b
                elif kind == 3:
                    add = (a+b)//2
                else:
                    pa, pb, pc = abs(b-c), abs(a-c), abs(a+b-2*c)
                    add = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                row[i] = (value + add) & 255
        previous = row
        if channels == 4:
            out.extend(row)
        else:
            rgba = bytearray(b"\xff" * width * 4)
            for channel in range(3):
                rgba[channel::4] = row[channel::3]
            out.extend(rgba)
    return (width, height), out


def colored(pic, box, color, threshold=35):
    (w, h), pixels, *offset = pic
    dx, dy = offset[0] if offset else (0, 0)
    x, y, width, height = box
    x, y = x-dx, y-dy
    matches = []
    for py in range(max(0, y), min(h, y+height)):
        for px in range(max(0, x), min(w, x+width)):
            i = (py*w + px)*4
            if pixels[i+3] > 127 and all(abs(a-b) <= threshold for a, b in zip(pixels[i:i+3], color)):
                matches.append((px+dx, py+dy))
    return matches


def frame(client, **args):
    for _ in range(3):
        result, _ = client.call("desktop_screenshot", args, timeout=12)
        if not result.get("isError"):
            break
    assert not result.get("isError"), result
    description = next(c["text"] for c in result["content"] if c["type"] == "text" and c["text"].startswith("frame "))
    token, width, height = re.match(r"frame (\w+) · (\d+)x(\d+) px", description).groups()
    return result, token, int(width), int(height)


def recorded_display(client, **args):
    with tempfile.TemporaryDirectory(dir=ROOT / "target", prefix="overlay-record-") as folder:
        recording = wayland.call(client, "desktop_record", {
            **args, "kind": "frames", "count": 2, "fps": 15, "saveTo": folder,
        })
        assert len(recording["frames"]) == 2, recording
        return [image_rows(Path(row["path"]).read_bytes()) for row in recording["frames"]]


def run(client, win, *steps, show=False):
    result, seconds, error = client.call_json("desktop_run", {"window": win, "showCursor": show, "settleMs": 0,
                                                              "items": [{"steps": list(steps)}]}, timeout=12)
    assert not error and not result["failures"], result
    return seconds


def exercise(binary, no_input=False):
    iso = Path(os.environ.get("XDG_RUNTIME_DIR", "."))
    x11 = sys.platform == "linux" and os.environ.get("XDG_SESSION_TYPE") == "x11"
    umbriel = os.environ.get("A11Y_WAYLAND_PROBE_UMBRIEL") == "1"
    if sys.platform == "linux":
        assert os.environ.get("A11Y_AUTOPILOT_LOCK_FILE") == str(iso / "input.lock"), "use an isolated compositor only"
        if not x11 and not umbriel:
            subprocess.run([binary, "install", "--allow-input"], check=True, stdout=subprocess.DEVNULL)
    before = live.frontmost_app()
    client, external = (McpClient(binary, env={"A11Y_AUTOPILOT_CURSOR":"0"}) for _ in range(2))
    try:
        client.initialize()
        external.initialize()
        with live.Fixture(client) as fixture:
            whole = lambda: wayland.window(client, live.FIXTURE_TITLE)
            def discover():
                row = whole()
                nodes = live.parse_tree(live.observe(client, row["id"]))
                ref = next((ref for _, role, label, ref, _ in nodes if role == "checkbox" and label == "Item 1"), None)
                return (row, ref) if ref is not None else None
            row, ref = wayland.until(discover)
            win = row["id"]
            focus = lambda: live.frontmost_app() if live.IS_MAC else whole()["focused"]
            original_focus = focus()
            button = wayland.call(client, "desktop_inspect", {"ref": ref})["frame"]
            displays = wayland.call(client, "desktop_info", {})["displays"]
            display = next(d for d in displays if d["x"] <= row["x"] < d["x"]+d["width"] and d["y"] <= row["y"] < d["y"]+d["height"])
            shots = {"display": display["id"], "maxWidth": 3840, "maxHeight": 2400}
            initial, own_frame, w, h = frame(client, **shots)
            sx, sy = w / display["width"], h / display["height"]

            def transform(x, y):
                return round((x-display["x"])*sx), round((y-display["y"])*sy)

            def compositor_image():
                if not live.IS_MAC:
                    return image(frame(external, **shots)[0])
                # The same display API can fail in a second simultaneous console
                # process. Use macOS's capture command on just the test window.
                left, top = round(row["x"]), round(row["y"])
                cw, ch = round(row["width"]), round(row["height"])
                with tempfile.TemporaryDirectory(dir=ROOT / "target", prefix="overlay-") as folder:
                    shot = Path(folder) / "window.png"
                    subprocess.run(["/usr/sbin/screencapture", "-x", f"-R{left},{top},{cw},{ch}", str(shot)], check=True)
                    subprocess.run(["/usr/bin/sips", "--matchTo", "/System/Library/ColorSync/Profiles/sRGB Profile.icc", str(shot)],
                                   check=True, stdout=subprocess.DEVNULL)
                    (sw, sh), pixels = image_rows(shot.read_bytes())
                dst = (round(cw*sx), round(ch*sy))
                if dst != (sw, sh):
                    sampled = bytearray()
                    for py in range(dst[1]):
                        for px in range(dst[0]):
                            i = 4*(int(py*sh/dst[1])*sw + int(px*sw/dst[0]))
                            sampled.extend(pixels[i:i+4])
                    pixels = sampled
                return dst, pixels, transform(left, top)

            x, y = transform(row["x"]+105, row["y"]+55)
            marks = [
                {"kind":"box", "x":x, "y":y, "width":40, "height":28, "color":MAGENTA, "strokeWidth":4},
                {"kind":"arrow", "points":[[x+64,y+30],[x+96,y+3]], "color":GREEN, "strokeWidth":4},
                {"kind":"label", "at":[x+104,y+3], "text":"한글 표시", "size":28, "color":YELLOW},
                {"kind":"fill", "target":ref, "color":[247, 25, 41, 144]},
            ]
            area = (x-5, y-5, 46, 38)
            base = compositor_image()
            assert not colored(base, area, MAGENTA), "fixture resembles the test marks"
            preview = image(client.call("desktop_annotate", {"window":win,"frame":own_frame,"marks":marks,"render":True})[0])
            assert len(colored(preview, area, MAGENTA)) >= 90
            assert len(colored(preview, (x+102,y,92,32), YELLOW)) >= 75, "Hangul glyphs must be drawn"
            assert preview[1][3] == 0, "render must return transparent pixels, not the desktop image"
            args = {"window":win, "frame":own_frame, "marks":marks}
            wayland.call(client, "desktop_annotate", args)
            assert focus() == original_focus, "presenting must not take focus"
            # An independent server is our compositor capture, not the server that hides its overlay.
            # Cropping the confirmation after mapping is unnecessary for the bounded test fixture.
            def marked():
                shot = compositor_image()
                return shot if len(colored(shot, area, MAGENTA)) >= 50 else None

            onscreen = wayland.until(marked, timeout=5)
            top = min(py for px, py in colored(onscreen, (x+5,y-5,30,10), MAGENTA))
            position_error = abs(top - (y-2))
            assert position_error <= 2, (top, y, sx, sy)
            arrow_pixels = len(colored(onscreen, (x+61,y-2,40,38), GREEN))
            # A thin glyph stroke can be resampled at a fractional compositor
            # scale. Check for an extended glyph group, not just opaque cores.
            label = colored(onscreen, (x+103,y,98,40), YELLOW, threshold=65)
            assert arrow_pixels >= 50, ("arrow must map to the same frame", arrow_pixels, sx, sy)
            assert len(label) >= 20 and max(a for a, _ in label)-min(a for a, _ in label) >= 30, (
                "Hangul label must be visible on screen", len(label), sx, sy)
            own = image(frame(client, **shots)[0])
            before_pixels = len(colored(image(initial), area, MAGENTA))
            own_pixels = len(colored(own, area, MAGENTA))
            assert own_pixels == before_pixels == 0, ("server screenshot must exclude overlays", before_pixels, own_pixels)
            assert wayland.until(marked), "screenshot exclusion must restore the live overlay"
            recorded = recorded_display(client, **shots)
            assert not any(colored(pic, area, MAGENTA) for pic in recorded), "display recording captured its own annotation"
            assert wayland.until(marked), "recording exclusion must restore the live overlay"
            print(f"box placement error={position_error}px, arrow and Hangul visible, focus unchanged, own capture clean", flush=True)

            if not no_input:
                bx = button["x"] + button["width"] / 2
                by = button["y"] + button["height"] / 2
                if x11:
                    subprocess.run(["xdotool", "mousemove", str(round(bx)), str(round(by)), "click", "1"], check=True)
                else:
                    # Real input through the existing guarded, restoring path, not AXPress.
                    run(client, win, {"op":"click", "takeover":True, "target":ref})
                state = fixture.wait_state(lambda s: s["checked"] == [1])
                assert state and state["checked"] == [1], "the click did not reach the annotated element"
                assert focus() == original_focus
                print("click passed through; prior focus restored", flush=True)

            wayland.call(client, "desktop_annotate", {"window":win,"clear":True})
            def unmarked():
                return not colored(compositor_image(), area, MAGENTA)
            assert wayland.until(unmarked)
            wayland.call(client, "desktop_annotate", dict(args, durationMs=1500))
            assert wayland.until(marked), "the expiring overlay must first appear"
            assert wayland.until(unmarked), "duration must dismiss the surface"
            if x11:
                out = subprocess.check_output(["xdotool", "search", "--name", "^AX Checkbox Fixture$"], text=True)
                xid = out.splitlines()[-1]
                wayland.call(client, "desktop_annotate", args)
                subprocess.run(["xdotool", "windowmove", xid, str(round(row["x"]+35)), str(round(row["y"]+35))], check=True)
                assert wayland.until(unmarked), "window movement must dismiss the overlay rather than leave stale pixels"
                subprocess.run(["xdotool", "windowmove", xid, str(round(row["x"])), str(round(row["y"]))], check=True)
                wayland.until(lambda: abs(whole()["x"] - row["x"]) <= 2)
            press = {"op":"press", "target":ref}
            run(client, win, press, show=True)
            cx, cy = transform(button["x"]+button["width"]/2, button["y"]+button["height"]/2)
            cursor_area = (cx-20, cy-20, 44, 44)
            def visible_cursor():
                return len(colored(compositor_image(), cursor_area, CURSOR, threshold=18)) >= 20
            assert wayland.until(visible_cursor, timeout=2), "enabled accessibility press did not show a cursor"
            assert not colored(image(frame(client, **shots)[0]), cursor_area, CURSOR, threshold=18), "server captured the agent cursor"
            run(client, win, press, show=True)
            assert wayland.until(visible_cursor, timeout=2)
            assert not any(colored(pic, cursor_area, CURSOR, threshold=18)
                           for pic in recorded_display(client, **shots)), "display recording captured its own cursor"
            samples = {True:[], False:[]}
            for i in range(80):
                for enabled in (bool(i%2), not bool(i%2)):
                    samples[enabled].append(1000*run(client, win, press, show=enabled))
            off, on = (statistics.median(samples[k]) for k in (False, True))
            delta = statistics.median(b-a for a, b in zip(samples[False], samples[True]))
            print(f"desktop_run median off={off:.3f}ms on={on:.3f}ms paired delta={delta:+.3f}ms", flush=True)
            assert delta <= 1.0
            assert wayland.until(lambda: not visible_cursor(), timeout=4), "agent cursor must expire"
            wayland.call(client, "desktop_annotate", args)
            assert wayland.until(marked)
            client.proc.kill()
            client.proc.wait(timeout=2)
            assert wayland.until(unmarked), "SIGKILL must dismiss the child surfaces"
            print("clear, expiry and SIGKILL removed the overlay; cursor expired and was excluded from capture", flush=True)
    finally:
        client.close()
        external.close()
        if live.IS_MAC and not no_input:
            live.give_back_front(before)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=ROOT / "target/debug/a11y-autopilot")
    parser.add_argument("--x11", action="store_true")
    parser.add_argument("--umbriel", type=Path)
    parser.add_argument("--no-input", action="store_true")
    args = parser.parse_args()
    binary = str(args.bin.resolve(strict=True))
    if sys.platform == "darwin":
        exercise(binary, args.no_input)
    elif os.environ.get("A11Y_OVERLAY_PROBE_CHILD") == "1":
        if args.umbriel:
            exercise_(args, binary)
        else:
            exercise(binary, args.no_input)
    else:
        env = dict(os.environ, A11Y_OVERLAY_PROBE_CHILD="1", A11Y_ISOLATED_PORTALS="1")
        launcher = str(HERE / ("isolated_x11.sh" if args.x11 else "isolated_session.sh"))
        command = [sys.executable, __file__, *sys.argv[1:]]
        if args.umbriel:
            env["ATSPI_DBUS_IMPLEMENTATION"] = "dbus-daemon"
            env["GTK_A11Y"] = "atspi"
            for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DBUS_SESSION_BUS_ADDRESS", "UMBRIEL_SOCKET", "AT_SPI_BUS_ADDRESS", "NO_AT_BRIDGE"):
                env.pop(key, None)
            os.execvpe("dbus-run-session", ["dbus-run-session", "--", *command], env)
        os.execve(launcher, [launcher, *command], env)


def exercise_(args, binary):
    # Reuse the existing isolated compositor launcher and fixture window rules.
    wayland.exercise = lambda path: exercise(path, args.no_input)
    wayland.exercise_umbriel(args.umbriel.resolve(strict=True), binary)


if __name__ == "__main__":
    main()
