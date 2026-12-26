#!/usr/bin/env python3
"""Exercise takeover against the GTK3 fixture in an isolated Wayland session.

Run: /usr/bin/python3 scripts/verify_wayland_input.py --bin target/debug/a11y-autopilot
Add --umbriel /path/to/umbriel to use an isolated headless Umbriel instead
of KWin and the KDE portal. GTK3 is required; Alacritty is probed if installed.
The probe does not use the user's desktop, clipboard or portal state.
Use --display-compositor {gnome,sway} with A11Y_WAYLAND_ROOT pointing to
the extracted Arch desktop root to verify display input with the new launchers.
"""

import argparse
import base64
import json
import os
import re
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from pathlib import Path

from mcp_client import McpClient

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
TITLE = "AX Checkbox Fixture"
OTHER = "Wayland takeover focus sentinel"
TILED = "Wayland takeover tiled sentinel"
XWAYLAND = "Wayland X11 text fixture"
UMBRIEL_CONFIG = f"""
[general]
show_cheatsheet = false
[animation.windows_in]
style = "popin"
curve = "linear"
duration_ms = 650
scale = 0.5
[[window_rule]]
match.title = "^{TITLE}$"
default_floating = true
default_position = {{ x = 220, y = 100, anchor = "top_left" }}
[[window_rule]]
match.title = "^{OTHER}$"
default_floating = true
default_position = {{ x = 240, y = 107, anchor = "top_left" }}
"""


def fixture(state_path, events_path):
    sys.path.insert(0, str(ROOT / "tests/fixtures"))
    sys.argv = [sys.argv[0], state_path, "--large", "50"]
    from gtk_checkboxes import Fixture
    from gi.repository import Gdk, GLib, Gtk

    events = []
    if os.environ.get("A11Y_WAYLAND_PROBE_UMBRIEL"):
        tiled = Gtk.Window(title=TILED)
        tiled.set_default_size(420, 300)
        tiled.add(Gtk.Label(label="Tiled sentinel"))
        tiled.show_all()
    app = Fixture()
    sentinel = Gtk.Window(title=OTHER)
    sentinel.set_default_size(180, 100)
    sentinel.add(Gtk.Label(label="Focus sentinel"))

    def record(widget, event):
        kind = event.type.value_nick
        if kind in {"button-press", "2button-press", "3button-press", "button-release"}:
            value = event.get_button()[1]
        elif kind in {"key-press", "key-release"}:
            value = Gdk.keyval_name(event.get_keyval()[1])
        elif kind in {"scroll", "motion-notify"}:
            value = bool(event.get_state()[1] & Gdk.ModifierType.BUTTON1_MASK)
        else:
            return False
        # KWin's emulated keyboard can keep the timestamp of the last
        # hardware event; measure when GTK received each key transition.
        stamp = time.monotonic_ns() // 1_000_000 if kind.startswith("key-") else event.get_time()
        events.append([kind, value, stamp, widget.get_accessible().get_name() or widget.get_name()])
        return False

    def write_events():
        temp = events_path + ".tmp"
        Path(temp).write_text(json.dumps(events), encoding="utf-8")
        os.replace(temp, events_path)
        return GLib.SOURCE_CONTINUE

    def watch(widget):
        widget.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.BUTTON_RELEASE_MASK |
                          Gdk.EventMask.POINTER_MOTION_MASK | Gdk.EventMask.SCROLL_MASK |
                          Gdk.EventMask.SMOOTH_SCROLL_MASK | Gdk.EventMask.KEY_PRESS_MASK |
                          Gdk.EventMask.KEY_RELEASE_MASK)
        widget.connect("event", record)
        if isinstance(widget, Gtk.Container):
            widget.foreach(watch)

    watch(app)
    watch(sentinel)
    app.show_all()
    sentinel.show_all()
    GLib.timeout_add(40, write_events)
    Gtk.main()


def ipc(runtime, **request):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(2)
        conn.connect(str(runtime / f'umbriel-{os.environ["WAYLAND_DISPLAY"]}.sock'))
        conn.sendall(json.dumps(request).encode() + b"\n")
        with conn.makefile() as stream:
            reply = json.loads(stream.readline())
    assert "ok" in reply, reply
    return reply["ok"]


def kwin_script(runtime, bus, code, finish=lambda: None):
    import dbus

    plugin = "a11y-probe"
    path = runtime / f"{plugin}.js"
    path.write_text(code, encoding="utf-8")
    service = bus.get_object("org.kde.KWin", "/Scripting")
    scripting = dbus.Interface(service, "org.kde.kwin.Scripting")
    script = scripting.loadScript(str(path), plugin, signature="ss", timeout=2)
    try:
        obj = bus.get_object("org.kde.KWin", f"/Scripting/Script{script}")
        dbus.Interface(obj, "org.kde.kwin.Script").run(timeout=2)
        return finish()
    finally:
        scripting.unloadScript(plugin, timeout=2)
        path.unlink()


def kwin_focus(runtime, title):
    import dbus

    kwin_script(runtime, dbus.SessionBus(), f"""
const win = workspace.stackingOrder.find(w => !w.deleted && w.caption === {json.dumps(title)});
if (win) workspace.activeWindow = win;
""")


def kwin_point(runtime):
    import dbus.service
    from dbus.mainloop.glib import DBusGMainLoop
    from gi.repository import GLib

    bus = dbus.SessionBus(private=True, mainloop=DBusGMainLoop())
    loop = GLib.MainLoop()

    class Reply(dbus.service.Object):
        point = None

        @dbus.service.method("io.github.a11y.Probe", in_signature="s", out_signature="")
        def Position(self, point):
            self.point = tuple(json.loads(point))
            loop.quit()

    reply = Reply(bus, "/io/github/a11y/Probe")
    timeout = GLib.timeout_add(2000, loop.quit)
    try:
        kwin_script(runtime, bus, f'''
callDBus("{bus.get_unique_name()}", "/io/github/a11y/Probe", "io.github.a11y.Probe",
         "Position", JSON.stringify([workspace.cursorPos.x, workspace.cursorPos.y]));
''', loop.run)
        assert reply.point is not None, "KWin did not return the test cursor position"
        return reply.point
    finally:
        if GLib.MainContext.default().find_source_by_id(timeout):
            GLib.source_remove(timeout)
        reply.remove_from_connection()
        bus.close()


class VirtualPointer:
    """An independent Wayland client for motion and cursor metadata in the private seat."""

    def __init__(self, runtime, umbriel):
        self.runtime = runtime
        self.conn = socket.socket(socket.AF_UNIX)
        self.conn.settimeout(2)
        self.conn.connect(str(runtime / os.environ["WAYLAND_DISPLAY"]))
        self.serial = 2
        self.globals = {}
        self.points = {}
        self.displays = {}
        self.send(1, 1, 2)  # wl_display.get_registry
        self.sync()
        self.umbriel = umbriel
        if umbriel:
            outputs = ipc(runtime, cmd="outputs")
            self.width = int(max(o["position"]["x"] + o["logical_size"]["width"] for o in outputs))
            self.height = int(max(o["position"]["y"] + o["logical_size"]["height"] for o in outputs))
            seat = self.bind("wl_seat")
            manager = self.bind("zwlr_virtual_pointer_manager_v1")
            self.device = self.child(manager, 0, seat)
            pointer = self.child(seat, 0)
            source = self.bind("ext_output_image_capture_source_manager_v1")
            copy = self.bind("ext_image_copy_capture_manager_v1")
            assert len(outputs) == 1, outputs
            output = self.bind("wl_output")
            capture = self.child(source, 0, output, id_first=True)
            cursor = self.child(copy, 1, capture, pointer, id_first=True)
            self.displays[cursor] = outputs[0]
            self.seat = seat
        else:
            self.device = self.bind("org_kde_kwin_fake_input", 4)
            self.request(self.device, 0, self.string("a11y probe") + self.string("isolated test"))
        self.keyboard = None
        self.sync()

    @staticmethod
    def string(value):
        data = value.encode() + b"\0"
        return struct.pack("=I", len(data)) + data.ljust((len(data) + 3) & ~3, b"\0")

    def request(self, obj, opcode, payload):
        self.conn.sendall(struct.pack("=II", obj, ((len(payload) + 8) << 16) | opcode) + payload)

    def send(self, obj, opcode, *words):
        self.request(obj, opcode, struct.pack(f"={len(words)}I", *words))

    def child(self, obj, opcode, *args, id_first=False):
        self.serial += 1
        words = (self.serial, *args) if id_first else (*args, self.serial)
        self.send(obj, opcode, *words)
        return self.serial

    def bind(self, interface, version=1):
        self.serial += 1
        self.request(2, 0, struct.pack("=I", self.globals[interface]) + self.string(interface)
                     + struct.pack("=II", version, self.serial))
        return self.serial

    def read(self, size):
        data = self.conn.recv(size, socket.MSG_WAITALL)
        assert len(data) == size, "isolated Wayland socket closed or returned a short reply"
        return data

    def sync(self):
        done = self.child(1, 0)
        while True:
            obj, head = struct.unpack("=II", self.read(8))
            opcode = head & 0xffff
            data = self.read((head >> 16) - 8)
            if obj == done:
                return
            if obj == 1 and opcode == 0:
                raise AssertionError(f"isolated Wayland protocol error: {data!r}")
            if obj == 2 and opcode == 0:
                name, length = struct.unpack_from("=II", data)
                self.globals[data[8:7 + length].decode()] = name
            if obj in self.displays:
                if opcode == 1:
                    self.points.pop(obj, None)
                elif opcode == 2:
                    x, y = struct.unpack("=ii", data)
                    out = self.displays[obj]
                    self.points[obj] = (round(out["position"]["x"] + x / out["scale"]),
                                        round(out["position"]["y"] + y / out["scale"]))

    def move(self, x, y):
        if self.umbriel:
            stamp = time.monotonic_ns() // 1_000_000 & 0xffffffff
            self.send(self.device, 1, stamp, x, y, self.width, self.height)
            self.send(self.device, 4)  # zwlr_virtual_pointer_v1.frame
        else:
            self.send(self.device, 9, x * 256, y * 256)
        self.sync()

    def click(self):
        for down in (1, 0):
            if self.umbriel:
                self.send(self.device, 2, self.timestamp(), 0x110, down)
                self.send(self.device, 4)
            else:
                self.send(self.device, 2, 0x110, down)
        self.sync()

    @staticmethod
    def timestamp():
        return time.monotonic_ns() // 1_000_000 & 0xffffffff

    def key(self, code):
        if self.umbriel and self.keyboard is None:
            manager = self.bind("zwp_virtual_keyboard_manager_v1")
            self.keyboard = self.child(manager, 0, self.seat)
            keymap = b"""xkb_keymap {
                xkb_keycodes { include "evdev+aliases(qwerty)" };
                xkb_types { include "complete" };
                xkb_compatibility { include "complete" };
                xkb_symbols { include "pc+us+inet(evdev)" };
            };\0"""
            fd = os.memfd_create("a11y-isolated-test-keyboard", os.MFD_CLOEXEC)
            try:
                os.write(fd, keymap)
                message = struct.pack("=IIII", self.keyboard, 16 << 16, 1, len(keymap))
                self.conn.sendmsg([message], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, struct.pack("i", fd))])
            finally:
                os.close(fd)
            self.sync()
        for down in (1, 0):
            if self.umbriel:
                self.send(self.keyboard, 1, self.timestamp(), code, down)
            else:
                self.send(self.device, 10, code, down)
        self.sync()

    def point(self):
        if self.umbriel:
            self.sync()
            return next(iter(self.points.values()), None)
        return kwin_point(self.runtime)

    def close(self):
        self.conn.close()


def until(query, timeout=5):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if result := query():
            return result
        time.sleep(0.04)
    raise AssertionError("expected isolated test state did not appear")


def call(client, tool, arguments):
    data, _, failed = client.call_json(tool, arguments, timeout=12)
    assert not failed, (tool, data)
    return data


def window(client, title):
    return until(lambda: next((
        row for row in call(client, "desktop_windows", {"title": title})["windows"]
        if row.get("width", 0) > 0 and row.get("height", 0) > 0
    ), None))


def run(client, win, *steps, reason=None):
    result = call(client, "desktop_run", {"window": win, "items": [{"id": "probe", "steps": list(steps)}]})
    assert [failure["reason"] for failure in result["failures"]] == ([reason] if reason else []), result
    return result


def run_settled(client, target, *steps):
    """Runs a click on a screenshot, again when the window changed its size after the screenshot."""
    for _ in range(5):
        row, first = target()
        result = call(client, "desktop_run", {"window": row["id"], "items": [{"id": "probe", "steps": [first, *steps]}]})
        if not {failure["reason"] for failure in result["failures"]} & {"stale_frame", "no_coordinates"}:
            break
        time.sleep(0.2)
    return result


def click(name, **options):
    return {"op": "click", "target": {"name": name}, "takeover": True, **options}


def key(chord, **options):
    return {"op": "key", "key": chord, "takeover": True, **options}


def text(value):
    return {"op": "type", "text": value, "takeover": True}


def screenshot_point(client, window_row, x, y):
    shot, _ = client.call("desktop_screenshot", {"window": window_row["id"]}, timeout=12)
    assert not shot.get("isError"), shot
    line = next(part["text"] for part in shot["content"] if part["type"] == "text")
    frame_id, w, h = re.search(r"frame (f\d+) · (\d+)x(\d+) px", line).groups()
    px = (x - window_row["x"]) * int(w) / window_row["width"]
    py = (y - window_row["y"]) * int(h) / window_row["height"]
    return {"op": "click", "at": {"frame": frame_id, "x": round(px), "y": round(py)}, "takeover": True}


def screenshot_click(client, window_row, name):
    win = window_row["id"]
    tree, _ = client.call("desktop_observe", {"window": win}, timeout=12)
    line = next(line for line in tree["content"][0]["text"].splitlines() if f'"{name}"' in line)
    ref = re.search(r"\[ref=(\w+)\]", line)[1]
    frame = call(client, "desktop_inspect", {"ref": ref})["frame"]
    run(client, win, screenshot_point(
        client, window_row, frame["x"] + frame["width"] / 2, frame["y"] + frame["height"] / 2
    ))


def native_workflow(client, runtime, binary):
    title = "Wayland native terminal fixture"
    result = runtime / "native-result"
    proc = subprocess.Popen([
        binary, "--title", title, "-e", "/usr/bin/bash", "-c",
        'IFS= read -r line; printf %s "$line" > "$1"; IFS= read -r _',
        "native-fixture", str(result),
    ])
    try:
        def middle():
            native = window(client, title)
            return native, screenshot_point(
                client, native, native["x"] + native["width"] / 2, native["y"] + native["height"] / 2
            )

        done = run_settled(client, middle, text("Native 한글 😀\n"))
        assert done["done"] == 1, done
        until(lambda: result.is_file() and result.read_text() == "Native 한글 😀")
    finally:
        stop(proc)


def xwayland_fixture(result):
    import gi
    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk

    win = Gtk.Window(title=XWAYLAND)
    entry = Gtk.Entry()
    entry.connect("changed", lambda entry: Path(result).write_text(entry.get_text(), encoding="utf-8"))
    win.add(entry)
    win.show_all()
    Gtk.main()


def xwayland_workflow(client, runtime):
    value = runtime / "xwayland-text"
    proc = subprocess.Popen([sys.executable, __file__, "--xwayland-fixture", str(value)],
                            env=dict(os.environ, GDK_BACKEND="x11"))
    try:
        win = window(client, XWAYLAND)["id"]
        run(client, win, text("XWayland 한글 😀"))
        until(lambda: value.is_file() and value.read_text() == "XWayland 한글 😀")
    finally:
        stop(proc)


def cursor_workflow(client, runtime, umbriel, win, events):
    def released_after(index):
        recorded = events()
        if any(e[0] == "button-release" and e[3] == "Notes" for e in recorded[index:]):
            return len(recorded)
        return None

    pointer = VirtualPointer(runtime, umbriel)
    try:
        pointer.move(35, 65)
        until(lambda: pointer.point() == (35, 65))
        count = len(events())
        result = run(client, win, click("Notes"))
        assert not result.get("warnings"), result
        until(lambda: pointer.point() == (35, 65))
        # The fixture writes its event file asynchronously. Drain the first
        # click's release before waiting for the second run's release.
        count = until(lambda: released_after(count))
        request = client.send_request("tools/call", {"name": "desktop_run", "arguments": {"window": win, "items": [{
            "id": "external-motion", "steps": [click("Notes"), {"op": "wait", "ms": 2500}, text("would leak")],
        }]}})
        until(lambda: released_after(count))
        pointer.move(50, 80)
        reply = client.wait_response(request, timeout=8)["result"]
        result = json.loads(reply["content"][0]["text"])
        assert (result.get("stopped") or {}).get("reason") == "user_intervened", result
        # Cursor metadata can arrive after seat activity stopped the run.
        until(lambda: pointer.point() == (50, 80))
    finally:
        pointer.close()


def idle_workflow(client, runtime, umbriel, win, events, repeat):
    """Check false positives and measure single-event detection between transactions."""
    sender = VirtualPointer(runtime, umbriel)
    try:
        sender.move(35, 65)
        until(lambda: sender.point() == (35, 65))
        detections = {"key": 0, "click": 0}
        for attempt in range(repeat):
            for kind in ("quiet", "key", "click"):
                own = len(events())
                steps = [key("F8"), {"op": "wait", "ms": 1200 if kind == "quiet" else 850}, key("F9")]
                request = client.send_request("tools/call", {"name": "desktop_run", "arguments": {
                    "window": win, "items": [{"id": kind, "steps": steps}],
                }})
                until(lambda: any(e[:2] == ["key-release", "F8"] for e in events()[own:]))
                if kind != "quiet":
                    # Inject outside the input method's 150 ms forwarding window.
                    time.sleep(0.2)
                if kind == "key":
                    sender.key(68)  # F10, not generated by the takeover.
                elif kind == "click":
                    sender.click()
                result = json.loads(client.wait_response(request, timeout=8)["result"]["content"][0]["text"])
                stopped = (result.get("stopped") or {}).get("reason")
                assert not result["failures"], (attempt, kind, result)
                if kind == "quiet":
                    assert result["done"] == 1 and stopped is None, (attempt, result)
                else:
                    assert stopped in (None, "user_intervened"), (attempt, kind, result)
                    detections[kind] += stopped == "user_intervened"
                assert sender.point() == (35, 65), (attempt, kind, result)
        print(f"Seat activity: 0/{repeat} false positives; keyboard {detections['key']}/{repeat}; "
              f"stationary click {detections['click']}/{repeat}", flush=True)
        assert all(count == repeat for count in detections.values()), detections
    finally:
        sender.close()


def stop(proc):
    proc.terminate()
    try:
        proc.wait(timeout=3)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def exercise(binary, idle_repeat=0):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    assert os.environ.get("A11Y_AUTOPILOT_LOCK_FILE") == str(runtime / "input.lock"), "use isolated_session.sh only"
    state_path, events_path = runtime / "gtk-state.json", runtime / "gtk-events.json"
    umbriel = bool(os.environ.get("A11Y_WAYLAND_PROBE_UMBRIEL"))
    if not umbriel:
        subprocess.run([binary, "install", "--allow-input"], check=True, stdout=subprocess.DEVNULL)
    proc = subprocess.Popen([sys.executable, __file__, "--fixture", str(state_path), str(events_path)])
    client = McpClient(binary)
    try:
        client.initialize()
        main = window(client, TITLE)
        win = main["id"]
        assert (main["x"], main["y"]) != (0, 0), main
        window(client, OTHER)
        if umbriel:
            windows = {row["title"]: row for row in ipc(runtime, cmd="windows")}
            first, second, tile = (windows[title] for title in (TITLE, OTHER, TILED))
            assert first["floating"] and second["floating"] and not tile["floating"], windows
            assert (max(first["x"], second["x"]) < min(first["x"] + first["w"], second["x"] + second["w"]) and
                    max(first["y"], second["y"]) < min(first["y"] + first["h"], second["y"] + second["h"])), windows
            ipc(runtime, cmd="action", action="window-focus", window=second["id"])
            def covered():
                tiled = window(client, TILED)
                x = max(tiled["x"], first["x"]) + 30
                y = max(tiled["y"], first["y"]) + 30
                assert x < min(tiled["x"] + tiled["width"], first["x"] + first["w"])
                assert y < min(tiled["y"] + tiled["height"], first["y"] + first["h"])
                return tiled, screenshot_point(client, tiled, x, y)

        else:
            kwin_focus(runtime, OTHER)
        until(lambda: window(client, OTHER).get("focused"))
        state = lambda: json.loads(state_path.read_text(encoding="utf-8"))
        events = lambda: json.loads(events_path.read_text(encoding="utf-8"))

        run(client, win, click("Item 1"), click("Item 2", count=2), click("Item 3", button="right"),
            click("Item 4", button="middle"),
            {"op": "drag", "from": {"name": "Item 5"}, "to": {"name": "Item 6"}, "takeover": True},
            {"op": "scroll", "target": {"name": "Large row 0001"}, "dy": 100, "takeover": True},
            click("Notes"), text("old"), key("ctrl+a", holdMs=150), text("Ascii!? +"))
        until(lambda: state()["notes"] == "Ascii!? +")
        assert state()["checked"] == [1], (state(), events()[:20])
        first_press = next(e for e in events() if e[0] == "button-press")
        assert first_press[1] == 1 and first_press[3] == "Item 1", first_press
        assert window(client, OTHER)["focused"], "the sentinel was not restored"
        if umbriel:
            result = run_settled(client, covered)
            assert [failure["reason"] for failure in result["failures"]] == ["occluded"], result
        else:
            run(client, win, click("Notes"), key("ctrl+a"), key("y"))
            until(lambda: state()["notes"] == "z")  # Physical Y under the German layout.
            run(client, win, click("Notes"), key("ctrl+a"), text("Yz!? +"))
            until(lambda: state()["notes"] == "Yz!? +")
        observed = until(lambda: events() if any(e[:2] == ["key-release", "a"] for e in events()) else None)
        for expected in (["2button-press", 1], ["button-press", 3], ["button-press", 2],
                         ["motion-notify", True], ["scroll", False]):
            assert any(e[:2] == expected for e in observed), expected
        a = next(e[2] for e in observed if e[:2] == ["key-press", "a"])
        assert any(e[:2] == ["key-release", "a"] and e[2] - a >= 120 for e in observed), observed

        run(client, win, click("Notes"), key("ctrl+a"), text("한글 😀"))
        until(lambda: state()["notes"] == "한글 😀")
        count = len(events())
        run(client, win, click("Notes"), text("\t"), {"op": "window", "title": OTHER})
        until(lambda: any(e[:2] == ["key-press", "Tab"] and e[3] != OTHER for e in events()[count:]))
        assert not any(e[0].startswith("key-") and e[3] == OTHER for e in events()), events()[-20:]
        assert state()["notes"] == "한글 😀", state()
        screenshot_click(client, window(client, TITLE), "Item 7")
        until(lambda: state()["checked"] == [1, 7])

        run(client, win, click("Password"), text("forbidden"), reason="secure_field")
        assert state()["passwordLength"] == 7, state()
        count = len(events())
        request = client.send_request("tools/call", {"name": "desktop_run", "arguments": {"window": win, "items": [{
            "id": "focus-loss", "steps": [click("Notes"), {"op": "wait", "ms": 1200}, text("would leak")],
        }]}})
        until(lambda: any(e[0] == "button-release" and e[3] == "Notes" for e in events()[count:]))
        if umbriel:
            ipc(runtime, cmd="action", action="window-focus", window=second["id"])
        else:
            kwin_focus(runtime, OTHER)
        reply = client.wait_response(request, timeout=8)["result"]
        result = json.loads(reply["content"][0]["text"])
        assert [e["reason"] for e in result["failures"]] == ["focus_lost"], result
        assert state()["notes"] == "한글 😀", state()
        cursor_workflow(client, runtime, umbriel, win, events)
        assert state()["notes"] == "한글 😀", state()
        print("Cursor restored and external motion stopped takeover without restoring over it", flush=True)
        print(f"{'Umbriel' if umbriel else 'KWin'}: GTK3 element and frame clicks, buttons, drag, scroll, shortcuts, hold, Unicode, focus restoration and focus-loss refusal passed", flush=True)
        if not umbriel:
            xwayland_workflow(client, runtime)
            print("XWayland: Unicode delivered with local XTEST", flush=True)
        terminal = shutil.which("alacritty")
        if terminal:
            native_workflow(client, runtime, terminal)
            print("Alacritty: native window enumeration, isolated frame click and text passed", flush=True)
        if idle_repeat:
            idle_workflow(client, runtime, umbriel, win, events, idle_repeat)
    finally:
        try:
            client.close()
        finally:
            stop(proc)


def launch_umbriel_probe(script, child_flag):
    # AT-SPI uses the D-Bus daemon's activation environment. Both the
    # runtime directory and bus address must be private before it starts.
    runtime = Path(tempfile.mkdtemp(prefix="a11y-umbriel.", dir=f"/run/user/{os.getuid()}"))
    env = dict(os.environ)
    for key in (
        "DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
        "DBUS_SESSION_BUS_PID", "DBUS_SESSION_BUS_WINDOWID", "DBUS_STARTER_ADDRESS", "DBUS_STARTER_BUS_TYPE",
        "AT_SPI_BUS_ADDRESS", "NO_AT_BRIDGE", "SESSION_MANAGER", "UMBRIEL_SOCKET", "LIBEI_SOCKET",
        "PIPEWIRE_RUNTIME_DIR", "PIPEWIRE_REMOTE", "PULSE_SERVER", "XDG_ACTIVATION_TOKEN",
        "A11Y_AUTOPILOT_NATIVE_HOSTS_DIR", "A11Y_AUTOPILOT_RELAY_SOCKET",
        "WLR_WL_OUTPUTS", "WLR_DRM_DEVICES",
    ):
        env.pop(key, None)
    env.update(
        XDG_RUNTIME_DIR=str(runtime), TMPDIR=str(runtime),
        DBUS_SYSTEM_BUS_ADDRESS=f"unix:path={runtime}/no-system-bus",
        XDG_SESSION_TYPE="wayland", XDG_CURRENT_DESKTOP="umbriel",
        WLR_BACKENDS="headless", WLR_HEADLESS_OUTPUTS="1", WLR_LIBINPUT_NO_DEVICES="1",
        WLR_RENDERER_ALLOW_SOFTWARE="1", GDK_BACKEND="wayland", GTK_A11Y="atspi",
        ATSPI_DBUS_IMPLEMENTATION="dbus-daemon", A11Y_AUTOPILOT_LOCK_FILE=str(runtime / "input.lock"),
        A11Y_WAYLAND_PROBE_UMBRIEL="1",
    )
    env[child_flag] = "1"

    def interrupted(signum, _):
        raise SystemExit(128 + signum)

    handlers = {sig: signal.signal(sig, interrupted) for sig in (signal.SIGHUP, signal.SIGTERM)}
    proc = None
    try:
        for key, name in [("CONFIG", "config"), ("DATA", "data"), ("STATE", "state"), ("CACHE", "cache")]:
            path = runtime / name
            path.mkdir()
            env[f"XDG_{key}_HOME"] = str(path)
        config = runtime / "session.conf"
        config.write_text(
            f"<busconfig><type>session</type><listen>unix:path={runtime}/bus</listen>"
            "<standard_session_servicedirs/><policy context='default'>"
            "<allow send_destination='*'/><allow receive_sender='*'/><allow own='*'/>"
            "</policy></busconfig>", encoding="utf-8",
        )
        proc = subprocess.Popen(
            ["dbus-run-session", f"--config-file={config}", "--", sys.executable, script, *sys.argv[1:]],
            env=env, start_new_session=True,
        )
        status = proc.wait()
    finally:
        for sig in handlers:
            signal.signal(sig, signal.SIG_IGN)
        try:
            if proc is not None:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                proc.wait()
            doc = runtime / "doc"
            for name in ("fusermount3", "fusermount"):
                command = shutil.which(name)
                if command and subprocess.run(
                    [command, "-uz", "--", doc], stderr=subprocess.DEVNULL,
                ).returncode == 0:
                    break
            # A stale FUSE mount can reject stat(), but still appears here.
            with open("/proc/self/mountinfo", encoding="utf-8") as mounts:
                if any(line.split(" ", 5)[4] == str(doc) for line in mounts):
                    raise RuntimeError(f"could not unmount {doc}; keeping {runtime}")
            shutil.rmtree(runtime)
        finally:
            for sig, handler in handlers.items():
                signal.signal(sig, handler)
    return status if status >= 0 else 128 - status


def umbriel_runtime():
    runtime = Path(os.environ.get("XDG_RUNTIME_DIR", "/")).resolve()
    bus = os.environ.get("DBUS_SESSION_BUS_ADDRESS", "").partition(",")[0]
    error = "refusing to run Umbriel probe without a private runtime and session bus"
    if (runtime.parent != Path(f"/run/user/{os.getuid()}")
            or not runtime.name.startswith("a11y-umbriel.")
            or bus != f"unix:path={runtime}/bus" or not (runtime / "bus").is_socket()):
        raise RuntimeError(error)
    info = runtime.stat()
    if info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != 0o700:
        raise RuntimeError(error)
    return runtime


@contextmanager
def umbriel_session(umbriel, settings):
    runtime = umbriel_runtime()
    config = runtime / "umbriel.toml"
    config.write_text(settings, encoding="utf-8")
    log_path = runtime / "umbriel.log"
    with log_path.open("w") as log:
        proc = subprocess.Popen([str(umbriel), "-c", str(config)], stdout=log, stderr=log)
        try:
            def socket_name():
                if proc.poll() is not None:
                    raise RuntimeError(f"Umbriel exited: {log_path.read_text()}")
                return next((
                    path.name for path in runtime.glob("wayland-*")
                    if path.is_socket() and (runtime / f"umbriel-{path.name}.sock").is_socket()
                ), None)

            os.environ["WAYLAND_DISPLAY"] = until(socket_name)
            yield
        finally:
            stop(proc)


def display_fixture(state_path, monitor_index):
    import gi

    gi.require_version("Gtk", "3.0")
    gi.require_version("Gdk", "3.0")
    from gi.repository import Gdk, GLib, Gtk

    state = {"clicks": 0, "drag": 0, "scroll": 0, "shortcuts": 0, "text": "", "pressed": 0, "released": 0}
    window = Gtk.Window(title="Wayland display probe")
    window.set_default_size(500, 300)
    content = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12, margin=45)
    window.add(content)
    button = Gtk.Button(label="Display probe")
    button.set_name("display-probe")
    color = Gtk.CssProvider()
    color.load_from_data(b"#display-probe { background: #ef00c9; color: black; min-height: 90px; }")
    button.get_style_context().add_provider(color, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
    area = Gtk.EventBox()
    area.set_size_request(-1, 100)
    area.add_events(Gdk.EventMask.POINTER_MOTION_MASK | Gdk.EventMask.BUTTON_PRESS_MASK |
                    Gdk.EventMask.BUTTON_RELEASE_MASK | Gdk.EventMask.SCROLL_MASK)
    area.add(Gtk.Label(label="Pointer probe"))
    entry = Gtk.Entry()
    password = Gtk.Entry(visibility=False)
    password.set_placeholder_text("Password probe")
    content.pack_start(button, False, False, 0)
    content.pack_start(area, False, False, 0)
    content.pack_start(entry, False, False, 0)
    content.pack_start(password, False, False, 0)

    def clicked(_):
        state["clicks"] += 1
        entry.grab_focus()

    def motion(_, event):
        if event.state & Gdk.ModifierType.BUTTON1_MASK:
            state["drag"] += 1
        return False

    def scroll(*_):
        state["scroll"] += 1
        return True

    def shortcut(_, event):
        if event.state & Gdk.ModifierType.CONTROL_MASK and event.keyval == Gdk.KEY_F6:
            state["shortcuts"] += 1
            return True
        if event.state & Gdk.ModifierType.CONTROL_MASK and event.keyval == Gdk.KEY_F7:
            password.grab_focus()
            return True
        return False

    def save():
        surface = window.get_window()
        monitor = window.get_display().get_monitor_at_window(surface) if surface is not None else None
        if monitor is not None:
            rect = monitor.get_geometry()
            state["monitor"] = [rect.x, rect.y, rect.width, rect.height]
            state["window_size"] = list(window.get_size())
        path = Path(state_path)
        temp = path.with_suffix(".tmp")
        temp.write_text(json.dumps(state), encoding="utf-8")
        temp.replace(path)
        return GLib.SOURCE_CONTINUE

    button.connect("clicked", clicked)
    area.connect("motion-notify-event", motion)
    area.connect("button-press-event", lambda *_: state.update(pressed=state["pressed"] + 1) or False)
    area.connect("button-release-event", lambda *_: state.update(released=state["released"] + 1) or False)
    area.connect("scroll-event", scroll)
    window.connect("key-press-event", shortcut)
    entry.connect("changed", lambda widget: state.update(text=widget.get_text()))
    password.connect("changed", lambda widget: state.update(password_received=bool(widget.get_text())))
    if os.environ["XDG_CURRENT_DESKTOP"] == "GNOME":
        window.fullscreen_on_monitor(window.get_screen(), int(monitor_index))
    window.show_all()
    entry.grab_focus()
    GLib.timeout_add(50, save)
    Gtk.main()


def portal_buttons(action, requested):
    # Intentionally confined to the portal backend in this disposable bus.
    import gi

    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi

    Atspi.set_timeout(500, 500)
    desktop = Atspi.get_desktop(0)

    def descendants(node):
        if node is None:
            return
        yield node
        for index in range(node.get_child_count()):
            yield from descendants(node.get_child_at_index(index))

    def activate(node):
        iface = node.get_action_iface()
        return iface is not None and iface.get_n_actions() > 0 and iface.do_action(0)

    stop = time.monotonic() + 12
    while time.monotonic() < stop and not requested.is_set():
        for index in range(desktop.get_child_count()):
            app = desktop.get_child_at_index(index)
            if app is None or "portal" not in (app.get_name() or "").lower():
                continue
            nodes = list(descendants(app))
            for node in nodes:
                name = (node.get_name() or "").strip("_").lower()
                states = node.get_state_set()
                if not states.contains(Atspi.StateType.SHOWING):
                    continue
                if action == "grant" and (
                    node.get_role() == Atspi.Role.TOGGLE_BUTTON
                    or node.get_role_name() == "toggle button"
                    or (node.get_role_name() == "switch" and "clipboard" not in name)
                    or (node.get_role_name() == "check box" and "remember" in name)
                ) and not states.contains(Atspi.StateType.CHECKED) and not states.contains(Atspi.StateType.PRESSED):
                    activate(node)
                if name in ({"share", "allow"} if action == "grant" else {"cancel", "deny"}) and states.contains(Atspi.StateType.SENSITIVE):
                    if activate(node):
                        return
        requested.wait(0.08)


def marker_point(image):
    import gi

    gi.require_version("GdkPixbuf", "2.0")
    from gi.repository import GdkPixbuf

    loader = GdkPixbuf.PixbufLoader.new_with_type("png")
    loader.write(base64.b64decode(image))
    loader.close()
    pixbuf = loader.get_pixbuf()
    width, height = pixbuf.get_width(), pixbuf.get_height()
    stride, channels = pixbuf.get_rowstride(), pixbuf.get_n_channels()
    data = pixbuf.get_pixels()
    points = []
    for y in range(0, height, 5):
        for x in range(0, width, 5):
            i = y * stride + x * channels
            if abs(data[i] - 239) <= 3 and data[i + 1] <= 3 and abs(data[i + 2] - 201) <= 3:
                points.append((x, y))
    assert len(points) > 50, (width, height, len(points))
    return (min(x for x, _ in points) + max(x for x, _ in points)) // 2, max(y for _, y in points), height


def probe_gnome_scale():
    from gi.repository import Gio, GLib

    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    service = "org.gnome.Mutter.DisplayConfig"
    path = "/org/gnome/Mutter/DisplayConfig"

    def dbus(method, args=None):
        return bus.call_sync(service, path, service, method, args, None, Gio.DBusCallFlags.NONE, 2000, None)

    serial, physical, logical, props = dbus("GetCurrentState").unpack()
    rows = []
    right = 0
    for _, _, _, transform, primary, monitors, _ in logical:
        members = []
        for spec in monitors:
            modes = next(modes for monitor, modes, _ in physical if monitor == spec)
            selected = next(mode for mode in modes if mode[-1].get("is-current"))
            scale = 2.0 if primary else 1.0
            assert scale in selected[-2], selected
            members.append((spec[0], selected[0], {}))
        rows.append((right, 0, scale, transform, primary, members))
        right += round(selected[1] / scale)
    dbus("ApplyMonitorsConfig", GLib.Variant("(uua(iiduba(ssa{sv}))a{sv})", (serial, 1, rows, {"layout-mode": GLib.Variant("u", props["layout-mode"])})))


def dismiss_gnome_overview():
    # When the overview is shown, capture sees a thumbnail rather than the app.
    subprocess.run([
        "gdbus", "call", "--session", "--dest", "org.gnome.Shell",
        "--object-path", "/org/gnome/Shell",
        "--method", "org.freedesktop.DBus.Properties.Set",
        "org.gnome.Shell", "OverviewActive", "<false>",
    ], check=True, stdout=subprocess.DEVNULL)


def exercise_displays(binary, compositor, sway_transform):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    assert runtime == Path("/session/runtime") and os.environ.get("A11Y_WAYLAND_PROBE_CHILD") == "1", "use the isolated display launcher"
    gnome = compositor == "gnome"
    if gnome:
        subprocess.run([binary, "install", "--allow-input"], check=True, stdout=subprocess.DEVNULL)
        if os.environ["A11Y_ISOLATED_SCALE"] == "2":
            probe_gnome_scale()
    client = McpClient(binary)
    client.initialize()

    def with_portal(action, execute):
        if not gnome:
            return execute()
        done = threading.Event()
        waiter = threading.Thread(target=portal_buttons, args=(action, done), daemon=True)
        waiter.start()
        try:
            return execute()
        finally:
            done.set()
            waiter.join(timeout=2)

    try:
        info = call(client, "desktop_info", {})
        outputs = info["displays"]
        if sway_transform:
            subprocess.run(["swaymsg", "output", outputs[0]["id"], "transform", sway_transform],
                           check=True, stdout=subprocess.DEVNULL)
            outputs = call(client, "desktop_info", {})["displays"]
        assert len(outputs) == int(os.environ["A11Y_ISOLATED_OUTPUTS"]), info
        assert max(row["scale"] for row in outputs) == int(os.environ["A11Y_ISOLATED_SCALE"]), info
        print(f"{compositor} output geometry:", outputs, flush=True)
        if not gnome:
            # These are the actual IPC rows tested, not assumed protocol fields.
            ipc_outputs = json.loads(subprocess.check_output(["swaymsg", "-t", "get_outputs"]))
            assert len(ipc_outputs) == len(outputs), ipc_outputs
            print("sway GET_OUTPUTS fields:", sorted(ipc_outputs[0]), flush=True)
        for index, display in enumerate(outputs):
            display_id = display["id"]
            state_path = runtime / f"screen-{index}.json"
            proc = subprocess.Popen([sys.executable, __file__, "--display-fixture", str(state_path), str(index)])
            try:
                def state():
                    return json.loads(state_path.read_text(encoding="utf-8")) if state_path.exists() else {}

                def screenshot():
                    return client.call("desktop_screenshot", {"display": display_id}, timeout=35)[0]

                def plan(*steps):
                    return client.call_json("desktop_run", {"display": display_id, "items": [{"id": "display-probe", "steps": list(steps)}]}, timeout=35)[0]

                until(lambda: bool(state()))
                if not gnome:
                    subprocess.run(
                        ["swaymsg", f'[title="^Wayland display probe$"] move container to output {display_id}; '
                                    '[title="^Wayland display probe$"] focus'],
                        check=True, stdout=subprocess.DEVNULL,
                    )
                if index == 0 and gnome:
                    refused = with_portal("deny", lambda: plan(key("ctrl+f6")))
                    assert "portal refused" in json.dumps(refused) and state()["shortcuts"] == 0, refused
                    row = next(row for row in call(client, "desktop_windows", {"title": "Wayland display probe"})["windows"]
                               if row["title"] == "Wayland display probe")
                    refused, _, _ = client.call_json("desktop_run", {"window": row["id"], "items": [{"steps": [key("ctrl+f6")]}]})
                    assert "use a display plan" in json.dumps(refused) and state()["shortcuts"] == 0, refused
                expected_monitor = [display[field] for field in ("x", "y", "width", "height")]
                until(lambda: state().get("monitor") == expected_monitor)
                if gnome:
                    until(lambda: state().get("window_size") == expected_monitor[2:])
                    dismiss_gnome_overview()

                shot = with_portal("grant", screenshot) if index == 0 else screenshot()
                assert not shot.get("isError"), shot
                if index == 0 and gnome:
                    # Confirm that capture works again without another consent
                    # prompt, after the consent dialog has left the desktop.
                    shot = screenshot()
                    assert not shot.get("isError"), shot
                line = next(part["text"] for part in shot["content"] if part["type"] == "text")
                frame, _, _ = re.search(r"frame (f\d+) · (\d+)x(\d+) px", line).groups()
                data = next(part["data"] for part in shot["content"] if part["type"] == "image")
                x, bottom, height = marker_point(data)

                def at(px, py):
                    assert 0 <= py < height, (px, py, height)
                    return {"frame": frame, "x": px, "y": py}

                ratio = height / display["height"]
                point = at(x, bottom - round(25 * ratio))
                pointer_area = at(x, bottom + round(45 * ratio))
                endpoint = at(x + round(60 * ratio), pointer_area["y"])
                result = plan(
                    {"op": "move", "at": point, "takeover": True},
                    {"op": "click", "at": point, "takeover": True},
                    {"op": "drag", "path": [pointer_area, endpoint], "takeover": True},
                    {"op": "scroll", "at": endpoint, "dy": 200, "takeover": True},
                )
                assert not result["failures"], result
                if gnome:
                    assert any("sharing indicator" in warning for warning in result["warnings"]), result
                else:
                    assert any("layer-shell surface geometry" in warning for warning in result["warnings"]), result
                try:
                    until(lambda: state()["clicks"] == 1 and state()["drag"] > 0 and state()["scroll"] > 0)
                except AssertionError as error:
                    raise AssertionError((state(), point, pointer_area, endpoint, result)) from error

                if not gnome:
                    # Restoring the pointer can focus the other output's empty
                    # workspace under sway's focus-follows-mouse default.
                    subprocess.run(["swaymsg", '[title="^Wayland display probe$"] focus'],
                                   check=True, stdout=subprocess.DEVNULL)
                result = plan(key("ctrl+f6"), text("Ab!?"))
                assert not result["failures"], result
                until(lambda: state()["shortcuts"] == 1 and state()["text"] == "Ab!?")
                korean = plan(text("z한글"))
                if korean["failures"]:
                    assert gnome and "no EIS text device" in json.dumps(korean), korean
                    assert state()["text"] == "Ab!?", state()
                else:
                    until(lambda: state()["text"] == "Ab!?z한글")
                result = plan(key("ctrl+f7"), text("must-not-arrive"))
                assert [failure["reason"] for failure in result["failures"]] == ["secure_field"], result
                assert not state().get("password_received"), state()
                if not gnome and index == 0:
                    target = window(client, "Wayland display probe")
                    shot, _ = client.call("desktop_screenshot", {"window": target["id"]}, timeout=12)
                    assert not shot.get("isError"), shot
                    line = next(part["text"] for part in shot["content"] if part["type"] == "text")
                    win_frame = re.search(r"frame (f\d+) ·", line)[1]
                    data = next(part["data"] for part in shot["content"] if part["type"] == "image")
                    wx, wy, _ = marker_point(data)
                    run(client, target["id"], {"op": "click", "at": {"frame": win_frame, "x": wx, "y": wy - 20}, "takeover": True})
                    until(lambda: state()["clicks"] == 2)
                print(f"{compositor} {display_id}: screenshot click, drag, scroll, shortcut, ASCII, "
                      f"Korean {'refused before sending' if korean['failures'] else 'delivered'}, password rejected"
                      f"{f' (sway transform: {sway_transform})' if index == 0 and sway_transform else ''}", flush=True)
                if not gnome and index == len(outputs) - 1:
                    before = state()
                    client.send_request("tools/call", {"name": "desktop_run", "arguments": {
                        "display": display_id, "items": [{"steps": [
                            {"op": "click", "at": pointer_area, "holdMs": 5000, "takeover": True},
                        ]}],
                    }})
                    until(lambda: state()["pressed"] == before["pressed"] + 1)
                    assert state()["released"] == before["released"], state()
                    client.proc.kill()
                    assert client.proc.wait(timeout=3) == -9
                    try:
                        until(lambda: state()["released"] == before["released"] + 1, timeout=2)
                    except AssertionError as error:
                        raise AssertionError(f"sway did not release after server SIGKILL: {state()}") from error
                    print("sway fixture received button release after server SIGKILL", flush=True)
            finally:
                stop(proc)
        if gnome:
            probe_gnome_pointer_policy(client, runtime, outputs[-1], len(outputs) - 1)
    finally:
        client.close()


def probe_sway_banner_failure(binary):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    assert runtime == Path("/session/runtime") and os.environ.get("A11Y_WAYLAND_PROBE_CHILD") == "1"
    path = runtime / "no-banner.json"
    fixture = subprocess.Popen([sys.executable, __file__, "--display-fixture", str(path), "0"])
    try:
        def state():
            return json.loads(path.read_text(encoding="utf-8")) if path.exists() else {}

        until(lambda: bool(state()))
        subprocess.run(["swaymsg", '[title="^Wayland display probe$"] focus'], check=True, stdout=subprocess.DEVNULL)
        dummy = runtime / "unused-eis.sock"
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(dummy))
            listener.listen()
            listener.setblocking(False)
            for route, env in [("virtual", {}), ("direct EIS", {"LIBEI_SOCKET": str(dummy)})]:
                client = McpClient(binary, env=env)
                try:
                    client.initialize()
                    display = call(client, "desktop_info", {})["displays"][0]["id"]
                    result = client.call_json("desktop_run", {
                        "display": display, "items": [{"steps": [key("ctrl+f6")]}],
                    })[0]
                    assert [failure["reason"] for failure in result["failures"]] == ["banner_failed"], (route, result)
                    assert state()["shortcuts"] == 0, state()
                finally:
                    client.close()
            try:
                conn, _ = listener.accept()
            except BlockingIOError:
                pass
            else:
                conn.close()
                raise AssertionError("direct EIS connected without a visible banner")
        print("sway virtual input and direct EIS refused takeover without a banner", flush=True)
    finally:
        stop(fixture)


def probe_gnome_pointer_policy(client, runtime, display, monitor_index):
    protected = runtime / "keepassxc-probe"
    protected.symlink_to(sys.executable)
    path = runtime / "pointer-policy.json"

    def state():
        return json.loads(path.read_text(encoding="utf-8")) if path.exists() else {}

    for command, env in [(str(protected), os.environ), (sys.executable, dict(os.environ, NO_AT_BRIDGE="1"))]:
        path.unlink(missing_ok=True)
        fixture = subprocess.Popen(
            [command, __file__, "--display-fixture", str(path), str(monitor_index)], env=env,
        )
        try:
            until(lambda: state().get("window_size") == [display["width"], display["height"]])
            dismiss_gnome_overview()
            shot, _ = client.call("desktop_screenshot", {"display": display["id"]}, timeout=35)
            assert not shot.get("isError"), shot
            line = next(part["text"] for part in shot["content"] if part["type"] == "text")
            frame = re.search(r"frame (f\d+) ·", line)[1]
            data = next(part["data"] for part in shot["content"] if part["type"] == "image")
            x, y, height = marker_point(data)
            click = {"op": "click", "at": {"frame": frame, "x": x, "y": y - round(25 * height / display["height"])},
                     "takeover": True}
            args = {"display": display["id"], "items": [{"steps": [click]}]}
            result = client.call_json("desktop_run", args, timeout=35)[0]
            if command == str(protected):
                assert [failure["reason"] for failure in result["failures"]] == ["obstructed"], result
                assert state()["clicks"] == 0, state()
            else:
                assert not result["failures"], result
                assert any("the check for a protected app could not be completed" in warning
                           for warning in result["warnings"]), result
                until(lambda: state()["clicks"] == 1)
                args["items"][0]["steps"] = [key("ctrl+f6")]
                result = client.call_json("desktop_run", args, timeout=35)[0]
                assert [failure["reason"] for failure in result["failures"]] == ["focus_lost"], result
                assert state()["shortcuts"] == 0, state()
        finally:
            stop(fixture)
    print("GNOME blocked protected active apps and warned on unknown pointer focus without permitting keys", flush=True)


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "--display-fixture":
        display_fixture(sys.argv[2], sys.argv[3])
        return
    if len(sys.argv) == 3 and sys.argv[1] == "--xwayland-fixture":
        xwayland_fixture(sys.argv[2])
        return
    if len(sys.argv) == 4 and sys.argv[1] == "--fixture":
        fixture(sys.argv[2], sys.argv[3])
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=ROOT / "target/debug/a11y-autopilot")
    parser.add_argument("--umbriel", type=Path)
    parser.add_argument("--display-compositor", choices=["gnome", "sway"])
    parser.add_argument("--sway-transform", choices=["90", "180", "flipped"])
    parser.add_argument("--sway-missing-banner", action="store_true")
    parser.add_argument("--idle-repeat", type=int, default=0)
    args = parser.parse_args()
    binary = str(args.bin.resolve(strict=True))
    if (args.sway_transform or args.sway_missing_banner) and args.display_compositor != "sway":
        parser.error("sway safety probes require --display-compositor sway")
    if args.display_compositor:
        if os.environ.get("A11Y_WAYLAND_PROBE_CHILD") == "1":
            if args.sway_missing_banner:
                probe_sway_banner_failure(binary)
            else:
                exercise_displays(binary, args.display_compositor, args.sway_transform)
        else:
            launcher = HERE / ("isolated_gnome.sh" if args.display_compositor == "gnome" else "isolated_wlroots.sh")
            env = dict(os.environ, A11Y_ISOLATED_NO_BANNER_FONT=str(int(args.sway_missing_banner)))
            os.execve(launcher, [str(launcher), "python3", __file__, *sys.argv[1:]], env)
    elif os.environ.get("A11Y_WAYLAND_PROBE_CHILD") == "1":
        if args.umbriel:
            with umbriel_session(args.umbriel.resolve(strict=True), UMBRIEL_CONFIG):
                exercise(binary, args.idle_repeat)
        else:
            exercise(binary, args.idle_repeat)
    elif args.umbriel:
        sys.exit(launch_umbriel_probe(__file__, "A11Y_WAYLAND_PROBE_CHILD"))
    else:
        env = dict(os.environ, A11Y_ISOLATED_PORTALS="1", A11Y_WAYLAND_PROBE_CHILD="1",
                   KWIN_XKB_DEFAULT_KEYMAP="1", XKB_DEFAULT_LAYOUT="de")
        launcher = HERE / "isolated_session.sh"
        os.execve(launcher, [str(launcher), sys.executable, __file__, *sys.argv[1:]], env)


if __name__ == "__main__":
    main()
