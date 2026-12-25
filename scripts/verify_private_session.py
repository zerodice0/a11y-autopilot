#!/usr/bin/env python3
"""Verify a private Linux desktop nested inside an isolated compositor."""

import argparse
import json
import os
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import time
from pathlib import Path

from mcp_client import McpClient
from verify_wayland_input import stop, until

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
GTK_TITLE = "AX Checkbox Fixture"
TERMINAL_TITLE = "Private session native terminal"


def app_entry(data, app, command):
    desktop = data / "applications" / f"{app}.desktop"
    desktop.parent.mkdir(parents=True, exist_ok=True)
    # Desktop Entry Exec is not shell syntax. Quote arguments and escape
    # literal field-code introducers; the shell command is only a fixture.
    def quote(arg):
        arg = str(arg).replace("%", "%%").replace("\\", "\\\\\\\\")
        return '"' + re.sub(r'(["`$])', r'\\\\\1', arg) + '"'

    desktop.write_text(f"[Desktop Entry]\nType=Application\nName={app}\nExec={' '.join(map(quote, command))}\n")
    return desktop


def seat(runtime, bus_address=None):
    import dbus.service
    from dbus.mainloop.glib import DBusGMainLoop
    from gi.repository import GLib

    loop = GLib.MainLoop()
    bus = dbus.bus.BusConnection(bus_address or os.environ["DBUS_SESSION_BUS_ADDRESS"],
                                 mainloop=DBusGMainLoop())
    received = []
    path = "/PrivateSeatProbe"

    class Callback(dbus.service.Object):
        @dbus.service.method("io.github.zerodice0.PrivateSeatProbe", in_signature="s", out_signature="")
        def Report(self, value):
            received.append(json.loads(value))
            loop.quit()

    receiver = Callback(bus, path)
    script = runtime / "private-seat-probe.js"
    script.write_text(f"""
const window = workspace.activeWindow;
const point = workspace.cursorPos;
callDBus({json.dumps(bus.get_unique_name())}, {json.dumps(path)},
    "io.github.zerodice0.PrivateSeatProbe", "Report", JSON.stringify({{
      active: window ? String(window.internalId) : null,
      title: window ? window.caption : null,
      pointer: [point.x, point.y],
      size: workspace.screens.map(o => [o.geometry.width, o.geometry.height]),
    }}));
""")
    scripting = dbus.Interface(bus.get_object("org.kde.KWin", "/Scripting"), "org.kde.kwin.Scripting")
    try:
        script_id = scripting.loadScript(str(script), script.stem, signature="ss", timeout=2)
        try:
            target = bus.get_object("org.kde.KWin", f"/Scripting/Script{script_id}")
            dbus.Interface(target, "org.kde.kwin.Script").run(timeout=2)
            timeout = GLib.timeout_add(2000, lambda: (loop.quit(), GLib.SOURCE_REMOVE)[1])
            loop.run()
            assert received, "KWin probe did not return the active window and pointer"
            GLib.source_remove(timeout)
            return received[0]
        finally:
            scripting.unloadScript(script.stem, timeout=2)
    finally:
        receiver.remove_from_connection()
        bus.close()
        script.unlink()


def call(client, tool, args=None):
    result, _, failed = client.call_json(tool, args, timeout=18)
    assert not failed, (tool, args, result)
    return result


def error(client, tool, args, code):
    result, _, failed = client.call_json(tool, args, timeout=18)
    assert failed and result["error"] == code, (tool, args, result)


def rows(client, title=None):
    return call(client, "desktop_windows", {"title": title} if title else {})["windows"]


def run(client, win, *steps, app=None):
    target = {"app": app} if app else {"window": win}
    result = call(client, "desktop_run", {**target, "items": [{"id": "probe", "steps": steps}]})
    assert result["done"] == 1 and not result["failures"], result
    assert result["window"] == win, result


def screenshot(client, win):
    result, _ = client.call("desktop_screenshot", {"window": win}, timeout=18)
    assert not result.get("isError"), result
    image, metadata = result["content"][:2]
    assert image["mimeType"] == "image/png" and image["data"].startswith("iVBORw0KGgo"), image["mimeType"]
    match = re.search(r"frame (p\d+f\d+) · (\d+)x(\d+) px · window (p\d+w\d+)", metadata["text"])
    assert match and match[4] == win, metadata
    return {"frame": match[1], "x": int(match[2]) // 2, "y": int(match[3]) // 2}


def descendants(root):
    pending = [root]
    result = {}
    while pending:
        pid = pending.pop()
        try:
            stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            result[pid] = stat[19]  # starttime, not a reusable PID alone
        except FileNotFoundError:
            continue
        for task in Path(f"/proc/{pid}/task").glob("*"):
            try:
                pending.extend(map(int, (task / "children").read_text().split()))
            except FileNotFoundError:
                pass
    return result


def has_command(pid, command):
    try:
        return Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")[1:2] == [command]
    except FileNotFoundError:
        return False


def private_descendants(pid):
    # Host clipboard providers intentionally outlive the MCP server. Only the
    # guardian and its descendants belong to the private desktop.
    guardians = [child for child in descendants(pid) if has_command(child, b"private-desktop-guardian")]
    assert len(guardians) == 1, guardians
    return descendants(guardians[0])


def pss_mib(pids):
    total = 0
    for pid in pids:
        try:
            mem = Path(f"/proc/{pid}/smaps_rollup").read_text()
            total += int(re.search(r"^Pss:\s+(\d+)", mem, re.M)[1])
        except (FileNotFoundError, ProcessLookupError):
            pass
    return total / 1024


def private_env(pid):
    keys = {b"XDG_RUNTIME_DIR", b"DBUS_SESSION_BUS_ADDRESS", b"WAYLAND_DISPLAY"}
    return {k.decode(): v.decode() for item in Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
            if b"=" in item for k, v in [item.split(b"=", 1)] if k in keys}


def cleaned(known, private_runtime):
    if private_runtime.exists():
        return False
    for pid, identity in known.items():
        live = descendants(pid).get(pid)
        if live == identity:
            return False
    return True


def regression(client, mode, entry, native, outside, private_runtime):
    if mode == "ids":
        title = 'Private quote " w1'
        second = app_entry(entry.parent.parent, "PrivateSecondProbe",
                           [shutil.which("alacritty"), "--title", title])
        try:
            call(client, "desktop_open", {"app": str(second), "private": True})
            second_row = next(w for w in rows(client, title) if w["private"])
            candidates = {native["id"], second_row["id"]}
            result, _, failed = client.call_json("desktop_observe", {"app": native["app"]})
            assert failed and result["error"] == "ambiguous_window", result
            message = result["message"]
            assert set(re.findall(r"(?:windows: |, )(\w+) \"", message)) == candidates, message
            assert r'Private quote \" w1' in message, message
            for window in candidates:
                screenshot(client, window)
        finally:
            second.unlink()
    elif mode == "busy":
        plan = client.send_request("tools/call", {"name": "desktop_run", "arguments": {
            "window": native["id"], "items": [{"id": "wait", "steps": [{"op": "wait", "ms": 2000}]}],
        }})
        # Give the plan time to reach the child before sending the list request.
        time.sleep(0.15)
        listed, seconds, failed = client.call_json("desktop_windows", timeout=4)
        assert not failed and any(w["id"] == outside["id"] for w in listed["windows"]), listed
        assert seconds < 1, (seconds, listed)
        assert any(w.get("private") for w in listed["windows"]) or listed.get("warnings"), listed
        client.wait_response(plan, timeout=4)
        print(f"host windows returned in {seconds * 1000:.0f} ms", flush=True)
    elif mode == "idle-timeout":
        workers = [
            (pid, identity) for pid, identity in descendants(client.proc.pid).items()
            if has_command(pid, b"private-desktop-worker")
        ]
        assert len(workers) == 1, workers
        worker, identity = workers[0]
        os.kill(worker, signal.SIGSTOP)
        try:
            # The one-second poll interval plus the five-second reply deadline.
            time.sleep(6.5)
        finally:
            try:
                if descendants(worker).get(worker) == identity:
                    os.kill(worker, signal.SIGCONT)
            except ProcessLookupError:
                pass
        until(lambda: any(row["id"] == native["id"] for row in rows(client)), timeout=4)
    else:
        known = private_descendants(client.proc.pid)
        supervisors = [pid for pid in known if has_command(pid, b"private-desktop-supervisor")]
        assert len(supervisors) == 1, supervisors
        try:
            os.kill(supervisors[0], signal.SIGKILL)
            until(lambda: cleaned(known, private_runtime), timeout=3)
            if private_runtime.parent.name.startswith("a11y-p."):
                assert not private_runtime.parent.exists(), private_runtime.parent
        finally:
            # Also clean up when running the regression against the old server.
            for pid, identity in known.items():
                if descendants(pid).get(pid) == identity:
                    os.kill(pid, signal.SIGKILL)
    print(f"private regression {mode}: passed", flush=True)


def exercise(binary, runtime, mode, iteration, extras, compositor, idle, review):
    data = Path(os.environ["XDG_DATA_HOME"])
    fixture = ROOT / "tests/fixtures/gtk_checkboxes.py"
    gtk_state = runtime / f"gtk-{iteration}.json"
    written = runtime / f"terminal-{iteration}"
    baseline = seat(runtime)
    assert baseline["title"] == GTK_TITLE, baseline
    term = app_entry(data, "PrivateNativeProbe", [
        shutil.which("alacritty"), "--title", TERMINAL_TITLE, "-e", "/usr/bin/bash", "-c",
        'IFS= read -r line; printf %s "$line" > "$1"; IFS= read -r _', "native-probe", written,
    ])
    gtk = app_entry(data, "PrivateGtkProbe", [sys.executable, fixture, gtk_state, "--parity"])
    client = McpClient(binary, env=extras)
    try:
        client.initialize()
        outside = rows(client, GTK_TITLE)[0]
        assert not outside.get("private") and outside["focused"], outside
        outer_clipboard = f"outer clipboard {iteration}"
        call(client, "desktop_clipboard", {"action": "write", "text": outer_clipboard})
        app, cold, failed = client.call_json("desktop_open", {"app": str(term), "private": True}, timeout=35)
        assert not failed and app.get("private"), (app, rows(client))
        native = next(w for w in app["windows"] if w["title"] == TERMINAL_TITLE)
        assert native["private"] and re.fullmatch(r"p\d+w\d+", native["id"]), native
        win = native["id"]
        env = private_env(native["pid"])
        private_runtime = Path(env["XDG_RUNTIME_DIR"])
        assert private_runtime != runtime and env["DBUS_SESSION_BUS_ADDRESS"] != os.environ["DBUS_SESSION_BUS_ADDRESS"]
        if review:
            regression(client, review, term, native, outside, private_runtime)
            return None
        cold_pss = pss_mib(private_descendants(client.proc.pid))
        print(f"{iteration}: first private app {cold * 1000:.0f} ms, private tree {cold_pss:.1f} MiB PSS", flush=True)
        assert seat(runtime) == baseline, "opening the native app changed the outer seat"

        if compositor == "kwin":
            assert seat(private_runtime, env["DBUS_SESSION_BUS_ADDRESS"])["size"] == [[1920, 1200]]
        elif compositor == "umbriel":
            with socket.socket(socket.AF_UNIX) as conn:
                conn.settimeout(2)
                conn.connect(str(private_runtime / f"umbriel-{env['WAYLAND_DISPLAY']}.sock"))
                conn.sendall(b'{"cmd":"outputs"}\n')
                with conn.makefile() as reply:
                    outputs = json.loads(reply.readline())["ok"]
            assert [output["logical_size"] for output in outputs if output["enabled"]] == [
                {"width": 1920, "height": 1200}
            ], outputs
        else:
            assert (private_runtime / f"{compositor}.log").exists(), private_runtime
        assert any(w["id"] == win and w["private"] for w in rows(client)), "private window not merged"
        call(client, "desktop_clipboard", {"private": True, "action": "write", "text": "inner clipboard"})
        assert call(client, "desktop_clipboard", {"window": win, "action": "read"})["text"] == "inner clipboard"
        assert call(client, "desktop_clipboard", {"action": "read"})["text"] == outer_clipboard
        delivery = {mode: True}
        other_mode = {"background" if mode == "takeover" else "takeover": True}
        point = screenshot(client, win)
        by_app, _ = client.call("desktop_screenshot", {"app": native["app"]}, timeout=18)
        assert not by_app.get("isError"), by_app
        recording = call(client, "desktop_record", {"kind": "frames", "app": native["app"], "count": 2})
        assert recording["target"].startswith(f"window {win} "), recording
        prefix = win.split("w", 1)[0]
        first, second = recording["frames"]
        assert all(re.fullmatch(prefix + r"f\d+", frame["frame"]) for frame in (first, second)), recording
        # The first recorded frame, not just the default/last frame, routes to the private seat.
        point = {"frame": first["frame"], "x": first["width"] // 2, "y": first["height"] // 2}
        run(client, win, {"op": "click", "at": point, **delivery},
            {"op": "type", "text": "private input", **other_mode},
            {"op": "key", "key": "return", **delivery}, app=native["app"])
        until(lambda: written.exists() and written.read_text() == "private input")
        assert seat(runtime) == baseline, "private pointer/key input changed the outer seat"

        opened = call(client, "desktop_open", {"app": str(gtk), "private": True})
        gtk_window = next(w for w in opened["windows"] if w["title"] == GTK_TITLE)
        gtk_id = gtk_window["id"]
        tree, _ = client.call("desktop_observe", {"window": gtk_id})
        assert not tree.get("isError"), tree
        text = tree["content"][0]["text"]
        refs = {}
        for name in ("Item 1", "Notes", "Password"):
            ref_match = re.search(rf'"{name}" \[ref=(p\d+e\d+)\]', text)
            assert ref_match, (name, text)
            refs[name] = ref_match[1]
        assert call(client, "desktop_inspect", {"ref": refs["Notes"]})["window"] == gtk_id
        found, _ = client.call("desktop_find", {"window": gtk_id, "name": "Item 1"})
        assert refs["Item 1"] in found["content"][0]["text"], found
        assert call(client, "desktop_menu", {"window": gtk_id})["items"]
        mark = {"window": gtk_id, "marks": [{"kind": "box", "target": refs["Item 1"], "label": "여기"}]}
        preview, _ = client.call("desktop_annotate", dict(mark, render=True))
        assert not preview.get("isError") and preview["content"][0]["mimeType"] == "image/png", preview
        shown = call(client, "desktop_annotate", mark)
        assert shown["presented"] and shown["window"] == gtk_id, shown
        cleared = call(client, "desktop_annotate", {"window": gtk_id, "clear": True})
        assert cleared["cleared"] and cleared["window"] == gtk_id, cleared
        point = screenshot(client, gtk_id)
        rendered, _ = client.call("desktop_annotate", {"window": gtk_id, "frame": point["frame"], "render": True,
                                                       "marks": [{"kind": "fill", "x": point["x"], "y": point["y"],
                                                                  "width": 2, "height": 2}]})
        assert not rendered.get("isError") and rendered["content"][0]["mimeType"] == "image/png", rendered
        run(client, gtk_id, {"op": "press", "target": {"ref": refs["Item 1"]}},
            {"op": "setValue", "ref": refs["Notes"], "value": "GTK private value"})
        until(lambda: gtk_state.exists() and json.loads(gtk_state.read_text())["notes"] == "GTK private value")
        assert json.loads(gtk_state.read_text())["checked"] == [1]
        password = call(client, "desktop_inspect", {"ref": refs["Password"]})
        assert password.get("value") is None, password
        outer_app = outside["app"]
        chosen, _ = client.call("desktop_observe", {"app": outer_app, "maxDepth": 0})
        assert re.search(r"\[ref=e\d+\]", chosen["content"][0]["text"]), chosen
        error(client, "desktop_observe", {"window": outside["id"], "ref": refs["Notes"]}, "invalid_ref")
        error(client, "desktop_observe", {"window": gtk_id, "ref": "e1"}, "invalid_ref")
        error(client, "desktop_clipboard", {"private": True, "window": gtk_id, "action": "read"}, "invalid_arguments")
        assert seat(runtime) == baseline, "private GTK actions changed the outer seat"

        known = private_descendants(client.proc.pid)
        hot_pss = pss_mib(known)
        cleanup_started = time.monotonic()
        if idle:
            for row in (native, gtk_window):
                assert row["pid"] in known, row
                os.kill(row["pid"], signal.SIGTERM)
            try:
                until(lambda: not any(row.get("private") for row in rows(client)) or None)
            except AssertionError:
                raise AssertionError(("window remains after fixture exits", rows(client))) from None
            assert not cleaned(known, private_runtime), "the session closed before the idle interval"
            for _ in range(65):
                if cleaned(known, private_runtime):
                    break
                time.sleep(1)
            else:
                raise AssertionError(("empty desktop not reaped", rows(client), private_runtime.exists(),
                                      descendants(client.proc.pid)))
            elapsed = time.monotonic() - cleanup_started
            assert 59 <= elapsed <= 65, elapsed
            error(client, "desktop_screenshot", {"window": win}, "private_session_gone")
            restarted = call(client, "desktop_open", {"app": str(gtk), "private": True})
            assert restarted["windows"][0]["id"].split("w")[0] != win.split("w")[0], restarted
            print(f"{iteration}: idle cleanup {elapsed:.1f} s and stale ids refused", flush=True)
        else:
            client.proc.send_signal(signal.SIGKILL)
            client.proc.wait(timeout=3)
            until(lambda: cleaned(known, private_runtime), timeout=5)
            elapsed = (time.monotonic() - cleanup_started) * 1000
            probe = McpClient(binary, env=extras)
            try:
                probe.initialize()
                assert call(probe, "desktop_clipboard", {"action": "read"})["text"] == outer_clipboard
            finally:
                probe.close()
            print(f"{iteration}: {mode} / GTK / clipboard / outer seat unchanged; {hot_pss:.1f} MiB PSS, SIGKILL cleanup {elapsed:.0f} ms", flush=True)
        return cold * 1000, cold_pss, hot_pss
    finally:
        client.close()
        term.unlink()
        gtk.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=ROOT / "target/release/a11y-autopilot")
    parser.add_argument("--repeat", type=int, default=5)
    parser.add_argument("--idle", action="store_true", help="verify the 60-second idle shutdown and id expiry")
    parser.add_argument("--review", choices=("ids", "busy", "supervisor", "idle-timeout"))
    parser.add_argument("--compositor", default="kwin", choices=("kwin", "umbriel", "Xvfb"))
    parser.add_argument("--private-path", help="override PATH for the process that selects the compositor")
    parser.add_argument("--private-library-path", help="load libraries from an unpacked compositor package")
    args = parser.parse_args()
    binary = str(args.bin.resolve(strict=True))
    if os.environ.get("A11Y_PRIVATE_PROBE_CHILD") != "1":
        launcher = HERE / "isolated_session.sh"
        env = dict(os.environ, A11Y_ISOLATED_PORTALS="1", A11Y_PRIVATE_PROBE_CHILD="1")
        os.execve(launcher, [str(launcher), sys.executable, __file__, *sys.argv[1:]], env)
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    assert (runtime / "kwin.log").is_file() and os.environ["A11Y_AUTOPILOT_LOCK_FILE"] == str(runtime / "input.lock")
    assert shutil.which("alacritty"), "Alacritty is required for the native-input proof"
    extras = {key: value for key, value in [("PATH", args.private_path),
                                            ("LD_LIBRARY_PATH", args.private_library_path)] if value}
    fixture = ROOT / "tests/fixtures/gtk_checkboxes.py"
    sentinel = subprocess.Popen([sys.executable, fixture, runtime / "outer-gtk.json"])
    try:
        until(lambda: seat(runtime)["title"] == GTK_TITLE)
        results = [exercise(binary, runtime, "background" if i % 2 else "takeover", i,
                            extras, args.compositor, args.idle and i == args.repeat, args.review)
                   for i in range(1, (1 if args.review else args.repeat) + 1)]
        if args.review:
            return
        cold, pss_first, pss_hot = zip(*results)
        print(f"{len(results)} passes: cold {min(cold):.0f}–{max(cold):.0f} ms (median {statistics.median(cold):.0f}); "
              f"private PSS median {statistics.median(pss_first):.1f} MiB first app, {statistics.median(pss_hot):.1f} MiB exercised")
    finally:
        stop(sentinel)


if __name__ == "__main__":
    main()
