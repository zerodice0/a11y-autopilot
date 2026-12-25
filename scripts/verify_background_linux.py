#!/usr/bin/env python3
"""Verify Linux background input on private Xvfb or KWin, never the desktop.

Run with system Python and --session x11, wayland or xwayland. On hosts
without Xvfb/Openbox, point A11Y_X11_ROOT at the unpacked packages.
"""

import argparse
import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

from mcp_client import McpClient
from verify_wayland_input import call, screenshot_point, stop, until, window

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
            if not x11:
                run(f"shortcut-{i}", action("key", key="F8"), reason="background_unavailable")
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


def exercise_mpx(binary, repetitions):
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    target_title = "AX Compare MPX Canvas"
    receipt = runtime / "mpx-canvas.json"
    front_receipt = runtime / "mpx-front.json"
    apps = []
    client = McpClient(binary)

    def state():
        return json.loads(receipt.read_text(encoding="utf-8"))

    def plan(*steps):
        return {"window": window_id, "items": [{"id": "native", "steps": steps}]}

    def run(*steps, reasons=()):
        result = call(client, "desktop_run", plan(*steps))
        assert [failure["reason"] for failure in result["failures"]] == list(reasons), result
        assert not result.get("stopped"), result

    def start_hold():
        return client.send_request("tools/call", {
            "name": "desktop_run", "arguments": plan(action("click", at=at, holdMs=2000)),
        })

    try:
        client.initialize()
        apps.append(subprocess.Popen([
            sys.executable, str(ROOT / "tests/fixtures/compare_gtk.py"), "mpx", str(receipt),
        ]))
        until(receipt.exists, timeout=10)
        apps.append(subprocess.Popen([
            sys.executable, str(ROOT / "tests/fixtures/gtk_checkboxes.py"),
            str(front_receipt), "--title", FRONT,
        ]))
        until(front_receipt.exists, timeout=10)
        target_xid, front_xid = [xdotool("search", "--onlyvisible", "--pid", app.pid).splitlines()[-1]
                                 for app in apps]
        xdotool("windowmove", "--sync", target_xid, 500, 300)
        xdotool("windowmove", "--sync", front_xid, 880, 30)
        xdotool("windowactivate", "--sync", front_xid)
        xdotool("mousemove", 1024, 700)
        until(lambda: window(client, FRONT).get("focused"))
        target = window(client, target_title)
        window_id = target["id"]
        at = screenshot_point(client, target, target["x"] + 60, target["y"] + 50)["at"]
        end = {**at, "x": at["x"] + 100, "y": at["y"] + 70}
        baseline = x_snapshot()
        clipboard = "X11 foreground clipboard"
        call(client, "desktop_clipboard", {"action": "write", "text": clipboard})

        # The first request is a key, not a mouse move. The target covers the
        # center where a new master reports coordinates even with its sprite
        # still on the root window.
        run(action("key", key="F9", holdMs=30))
        run(action("move", at=end), action("click", at=at, count=2),
            action("click", at=at, button="right"), action("click", at=at, button="middle"),
            action("click", at=at, modifiers=["shift"]),
            action("drag", path=[at, end], durationMs=150),
            action("scroll", at=at, dx=100, dy=100),
            action("type", text="한글"))
        first = until(lambda: (s if (s := state())["text"] == "한글" and s["key"] == 1 else None))
        assert first["double"] >= 1 and first["right"] == first["middle"] == first["modified"] == 1, first
        assert first["drag"] and first["motion"] and first["scroll"] == 2 and not first["held"], first
        seat = x_snapshot()
        assert seat[:4] == baseline[:4] and len(seat[4]) == len(baseline[4]) + 4, (baseline, seat)

        # Exact X11 hit testing must refuse a covered coordinate without even
        # submitting motion to the covering app.
        from Xlib import X, display
        conn = display.Display()
        try:
            screen = conn.screen()
            cover = screen.root.create_window(
                int(target["x"]), int(target["y"]), int(target["width"]), int(target["height"]),
                0, screen.root_depth, X.InputOutput, X.CopyFromParent,
                background_pixel=screen.black_pixel, override_redirect=1,
            )
            cover.map()
            conn.sync()
            covered = state()
            run(action("click", at=at), reasons=("background_unavailable",))
            assert state() == covered
        finally:
            conn.close()

        start = state()["release"]
        for _ in range(repetitions):
            run(action("click", at=at))
        until(lambda: state()["release"] == start + repetitions)
        assert x_snapshot() == seat

        # The app consumes the button-down, then stops while the guard still
        # owns the press. Its queued release must still be usable on resume.
        request = start_hold()
        until(lambda: state()["held"] == [1])
        apps[0].send_signal(signal.SIGSTOP)
        try:
            reply = client.wait_response(request, timeout=8)["result"]
            report = json.loads(reply["content"][0]["text"])
            assert not report["failures"], report
        finally:
            apps[0].send_signal(signal.SIGCONT)
        until(lambda: not state()["held"])
        assert apps[0].poll() is None
        assert call(client, "desktop_clipboard", {"action": "read"})["text"] == clipboard

        # A new MCP server should be able to use the same MPX pair after the
        # guard independently releases the interrupted hold.
        for field in ("held", "keyDown"):
            step = (action("click", at=at, holdMs=2000) if field == "held"
                    else action("key", key="F9", holdMs=2000))
            client.send_request("tools/call", {"name": "desktop_run", "arguments": plan(step)})
            until(lambda: state()[field])
            client.proc.kill()
            assert client.proc.wait(timeout=3) == -signal.SIGKILL
            until(lambda: not state()[field])
            client.close()
            client = McpClient(binary)
            client.initialize()
            target = window(client, target_title)
            window_id = target["id"]
            at = screenshot_point(client, target, target["x"] + 60, target["y"] + 50)["at"]
            run(action("click", at=at))
            assert x_snapshot() == seat
        print(f"x11 MPX: canvas input and {repetitions} repeats preserved core input and focus; "
              "occlusion, SIGSTOP/resume, SIGKILL release and seat reuse passed", flush=True)
    finally:
        client.close()
        for app in reversed(apps):
            stop(app)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--session", choices=["x11", "wayland", "xwayland"], required=True)
    parser.add_argument("--bin", type=Path, default=ROOT / "target/debug/a11y-autopilot")
    parser.add_argument("--rounds", type=int, default=10, choices=range(1, 20))
    parser.add_argument("--native", action="store_true", help="run the X11 native MPX scenario only")
    parser.add_argument("--repetitions", type=int, default=200)
    args = parser.parse_args()
    if args.native and (args.session != "x11" or args.repetitions < 1):
        parser.error("--native needs --session x11 and at least one repetition")
    binary = str(args.bin.resolve(strict=True))
    if os.environ.get("A11Y_BACKGROUND_PROBE_CHILD") == "1":
        assert Path(os.environ["A11Y_AUTOPILOT_LOCK_FILE"]).parent == Path(os.environ["XDG_RUNTIME_DIR"])
        if args.native:
            exercise_mpx(binary, args.repetitions)
        else:
            exercise(binary, args.session, args.rounds)
    else:
        launch = HERE / ("isolated_x11.sh" if args.session == "x11" else "isolated_session.sh")
        env = dict(os.environ, A11Y_BACKGROUND_PROBE_CHILD="1", A11Y_ISOLATED_PORTALS="1")
        extra = []
        if args.native:
            env["A11Y_X11_CHECK_SHUTDOWN"] = "1"
            extra = ["--native", "--repetitions", str(args.repetitions)]
        os.execve(launch, [str(launch), sys.executable, __file__, "--bin", binary,
                           "--session", args.session, "--rounds", str(args.rounds), *extra], env)


if __name__ == "__main__":
    main()
