#!/usr/bin/env python3
"""Exercise takeover against the GTK3 fixture in an isolated Wayland session.

Run: /usr/bin/python3 scripts/verify_wayland_input.py --bin target/debug/a11y-autopilot
Add --umbriel /path/to/umbriel to use an isolated headless Umbriel instead
of KWin and the KDE portal. GTK3 is required; Alacritty is probed if installed.
The probe does not use the user's desktop, clipboard or portal state.
"""

import argparse
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from mcp_client import McpClient

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
TITLE = "AX Checkbox Fixture"
OTHER = "Wayland takeover focus sentinel"
TILED = "Wayland takeover tiled sentinel"
UMBRIEL_CONFIG = f"""
[general]
show_cheatsheet = false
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

    # Set the fixture's own clipboard only in response to a known test shortcut.
    def on_key(_widget, event):
        if event.keyval == Gdk.KEY_F7:
            Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).set_text("한글 😀", -1)
            return True
        return False

    app.connect("key-press-event", on_key)
    watch(app)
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


def kwin_focus(runtime, title):
    import dbus

    bus = dbus.SessionBus()
    plugin = "a11y-probe-activate"
    path = runtime / f"{plugin}.js"
    path.write_text(f"""
const win = workspace.stackingOrder.find(w => !w.deleted && w.caption === {json.dumps(title)});
if (win) workspace.activeWindow = win;
""", encoding="utf-8")
    service = bus.get_object("org.kde.KWin", "/Scripting")
    scripting = dbus.Interface(service, "org.kde.kwin.Scripting")
    script = scripting.loadScript(str(path), plugin, signature="ss", timeout=2)
    try:
        obj = bus.get_object("org.kde.KWin", f"/Scripting/Script{script}")
        dbus.Interface(obj, "org.kde.kwin.Script").run(timeout=2)
    finally:
        scripting.unloadScript(plugin, timeout=2)
        path.unlink()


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

        done = run_settled(client, middle, text("Native OK"), key("return"))
        assert done["done"] == 1, done
        until(lambda: result.is_file() and result.read_text() == "Native OK")
    finally:
        stop(proc)


def stop(proc):
    proc.terminate()
    try:
        proc.wait(timeout=3)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def exercise(binary):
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
        other = window(client, OTHER)
        if umbriel:
            windows = {row["title"]: row for row in ipc(runtime, cmd="windows")}
            first, second, tile = (windows[title] for title in (TITLE, OTHER, TILED))
            assert first["floating"] and second["floating"] and not tile["floating"], windows
            assert (max(first["x"], second["x"]) < min(first["x"] + first["w"], second["x"] + second["w"]) and
                    max(first["y"], second["y"]) < min(first["y"] + first["h"], second["y"] + second["h"])), windows
            ipc(runtime, cmd="action", action="window-focus", window=second["id"])
            other = window(client, OTHER)
            def covered():
                tiled = window(client, TILED)
                x = max(tiled["x"], first["x"]) + 30
                y = max(tiled["y"], first["y"]) + 30
                assert x < min(tiled["x"] + tiled["width"], first["x"] + first["w"])
                assert y < min(tiled["y"] + tiled["height"], first["y"] + first["h"])
                return tiled, screenshot_point(client, tiled, x, y)

            result = run_settled(client, covered)
            assert [failure["reason"] for failure in result["failures"]] == ["obstructed"], result
            other = window(client, OTHER)
        assert other["focused"], "sentinel must start in front"
        state = lambda: json.loads(state_path.read_text(encoding="utf-8"))
        events = lambda: json.loads(events_path.read_text(encoding="utf-8"))

        run(client, win, click("Item 1"), click("Item 2", count=2), click("Item 3", button="right"),
            click("Item 4", button="middle"),
            {"op": "drag", "from": {"name": "Item 5"}, "to": {"name": "Item 6"}, "takeover": True},
            {"op": "scroll", "target": {"name": "Large row 0001"}, "dy": 100, "takeover": True},
            click("Notes"), text("old"), key("ctrl+a", holdMs=150), text("Ascii!? +"))
        until(lambda: state()["notes"] == "Ascii!? +")
        assert state()["checked"] == [1], (state(), events()[:20])
        assert window(client, OTHER)["focused"], "the sentinel was not restored"
        observed = until(lambda: events() if any(e[:2] == ["key-release", "a"] for e in events()) else None)
        for expected in (["2button-press", 1], ["button-press", 3], ["button-press", 2],
                         ["motion-notify", True], ["scroll", False]):
            assert any(e[:2] == expected for e in observed), expected
        a = next(e[2] for e in observed if e[:2] == ["key-press", "a"])
        assert any(e[:2] == ["key-release", "a"] and e[2] - a >= 120 for e in observed), observed

        if umbriel:
            run(client, win, click("Notes"), key("ctrl+a"), text("한글 😀"))
        else:
            run(client, win, click("Notes"), text("THIS MUST NOT TYPE 한글 😀"), reason="input_failed")
            assert state()["notes"] == "Ascii!? +", state()
            run(client, win, click("Notes"), key("ctrl+a"), key("F7"), key("ctrl+v"))
        until(lambda: state()["notes"] == "한글 😀")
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
        print(f"{'Umbriel' if umbriel else 'KWin'}: GTK3 element and frame clicks, buttons, drag, scroll, shortcuts, hold, Unicode, focus restoration and focus-loss refusal passed", flush=True)
        terminal = shutil.which("alacritty")
        if terminal:
            native_workflow(client, runtime, terminal)
            print("Alacritty: native window enumeration, isolated frame click and text passed", flush=True)
    finally:
        try:
            client.close()
        finally:
            stop(proc)


def exercise_umbriel(umbriel, binary):
    with tempfile.TemporaryDirectory(prefix="umbriel-probe-") as directory:
        runtime = Path(directory)
        os.environ.update(
            XDG_RUNTIME_DIR=directory,
            XDG_CONFIG_HOME=str(runtime / "config"),
            XDG_DATA_HOME=str(runtime / "data"),
            XDG_STATE_HOME=str(runtime / "state"),
            XDG_CACHE_HOME=str(runtime / "cache"),
            XDG_SESSION_TYPE="wayland",
            XDG_CURRENT_DESKTOP="umbriel",
            WLR_BACKENDS="headless",
            WLR_HEADLESS_OUTPUTS="1",
            WLR_RENDERER_ALLOW_SOFTWARE="1",
            GDK_BACKEND="wayland",
            ATSPI_DBUS_IMPLEMENTATION="dbus-daemon",
            A11Y_AUTOPILOT_LOCK_FILE=str(runtime / "input.lock"),
            A11Y_WAYLAND_PROBE_UMBRIEL="1",
        )
        config = runtime / "umbriel.toml"
        config.write_text(UMBRIEL_CONFIG, encoding="utf-8")
        with (runtime / "umbriel.log").open("w") as log:
            proc = subprocess.Popen([str(umbriel), "-c", str(config)], stdout=log, stderr=log)
            try:
                display = until(lambda: next((
                    path.name for path in runtime.glob("wayland-*")
                    if path.is_socket() and (runtime / f"umbriel-{path.name}.sock").is_socket()
                ), None))
                os.environ["WAYLAND_DISPLAY"] = display
                exercise(binary)
            finally:
                stop(proc)


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "--fixture":
        fixture(sys.argv[2], sys.argv[3])
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=ROOT / "target/debug/a11y-autopilot")
    parser.add_argument("--umbriel", type=Path)
    args = parser.parse_args()
    binary = str(args.bin.resolve(strict=True))
    if os.environ.get("A11Y_WAYLAND_PROBE_CHILD") == "1":
        if args.umbriel:
            exercise_umbriel(args.umbriel.resolve(strict=True), binary)
        else:
            exercise(binary)
    elif args.umbriel:
        env = dict(os.environ, A11Y_WAYLAND_PROBE_CHILD="1", ATSPI_DBUS_IMPLEMENTATION="dbus-daemon")
        for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DBUS_SESSION_BUS_ADDRESS",
                    "UMBRIEL_SOCKET", "AT_SPI_BUS_ADDRESS"):
            env.pop(key, None)
        os.execvpe("dbus-run-session",
                   ["dbus-run-session", "--", sys.executable, __file__, *sys.argv[1:]], env)
    else:
        env = dict(os.environ, A11Y_ISOLATED_PORTALS="1", A11Y_WAYLAND_PROBE_CHILD="1")
        launcher = HERE / "isolated_session.sh"
        os.execve(launcher, [str(launcher), sys.executable, __file__, "--bin", binary], env)


if __name__ == "__main__":
    main()
