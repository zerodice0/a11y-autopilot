#!/usr/bin/env python3
"""Verify that takeover input follows X11 input shapes, not just stacking."""

import json
import os
import re
import subprocess
import sys
import time
from contextlib import closing, contextmanager
from pathlib import Path

from mcp_client import McpClient

TITLE = "X11 Pointer Target"


def fixture(mode):
    import cairo
    import gi

    gi.require_version("Gdk", "3.0")
    gi.require_version("Gtk", "3.0")
    gi.require_foreign("cairo")
    from gi.repository import Gdk, GLib, Gtk

    counts = {}

    def surface(label, name, **kwargs):
        win = Gtk.Window(**kwargs)
        win.set_title(name)
        win.set_wmclass(name, name)
        area = Gtk.DrawingArea()
        area.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.POINTER_MOTION_MASK
                        | Gdk.EventMask.SCROLL_MASK)
        counts[label] = {"press": 0, "motion": 0, "scroll": 0}

        def received(_widget, _event, kind):
            counts[label][kind] += 1
            return False

        for signal, kind in [("button-press-event", "press"), ("motion-notify-event", "motion"),
                             ("scroll-event", "scroll")]:
            area.connect(signal, received, kind)
        win.add(area)
        return win

    main = None
    if mode == "target":
        main = surface("target", TITLE)
        main.set_default_size(460, 320)
        main.show_all()
    pop = None

    def receive(_fd, _condition):
        nonlocal pop
        line = sys.stdin.readline()
        if not line:
            Gtk.main_quit()
            return False
        cmd, *args = json.loads(line)
        if cmd == "show":
            if pop is not None:
                pop.destroy()
            x, y, through = args
            pop = surface("overlay", "AXOccluder" if mode == "cover" else "AXOwnedPopup",
                          type=Gtk.WindowType.POPUP)
            pop.set_default_size(80, 60)
            pop.move(x, y)
            if main is not None:
                pop.set_transient_for(main)
            pop.show_all()
            if through:
                pop.get_window().input_shape_combine_region(cairo.Region(), 0, 0)
        elif cmd == "hide":
            pop.hide()
        elif cmd == "hide-after":
            def hide():
                pop.hide()
                return GLib.SOURCE_REMOVE
            GLib.timeout_add(args[0], hide)
        Gdk.Display.get_default().sync()
        print(json.dumps(counts), flush=True)
        return True

    GLib.io_add_watch(sys.stdin, GLib.PRIORITY_DEFAULT, GLib.IO_IN | GLib.IO_HUP, receive)
    print("ready", flush=True)
    Gtk.main()


@contextmanager
def peer(mode):
    proc = subprocess.Popen([sys.executable, __file__, "--fixture", mode],
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    try:
        assert proc.stdout.readline().strip() == "ready"

        def call(*command):
            proc.stdin.write(json.dumps(command) + "\n")
            proc.stdin.flush()
            return json.loads(proc.stdout.readline())

        yield call
    finally:
        proc.stdin.close()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        proc.stdout.close()


def until(query):
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        if value := query():
            return value
        time.sleep(0.025)
    raise AssertionError("expected X11 fixture state did not appear")


def exercise(binary):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    assert runtime.name.startswith("a11y-x11.") and not os.environ.get("WAYLAND_DISPLAY")
    assert os.environ.get("A11Y_AUTOPILOT_LOCK_FILE") == str(runtime / "input.lock")
    with peer("target") as target, peer("cover") as cover, closing(McpClient(binary)) as client:
        client.initialize()

        def row():
            result, _, failed = client.call_json("desktop_windows", {"title": TITLE})
            assert not failed, result
            return next((w for w in result["windows"] if w.get("width", 0) > 0), None)

        win = until(row)
        shot, _ = client.call("desktop_screenshot", {"window": win["id"]})
        assert not shot.get("isError"), shot.get("content", [])
        metadata = next(x["text"] for x in shot["content"] if x["type"] == "text")
        frame = re.search(r"frame (f\d+)", metadata)[1]
        x, y = int(win["width"] / 2), int(win["height"] / 2)
        at = {"frame": frame, "x": x, "y": y}
        overlay_x, overlay_y = int(win["x"]) + x - 35, int(win["y"]) + y - 25

        def run(op, **fields):
            result, _, failed = client.call_json("desktop_run", {"window": win["id"], "items": [{
                "steps": [dict(op=op, takeover=True, **fields)]}]})
            assert not failed, result
            return result

        # The foreign window is visually above the target without owning focus.
        cover("show", overlay_x, overlay_y, False)
        for op, fields in [("click", {"at": at}), ("move", {"at": at}),
                           ("drag", {"from": dict(at, x=x - 65), "to": at, "durationMs": 120}),
                           ("scroll", {"at": at, "dy": 100})]:
            result = run(op, **fields)
            assert result["done"] == 0 and len(result["failures"]) == 1, result
            assert result["failures"][0]["reason"] == "occluded", result
            assert "AXOccluder" in result["failures"][0]["detail"], result
            assert result["ms"] >= 450, result
            print(f"{op}: occluded after {result['ms']} ms", flush=True)
        assert not any(cover("counts")["overlay"].values()), cover("counts")
        assert target("counts")["target"]["press"] == 0, target("counts")

        cover("show", overlay_x, overlay_y, True)
        result = run("click", at=at)
        assert result["done"] == 1, result
        until(lambda: target("counts")["target"]["press"] == 1)
        assert not any(cover("counts")["overlay"].values()), cover("counts")
        cover("hide")
        print("click-through cover: input reached the target", flush=True)

        target("show", overlay_x, overlay_y, False)
        result = run("click", at=at)
        assert result["done"] == 1, result
        until(lambda: target("counts")["overlay"]["press"] == 1)
        assert target("counts")["target"]["press"] == 1, target("counts")
        print("owned popup: input reached the popup", flush=True)

        target("hide")
        cover("show", overlay_x, overlay_y, False)
        cover("hide-after", 270)
        result = run("click", at=at)
        assert result["done"] == 1, result
        until(lambda: target("counts")["target"]["press"] == 2)
        assert not any(cover("counts")["overlay"].values()), cover("counts")
        print(f"late cover removal: input reached the target after {result['ms']} ms", flush=True)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--fixture"]:
        fixture(sys.argv[2])
    else:
        exercise(sys.argv[1] if len(sys.argv) > 1 else None)
