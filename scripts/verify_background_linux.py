#!/usr/bin/env python3
"""Verify Linux background input on private Xvfb or KWin, never the desktop.

Run with system Python and --session x11, wayland or xwayland. On hosts
without Xvfb/Openbox, point A11Y_X11_ROOT at the unpacked packages.
"""

import argparse
import json
import os
import subprocess
import sys
import time
from pathlib import Path

from mcp_client import McpClient
from verify_wayland_input import call, stop, until, window

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
TARGET = "Background input target"
FRONT = "Background input foreground sentinel"


def xdotool(*args):
    return subprocess.check_output(["xdotool", *map(str, args)], text=True, timeout=3).strip()


def x_snapshot():
    from Xlib import display
    from Xlib.ext import xinput

    conn = display.Display()
    try:
        root = conn.screen().root
        active = root.get_full_property(conn.intern_atom("_NET_ACTIVE_WINDOW"), 0)
        pointer = root.query_pointer()
        focus = conn.get_input_focus().focus
        seats = conn.xinput_query_device(xinput.AllDevices).devices
        return (
            int(active.value[0]) if active else None,
            getattr(focus, "id", focus),
            pointer.root_x, pointer.root_y,
            sorted((device.deviceid, device.name) for device in seats),
        )
    finally:
        conn.close()


class KWinProbe:
    def __init__(self, runtime):
        import dbus
        import dbus.service
        from dbus.mainloop.glib import DBusGMainLoop

        DBusGMainLoop(set_as_default=True)
        self.bus = dbus.SessionBus()
        service = self.bus.get_object("org.kde.KWin", "/Scripting")
        self.scripting = dbus.Interface(service, "org.kde.kwin.Scripting")
        self.path = runtime / "a11y-background-probe.js"
        self.value = None
        probe = self

        class Reply(dbus.service.Object):
            @dbus.service.method("org.example.A11yBackgroundProbe", in_signature="s")
            def report(self, value):
                probe.value = json.loads(value)

        self.reply = Reply(self.bus, "/Probe")

    def snapshot(self, placement=None):
        import dbus
        from gi.repository import GLib

        self.value = None
        script = ""
        if placement:
            script = f"""
for (const [title, x, y] of {json.dumps(placement)}) {{
    const w = workspace.stackingOrder.find(w => !w.deleted && w.caption === title);
    const r = w.frameGeometry;
    r.x = x; r.y = y;
    w.frameGeometry = r;
}}
workspace.activeWindow = workspace.stackingOrder.find(w => w.caption === {json.dumps(FRONT)});
"""
        script += f"""
const pos = workspace.cursorPos;
callDBus({json.dumps(self.bus.get_unique_name())}, "/Probe", "org.example.A11yBackgroundProbe",
    "report", JSON.stringify([workspace.activeWindow.caption, pos.x, pos.y]));
"""
        self.path.write_text(script, encoding="utf-8")
        plugin = "a11y-background-probe"
        ident = self.scripting.loadScript(str(self.path), plugin, signature="ss", timeout=2)
        try:
            obj = self.bus.get_object("org.kde.KWin", f"/Scripting/Script{ident}")
            dbus.Interface(obj, "org.kde.kwin.Script").run(timeout=2)

            def reply():
                ctx = GLib.MainContext.default()
                while ctx.pending():
                    ctx.iteration(False)
                return self.value

            return until(reply, timeout=3)
        finally:
            self.scripting.unloadScript(plugin, timeout=2)
            self.path.unlink()


def action(op, name=None, **fields):
    return {"op": op, "background": True, **({"target": {"name": name}} if name else {}), **fields}


def exercise(binary, session, rounds):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    x11 = session == "x11"
    xwayland = session == "xwayland"
    paths = [runtime / "target.json", runtime / "foreground.json"]
    apps = []
    client = McpClient(binary)

    def state(path=paths[0]):
        return json.loads(path.read_text(encoding="utf-8"))

    def run(id_, *steps, reason=None):
        result = call(client, "desktop_run", {
            "window": target["id"], "items": [{"id": id_, "steps": steps}],
        })
        assert [e["reason"] for e in result["failures"]] == ([reason] if reason else []), result
        return result["ms"]

    try:
        client.initialize()
        for title, path, extra, backend in [
            (TARGET, paths[0], ["--parity"], "x11" if x11 or xwayland else "wayland"),
            (FRONT, paths[1], [], "x11" if x11 else "wayland"),
        ]:
            apps.append(subprocess.Popen([
                sys.executable, str(ROOT / "tests/fixtures/gtk_checkboxes.py"),
                str(path), "--title", title, *extra,
            ], env=dict(os.environ, GDK_BACKEND=backend)))
            until(path.exists, timeout=10)
        try:
            target = window(client, TARGET)
            window(client, FRONT)
        except AssertionError as error:
            raise AssertionError(call(client, "desktop_windows", {})) from error
        assert call(client, "desktop_info", {})["capabilities"]["background"] is True
        if x11:
            ids = [xdotool("search", "--onlyvisible", "--pid", p.pid).splitlines()[-1] for p in apps]
            xdotool("windowmove", ids[0], 50, 10)
            xdotool("windowmove", ids[1], 590, 40)
            xdotool("windowactivate", "--sync", ids[1])
            xdotool("mousemove", 1010, 620)
            snapshot = x_snapshot
        else:
            compositor = KWinProbe(runtime)
            assert compositor.snapshot([(TARGET, 50, 10), (FRONT, 590, 40)])[0] == FRONT
            snapshot = lambda: (compositor.snapshot(), x_snapshot() if xwayland else None)
        foreground = until(lambda: window(client, FRONT).get("focused"))
        assert foreground and not window(client, TARGET).get("focused")
        clipboard = "foreground clipboard"
        call(client, "desktop_clipboard", {"action": "write", "text": clipboard})
        baseline = snapshot()
        front_state = state(paths[1])
        timings = []
        for i in range(1, rounds + 1):
            text = f"한글 😀 {i}"
            timings.append(run(i, action("click", f"Item {i}"), action("key", "Notes", key="ctrl+a"),
                               action("type", "Notes", text=text)))
            run(f"shortcut-{i}", action("key", key="F8"), reason="background_unavailable")
            # A drawn surface has no accessible action, and no X11 or Wayland
            # pointer route is safe enough to stand in for one.
            run(f"canvas-{i}", action("click", "Input Surface"), reason="background_unavailable")
            drag = action("drag", **{"from": {"name": "Input Surface"}, "to": {"name": "Parity Scroll"}})
            run(f"drag-{i}", drag, reason="background_unavailable")
            run(f"move-{i}", action("move", "Input Surface"), reason="background_unavailable")
            run(f"scroll-{i}", action("scroll", "Parity Scroll", dy=15))
            observed = until(lambda: (s if (s := state())["notes"] == text
                                      and s["checked"] == list(range(1, i + 1))
                                      and not s["menuAction"]
                                      and s["scrollOffset"] == i * 15 else None))
            assert not observed["inputEvents"], observed
            run(f"popup-{i}", action("click", "Parity Combo"), reason="background_unavailable")
            run(f"password-{i}", action("type", "Password", text="not sent"), reason="secure_field")
            assert snapshot() == baseline, (baseline, snapshot())
            assert state(paths[1]) == front_state, state(paths[1])

        if x11:
            xdotool("windowmove", ids[1], 50, 10)
        else:
            compositor.snapshot([(FRONT, 50, 10)])
        covered = snapshot()
        run("covered-checkbox", action("click", "Item 20"))
        until(lambda: 20 in state()["checked"])
        assert snapshot() == covered and state(paths[1]) == front_state
        assert call(client, "desktop_clipboard", {"action": "read"})["text"] == clipboard
        if x11:
            # Background actions must not disrupt later physical input.
            xdotool("windowactivate", "--sync", ids[0])
            xdotool("key", "space")
            until(lambda: window(client, TARGET).get("focused"))
            assert apps[0].poll() is None
        print(f"{session}: {rounds}/{rounds} runs preserved foreground, focus, pointer, clipboard and devices; "
              f"covered click passed; plan ms={timings}", flush=True)
    finally:
        client.close()
        for app in reversed(apps):
            stop(app)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--session", choices=["x11", "wayland", "xwayland"], required=True)
    parser.add_argument("--bin", type=Path, default=ROOT / "target/debug/a11y-autopilot")
    parser.add_argument("--rounds", type=int, default=10, choices=range(1, 20))
    args = parser.parse_args()
    binary = str(args.bin.resolve(strict=True))
    if os.environ.get("A11Y_BACKGROUND_PROBE_CHILD") == "1":
        assert Path(os.environ["A11Y_AUTOPILOT_LOCK_FILE"]).parent == Path(os.environ["XDG_RUNTIME_DIR"])
        exercise(binary, args.session, args.rounds)
    else:
        launch = HERE / ("isolated_x11.sh" if args.session == "x11" else "isolated_session.sh")
        env = dict(os.environ, A11Y_BACKGROUND_PROBE_CHILD="1", A11Y_ISOLATED_PORTALS="1")
        os.execve(launch, [str(launch), sys.executable, __file__, "--bin", binary,
                           "--session", args.session, "--rounds", str(args.rounds)], env)


if __name__ == "__main__":
    main()
