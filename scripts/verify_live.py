#!/usr/bin/env python3
"""Live verification of a11y-autopilot through its MCP stdio interface.

Scenarios (all run a whole plan with one desktop_run call):

  calculator   macOS only. Opens Calculator in the background and runs ten
               multiplications (a = i*137, b = i+3, i = 1..10), pressing one
               button per digit and checking the display after each.
  calculator-background
               macOS only, opt-in. Sends ten expressions to Calculator in one
               batch while the owned front app is stopped, checking every result.
  checkboxes   Builds and starts a test app with 20 checkboxes (AppKit on macOS,
               GTK3 on Linux), turns on the odd ones and checks each, then
               compares the app's own state file with what was requested.
  extras       Same test app: setValue / insertText / focus on a text field,
               refusal of a password field, observe diff and a screenshot.
  mac-parity   macOS only. Verifies popup selection, numeric and date values,
               long text, stale/disabled controls, and menu shortcuts.
  mac-release  macOS only. Kills its own server mid-hold and checks that the
               fixture receives the pending key and mouse releases.
  gesture      macOS and isolated Linux, opt-in. Captures the fixture during
               a held drag, changes its path and releases it. On Linux, also
               checks a held modifier, idle release and server-death recovery.
  read-input-guard
               Isolated Linux. Read-only plans overlap held gestures, clicks and drags.
  guard        macOS only, not part of the default run. Checks the user input
               guard with synthetic key presses: input in another app does not
               stop a run, input in the target app does (user_intervened), Esc
               twice stops it from any app (user_abort). It briefly brings
               Calculator and the test app to the front and then restores the
               app that was in front.
  takeover     Not part of the default run (it takes over the pointer and the
               keyboard for a few seconds and brings the test app to the front;
               do not touch the mouse or the keyboard while it runs: the user's own
               input stops a takeover, which is what the next scenario checks).
               macOS and Linux X11. click, key and type reach the test app, a
               synthetic double Esc does not stop the run, the banner is on
               screen while the run lasts and gone afterwards, the app that was in
               front and the pointer position are given back, and a password
               field is refused. Linux needs xdotool for the banner and pointer
               checks; without it those checks are skipped.
  virtual-tools
               Linux, isolated X11 or KWin only. Click through a virtual-desktop
               screenshot frame, paste into the fixture and restore text and HTML.
  takeover-guard
               macOS only, not part of the default run. During a takeover, a key
               pressed by the "user" (another process) stops the run
               (user_intervened) and so does Esc twice (user_abort); both times
               the banner closes and the app in front and the pointer are put back.

Everything the script starts is stopped again. On macOS it also checks that the
frontmost app did not change.

    scripts/verify_live.py                      # every scenario of this platform
    scripts/verify_live.py --scenario calculator
    scripts/verify_live.py --bin target/release/a11y-autopilot --json results.json

The frontmost app check compares the app in front before and after a scenario.
It also fails when the person at the keyboard switches apps meanwhile.
"""

import argparse
import base64
import json
import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, HERE)

from mcp_client import McpClient, McpError  # noqa: E402

IS_MAC = platform.system() == "Darwin"
FIXTURE_TITLE = "AX Checkbox Fixture"
FIXTURE_BUNDLE_ID = "dev.a11y-autopilot.fixture"
KEY_Z = "6"  # virtual keycode of the letter z (macOS ANSI layout)


def log(message):
    print(message, flush=True)


# --------------------------------------------------------------------------- helpers


def frontmost_app():
    """Name and bundle id of the frontmost macOS app (no permissions needed)."""
    if not IS_MAC:
        return None
    try:
        asn = subprocess.run(["lsappinfo", "front"], capture_output=True, text=True, timeout=5).stdout.strip()
        info = subprocess.run(
            ["lsappinfo", "info", "-only", "bundleid", asn],
            capture_output=True,
            text=True,
            timeout=5,
        ).stdout
        match = re.search(r'"?CFBundleIdentifier"?\s*=\s*"([^"]+)"', info) or re.search(r'bundleID="([^"]+)"', info)
        return match.group(1) if match else " ".join(info.split())
    except (OSError, subprocess.SubprocessError):
        return None


def find_window(client, predicate, timeout=20):
    """Polls desktop_windows until a window satisfies `predicate`; returns its row."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        data, _, is_error = client.call_json("desktop_windows", {})
        if not is_error:
            for row in data["windows"]:
                if predicate(row):
                    return row
        time.sleep(0.25)
    raise RuntimeError("window did not appear in time")


def run_plan(client, window, items, **options):
    args = {"window": window, "items": items, **options}
    data, seconds, is_error = client.call_json("desktop_run", args, timeout=120)
    return data, seconds, is_error


def observe(client, window, **options):
    result, _ = client.call("desktop_observe", {"window": window, **options})
    return result["content"][0]["text"]


def parse_tree(text):
    """Yields (depth, role, name, ref, value) for each node line of an observe result."""
    for line in text.splitlines():
        stripped = line.lstrip(" ")
        if not stripped.startswith("- "):
            continue
        depth = (len(line) - len(stripped)) // 2
        body = stripped[2:]
        role = body.split(" ", 1)[0]
        name = None
        rest = body[len(role):].lstrip()
        if rest.startswith('"'):
            name, end = json_string(rest)
            rest = rest[end:]
        ref = rest.split("[ref=", 1)[1].split("]", 1)[0] if "[ref=" in rest else None
        value = None
        if "]: " in rest:
            value, _ = json_string(rest.split("]: ", 1)[1])
        yield depth, role, name, ref, value


def json_string(text):
    """Decodes the JSON string at the start of `text`; returns (value, chars consumed)."""
    decoder = json.JSONDecoder()
    value, end = decoder.raw_decode(text)
    return value, end


def kill(pid):
    try:
        os.kill(pid, signal.SIGTERM)
    except OSError:
        return
    for _ in range(40):
        try:
            os.kill(pid, 0)
        except OSError:
            return
        time.sleep(0.1)
    try:
        os.kill(pid, signal.SIGKILL)
    except OSError:
        pass


def banner_children(server_pid):
    out = subprocess.check_output(["ps", "-axo", "pid=,ppid=,command="], text=True)
    children = []
    for row in out.splitlines():
        pid, parent, command = row.strip().split(maxsplit=2)
        if int(parent) == server_pid and command.endswith(" banner --worker"):
            children.append(int(pid))
    return children


def running_processes(pids):
    if not pids:
        return []
    out = subprocess.run(
        ["ps", "-o", "pid=,stat=", "-p", ",".join(map(str, pids))],
        capture_output=True, text=True,
    )
    return [int(pid) for pid, state in map(str.split, out.stdout.splitlines()) if not state.startswith("Z")]


def build_screen_probe():
    exe = os.path.join(ROOT, "target", "fixtures", "screen_probe")
    source = os.path.join(ROOT, "tests", "fixtures", "screen_probe.swift")
    os.makedirs(os.path.dirname(exe), exist_ok=True)
    if not os.path.exists(exe) or os.path.getmtime(exe) < os.path.getmtime(source):
        subprocess.run(["swiftc", "-O", source, "-o", exe], check=True)
    return exe


def screen_probe(*args):
    return subprocess.run([build_screen_probe(), *args], capture_output=True, text=True, timeout=15, check=True).stdout


def cursor_position():
    """The pointer position as (x, y), or None where it cannot be read."""
    if IS_MAC:
        x, y = screen_probe("cursor").split()
        return float(x), float(y)
    if shutil.which("xdotool"):
        out = subprocess.run(["xdotool", "getmouselocation", "--shell"], capture_output=True, text=True).stdout
        values = dict(line.split("=", 1) for line in out.split() if "=" in line)
        return float(values["X"]), float(values["Y"])
    return None


def banner_windows():
    """The takeover banner windows on screen: a list, or None where they cannot be listed.

    macOS: windows of the server's banner process at the screen saver level.
    Linux: visible X windows named like the banner (needs xdotool)."""
    if IS_MAC:
        rows = []
        for line in screen_probe("windows", "a11y-autopilot").splitlines():
            row = dict(part.split("=", 1) for part in line.split())
            if int(row["layer"]) >= 1000 and row["onscreen"] == "1":
                rows.append(row)
        return rows
    if shutil.which("xdotool"):
        out = subprocess.run(
            ["xdotool", "search", "--onlyvisible", "--name", "^a11y-autopilot takeover banner$"],
            capture_output=True, text=True,
        )
        return out.stdout.split()
    return None


def display_count():
    return int(screen_probe("displays")) if IS_MAC else 1


def same_place(a, b, tolerance=3.0):
    return a is not None and b is not None and abs(a[0] - b[0]) <= tolerance and abs(a[1] - b[1]) <= tolerance


def give_back_front(original):
    """Puts the app that was in front back, so that a failed scenario leaves the desktop as it was."""
    if IS_MAC and original and original != frontmost_app():
        subprocess.run(["open", "-b", original], check=False)
        time.sleep(0.5)


# --------------------------------------------------------------------------- scenarios


def scenario_calculator(client, report):
    subprocess.run(["open", "-g", "-a", "Calculator"], check=True)
    row = find_window(client, lambda r: r["appId"] == "com.apple.calculator")
    window, pid = row["id"], row["pid"]
    try:
        tree = list(parse_tree(observe(client, window)))
        buttons = [(n, r) for _, role, n, r, _ in tree if role == "button" and n]
        # Keypad order is fixed: delete, clear, percent, divide, 7 8 9 multiply,
        # 4 5 6 subtract, 1 2 3 add, sign, 0, dot, equals. Names are localized, so
        # take the operators by position instead of by (Korean) name.
        digits = {n: n for n, _ in buttons if n in list("0123456789")}
        keypad = [n for n, _ in buttons]
        start = keypad.index("7") - 4
        multiply, equals, clear_all = keypad[start + 7], keypad[start + 19], keypad[start + 1]
        # The display is a static text inside a scroll area; one with the recent
        # expression may come before it.
        display = None
        for index, (depth, role, name, _, value) in enumerate(tree):
            if role == "statictext" and value is not None:
                parent = next((t for t in reversed(tree[:index]) if t[0] == depth - 1), None)
                if parent is not None and parent[1] == "scrollarea":
                    display = name
        if display is None:
            raise RuntimeError("cannot find the calculator display in the accessibility tree")
        log(f"  keys: multiply={multiply!r} equals={equals!r} display={display!r}")

        def press(name):
            return {"op": "press", "target": {"role": "button", "name": name}}

        # Start from a clean display whichever state a previous run left behind.
        run_plan(client, window, [{"id": "c", "steps": [press(n)]} for n in ("지우기", clear_all)], settleMs=0)
        items = []
        for i in range(1, 11):
            a, b = i * 137, i + 3
            steps = [press(d) for d in str(a)] + [press(multiply)] + [press(d) for d in str(b)] + [press(equals)]
            items.append(
                {
                    "id": f"{a}x{b}",
                    "steps": steps,
                    "expect": {"target": {"role": "statictext", "name": display}, "equals": f"{a * b:,}"},
                }
            )
        data, seconds, is_error = run_plan(client, window, items, settleMs=1000)
        report("calculator: 10 multiplications, one press per button", items, data, seconds, is_error)
    finally:
        kill(pid)


def scenario_calculator_background(client, report):
    """An unresponsive front app must not prevent input to a checked receiver."""
    running = subprocess.run(["pgrep", "-x", "Calculator"], stdout=subprocess.DEVNULL)
    if running.returncode != 1:
        raise RuntimeError("Calculator is already running; nothing was sent")
    probe = build_screen_probe()
    with Fixture(client) as fx:
        subprocess.run(["open", "-g", "-a", "Calculator"], check=True)
        calc = find_window(client, lambda row: row["appId"] == "com.apple.calculator")
        try:
            bundle = os.path.join(ROOT, "target", "fixtures", "AXCheckboxFixture.app")
            subprocess.run(["open", "-a", bundle], check=True)
            deadline = time.monotonic() + 3
            while int(screen_probe("front-pid")) != fx.pid:
                if time.monotonic() >= deadline:
                    raise RuntimeError("the owned fixture did not become frontmost")
                time.sleep(0.025)
            notes = {"role": "textfield", "name": "Notes"}
            focused, _, error = run_plan(client, fx.window, [
                {"id": "focus", "steps": [{"op": "focus", "target": notes}],
                 "expect": {"target": notes, "state": "focused"}},
            ])
            if error or focused.get("done") != 1:
                raise RuntimeError("the owned foreground fixture did not focus its text field")
            before = fx.state()
            # Start from zero without sending input to the front app.
            tree = list(parse_tree(observe(client, calc["id"])))
            keypad = [name for _, role, name, _, _ in tree if role == "button" and name]
            clear = keypad[keypad.index("7") - 3]
            run_plan(client, calc["id"], [{"id": "clear", "steps": [
                {"op": "press", "target": {"role": "button", "name": clear}},
            ]}])
            pairs = [(i * 137, i + 3) for i in range(1, 11)]
            expected = [f"{left * right:,}" for left, right in pairs]
            text = "".join(f"{left}*{right}\n" for left, right in pairs)
            with subprocess.Popen([probe, "watch-calculator", str(calc["pid"]), *expected],
                                  text=True, stdout=subprocess.PIPE) as watcher:
                try:
                    if watcher.stdout.readline().strip() != "ready":
                        raise RuntimeError("the calculator display was not ready")
                    os.kill(fx.pid, signal.SIGSTOP)
                    try:
                        data, seconds, is_error = run_plan(client, calc["id"], [
                            {"id": "type", "steps": [{"op": "type", "text": text, "background": True}]},
                        ])
                        still_front = int(screen_probe("front-pid")) == fx.pid
                    finally:
                        os.kill(fx.pid, signal.SIGCONT)
                    out, _ = watcher.communicate(timeout=7)
                    observed = out.splitlines()
                finally:
                    if watcher.poll() is None:
                        watcher.kill()
                        watcher.wait()
            unchanged, _, error = run_plan(client, fx.window, [
                {"id": "unchanged", "expect": {"target": notes, "equals": before["notes"]}},
            ])
            front_untouched = still_front and not error and unchanged.get("done") == 1
            ok = not is_error and data.get("done") == 1 and observed == expected and front_untouched
            report.results.append({"name": "calculator-background", "ok": ok, "result": data,
                                   "observed": observed, "expected": expected,
                                   "front_untouched": front_untouched, "client_ms": seconds * 1000})
            log(f"  calculator-background: {len(observed)}/10 results, front untouched={front_untouched}: {data}")
        finally:
            kill(calc["pid"])


def build_macos_fixture():
    bundle = os.path.join(ROOT, "target", "fixtures", "AXCheckboxFixture.app")
    exe_dir = os.path.join(bundle, "Contents", "MacOS")
    exe = os.path.join(exe_dir, "AXCheckboxFixture")
    source = os.path.join(ROOT, "tests", "fixtures", "CheckboxApp.swift")
    os.makedirs(exe_dir, exist_ok=True)
    if not os.path.exists(exe) or os.path.getmtime(exe) < os.path.getmtime(source):
        subprocess.run(["swiftc", "-O", source, "-o", exe], check=True)
    plist = os.path.join(bundle, "Contents", "Info.plist")
    with open(plist, "w", encoding="utf-8") as f:
        f.write(
            f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{FIXTURE_BUNDLE_ID}</string>
<key>CFBundleName</key><string>AXCheckboxFixture</string>
<key>CFBundleExecutable</key><string>AXCheckboxFixture</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>NSPrincipalClass</key><string>NSApplication</string>
<key>LSMinimumSystemVersion</key><string>12.0</string>
</dict></plist>
"""
        )
    return bundle


class Fixture:
    """The checkbox test app, started in the background and stopped on exit."""

    def __init__(self, client, parity=False):
        self.client = client
        self.parity = parity
        base = os.path.join(ROOT, "target")
        os.makedirs(base, exist_ok=True)
        self.state_path = os.path.join(tempfile.mkdtemp(prefix="dax-fixture-", dir=base), "state.json")
        self.proc = None
        self.window = None
        self.pid = None

    def __enter__(self):
        if IS_MAC:
            bundle = build_macos_fixture()
            subprocess.run(["open", "-g", "-n", "-a", bundle, "--args", self.state_path], check=True)
        else:
            script = os.path.join(ROOT, "tests", "fixtures", "gtk_checkboxes.py")
            python = os.environ.get("FIXTURE_PYTHON", "/usr/bin/python3")
            options = ["--parity"] if self.parity else []
            self.proc = subprocess.Popen([python, script, self.state_path, *options],
                                         stderr=subprocess.PIPE, text=True)
        try:
            row = find_window(self.client, lambda r: r["title"] == FIXTURE_TITLE and self.owns(r["pid"]))
        except RuntimeError:
            if self.proc and self.proc.poll() is not None:
                raise RuntimeError(f"fixture exited early: {self.proc.stderr.read()}")
            raise
        self.window = row["id"]
        self.pid = self.proc.pid if self.proc else row["pid"]
        return self

    def owns(self, pid):
        """Another test may show a window with the same title."""
        if self.proc:
            return pid == self.proc.pid
        command = subprocess.run(["ps", "-o", "command=", "-p", str(pid)], capture_output=True, text=True).stdout
        return self.state_path in command

    def state(self):
        with open(self.state_path, encoding="utf-8") as f:
            return json.load(f)

    def wait_state(self, predicate, timeout=5):
        deadline = time.monotonic() + timeout
        state = None
        while time.monotonic() < deadline:
            try:
                state = self.state()
                if predicate(state):
                    return state
            except (OSError, ValueError):
                pass
            time.sleep(0.05)
        return state

    def __exit__(self, *exc):
        if self.pid:
            kill(self.pid)
        if self.proc:
            self.proc.wait(timeout=10)
        shutil.rmtree(os.path.dirname(self.state_path), ignore_errors=True)


def scenario_virtual_tools(client, report):
    """Use only the owned fixture and isolated desktop and clipboard."""
    with Fixture(client) as fx:
        info, _, error = client.call_json("desktop_info")
        assert not error, info
        displays = info["displays"]
        if os.environ.get("XDG_SESSION_TYPE") == "wayland":
            assert len(displays) == 2, displays
        (ref,) = [ref for _, role, name, ref, _ in parse_tree(observe(client, fx.window))
                  if role == "checkbox" and name == "Item 3"]
        details, _, error = client.call_json("desktop_inspect", {"ref": ref})
        assert not error, details
        bounds = details["frame"]
        left = min(d["x"] for d in displays)
        top = min(d["y"] for d in displays)
        right = max(d["x"] + d["width"] for d in displays)
        bottom = max(d["y"] + d["height"] for d in displays)
        shot, _, error = client.call_json("desktop_screenshot", {"display": "all", "image": False})
        assert not error, shot
        point = {
            "x": int((bounds["x"] + bounds["width"] / 2 - left) * shot["width"] / (right - left)),
            "y": int((bounds["y"] + bounds["height"] / 2 - top) * shot["height"] / (bottom - top)),
            "frame": shot["frame"],
        }
        hit, _, error = client.call_json("desktop_find", {"display": "all", "at": point})
        assert not error and hit["window"]["id"] == fx.window and "Item 3" in hit["element"], hit

        original = {"text": "a11y original", "html": "<b>a11y original</b>"}
        result, _, error = client.call_json("desktop_clipboard", {"action": "write", **original})
        assert not error, result
        target = {"name": "Notes", "role": "textfield"}
        pasted = "clipboard paste 한글"
        items = [
            {"id": "virtual-click", "steps": [{"op": "click", "at": point, "takeover": True}]},
            {"id": "paste", "steps": [
                {"op": "window", "titlePattern": r"Checkbox Fixture$"},
                {"op": "paste", "target": target, "format": "text", "content": pasted, "takeover": True},
            ], "expect": {"target": target, "equals": pasted}},
        ]
        data, seconds, error = client.call_json("desktop_run", {"display": "all", "items": items})
        state = fx.wait_state(lambda s: s["notes"] == pasted and 3 in s["checked"])
        clipboard = {}
        for fmt in original:
            result, _, read_error = client.call_json("desktop_clipboard", {"action": "read", "format": fmt})
            assert not read_error, result
            clipboard.update(result)
        report("virtual desktop click and clipboard paste", items, data, seconds, error,
               app_state_ok=state is not None and state["notes"] == pasted and
               3 in state["checked"] and clipboard == original)


def scenario_checkboxes(client, report):
    with Fixture(client) as fx:
        odd = list(range(1, 21, 2))
        items = []
        for i in odd:
            target = {"role": "checkbox", "name": f"Item {i}"}
            items.append(
                {
                    "id": f"Item {i}",
                    "steps": [{"op": "press", "target": target}],
                    "expect": {"target": target, "state": "checked"},
                }
            )
        data, seconds, is_error = run_plan(client, fx.window, items, settleMs=1000)
        state = fx.wait_state(lambda s: s["checked"] == odd)
        app_ok = state is not None and state["checked"] == odd
        report("checkboxes: turn on the 10 odd items of 20", items, data, seconds, is_error, app_state_ok=app_ok)


def scenario_extras(client, report):
    problems = []
    with_screenshot = not report.skip_screenshot

    def check(condition, message):
        if not condition:
            problems.append(message)

    with Fixture(client) as fx:
        window = fx.window
        tree_text = observe(client, window)
        nodes = list(parse_tree(tree_text))
        boxes = [name for _, role, name, *_ in nodes if role == "checkbox" and (name or "").startswith("Item ")]
        check(len(boxes) == 20, "observe lists the 20 item checkboxes")
        password = [n for n in nodes if n[1] == "securetextfield"]
        check(len(password) == 1 and password[0][4] is None, "password field is listed without a value")
        check("hunter2" not in tree_text, "the password never appears in observe output")

        notes = {"role": "textfield", "name": "Notes"}
        secret = {"role": "securetextfield", "name": "Password"}
        items = [
            {"id": "focus", "steps": [{"op": "focus", "target": notes}]},
            {
                "id": "setValue",
                "steps": [{"op": "setValue", "target": notes, "value": "hello"}],
                "expect": {"target": notes, "equals": "hello"},
            },
            {
                "id": "insertText",
                "steps": [{"op": "insertText", "target": notes, "text": " world"}],
                "expect": {"target": notes, "pattern": "^hello.*world$"},
            },
            {"id": "toggle", "steps": [{"op": "press", "target": {"role": "checkbox", "name": "Item 2"}}],
             "expect": {"target": {"role": "checkbox", "name": "Item 2"}, "state": "checked"}},
            {"id": "reset", "steps": [{"op": "press", "target": {"role": "button", "name": "Reset"}}],
             "expect": {"target": {"role": "checkbox", "name": "Item 2"}, "state": "unchecked"}},
            {"id": "unsupported", "steps": [{"op": "perform", "target": notes, "action": "showmenu_nope"}]},
        ]
        data, seconds, is_error = run_plan(client, window, items, settleMs=1000)
        failures = {f["id"]: f for f in data["failures"]}
        check(set(failures) == {"unsupported"}, f"only the unsupported action fails: {data['failures']}")
        check(failures.get("unsupported", {}).get("reason") == "action_unsupported", "unsupported action is reported")
        state = fx.wait_state(lambda s: s["notes"] == "hello world" and s["resetPresses"] == 1)
        check(state is not None and state["notes"] == "hello world", f"app holds the typed text: {state}")
        check(state is not None and state["resetPresses"] == 1, "Reset was pressed once")

        data, _, _ = run_plan(
            client,
            window,
            [
                {"id": "write", "steps": [{"op": "setValue", "target": secret, "value": "x"}]},
                {"id": "insert", "steps": [{"op": "insertText", "target": secret, "text": "x"}]},
                {"id": "read", "expect": {"target": secret, "equals": "hunter2"}},
            ],
            settleMs=0,
        )
        check([f["reason"] for f in data["failures"]] == ["secure_field"] * 3, f"password field refused: {data['failures']}")
        check(fx.state()["passwordLength"] == 7, "the password field was not modified")

        # An observe diff reports only what changed.
        observe(client, window, diff=True)
        run_plan(client, window, [{"id": "t", "steps": [{"op": "press", "target": {"role": "checkbox", "name": "Item 4"}}]}])
        diff = observe(client, window, diff=True)
        check("Item 4" in diff and "(checked)" in diff and "Item 5" not in diff, f"diff shows only Item 4: {diff[:300]}")

        # A stale ref is refused without touching the app.
        refs = {n: r for _, role, n, r, _ in parse_tree(observe(client, window)) if role == "checkbox"}
        before = fx.state()["checked"]
        data, _, _ = run_plan(client, window, [{"id": "ghost", "steps": [{"op": "press", "target": {"ref": "e99999"}}]}])
        check(data["failures"] and data["failures"][0]["reason"] == "unknown_ref", "unknown ref is refused")
        check(fx.state()["checked"] == before, "a refused step changes nothing")
        check(refs.get("Item 1") is not None, "checkbox refs are listed")

        if with_screenshot:
            shot, _ = client.call("desktop_screenshot", {"window": window}, timeout=60)
            images = [c for c in shot["content"] if c["type"] == "image"]
            if images:
                check(base64.b64decode(images[0]["data"])[:4] == b"\x89PNG", "screenshot is a PNG")
            else:
                # Linux: the portal may refuse a non-interactive request. That must be
                # reported as an error that names the portal, not as a hang or a crash.
                text = " ".join(c.get("text", "") for c in shot["content"])
                check(not IS_MAC and shot.get("isError") and "portal" in text, f"screenshot failed unexpectedly: {text}")
                log(f"  screenshot refused (documented behaviour on Linux): {text}")

    ok = not problems
    log(f"[{'PASS' if ok else 'FAIL'}] extras: setValue, insertText, focus, secure field, diff" + (", screenshot" if with_screenshot else ""))
    for p in problems:
        log(f"    - {p}")
    report.results.append({"name": "extras", "ok": ok, "problems": problems})


def scenario_mac_parity(client, report):
    problems = []

    def check(condition, message):
        if not condition:
            problems.append(message)

    def target(name):
        return {"name": name}

    def step(op, name, **params):
        return {"op": op, "target": target(name), **params}

    with Fixture(client) as fx:
        window = fx.window
        before = list(parse_tree(observe(client, window)))
        rebuilt = next(ref for _, _, name, ref, _ in before if name == "Rebuilt Button")
        names = {name for _, role, name, _, _ in before if role == "button" and name}
        check({"close", "minimize"} <= names, f"title bar buttons have names: {sorted(names)}")
        long_text = "한🍎é" * 140 + " end"
        items = [
            {"id": "popup", "steps": [step("setValue", "Fixture Choice", value="Choice Two")]},
            {"id": "popup-no-match", "steps": [step("setValue", "Fixture Choice", value="Not an option")]},
            {"id": "slider", "steps": [step("setValue", "Fixture Slider", value="7.5")]},
            {"id": "slider-bound", "steps": [step("setValue", "Fixture Slider", value="19")]},
            {"id": "stepper-read-only", "steps": [step("setValue", "Fixture Stepper", value="6")]},
            {"id": "stepper-increment", "steps": [step("perform", "Fixture Stepper", action="AXIncrement")]},
            {"id": "date", "steps": [step("setValue", "Fixture Date", value="2025-01-05T10:30:00+09:00")]},
            {"id": "long", "steps": [step("setValue", "Notes", value=long_text)]},
            {"id": "disabled", "steps": [step("press", "Disabled Control")]},
            {"id": "covered", "steps": [step("press", "Covered Control")]},
            {"id": "rebuild", "steps": [
                step("press", "Rebuild Control"),
                {"op": "press", "target": {"ref": rebuilt}},
            ]},
        ]
        data, seconds, is_error = run_plan(client, window, items, settleMs=300)
        failures = {f["id"]: f for f in data.get("failures", [])}
        log(f"  parity operations: {data.get('done')}/{len(items)}, {seconds:.3f}s, {failures}")
        check(not is_error, f"plan did not finish: {data}")
        for name in ("popup", "slider", "stepper-increment", "date", "long"):
            check(name not in failures, f"{name}: {failures.get(name)}")
        check("Choice One" in failures.get("popup-no-match", {}).get("detail", ""), "popup failure lists choices")
        check("range bound 10" in failures.get("slider-bound", {}).get("detail", ""), "out-of-range slider reports range")
        check(failures.get("disabled", {}).get("reason") == "disabled", "disabled control not pressed")
        check("covers this control" in failures.get("covered", {}).get("detail", ""), "a control covered by a sibling was not pressed")
        check(failures.get("rebuild", {}).get("reason") == "stale_ref", "stale references do not press a replacement")
        check("only currently observed" in failures.get("rebuild", {}).get("detail", ""), "refusal provides a new ref")
        check("AXIncrement or AXDecrement" in failures.get("stepper-read-only", {}).get("detail", ""), "stepper reports its advertised alternatives")
        state = fx.wait_state(lambda s: s["notes"] == long_text)
        check(state["popup"] == "Choice Two" and state["stepper"] == 5, f"fixture popup/stepper state: {state['popup']}, {state['stepper']}")
        check(state["date"] == 1736040600, f"fixture date held {state['date']}")
        check(state["resetPresses"] == 0, "refused presses did not call the app's action")
        notes = next(ref for _, _, name, ref, _ in before if name == "Notes")
        item, _, failed = client.call_json("desktop_inspect", {"ref": notes})
        check(not failed and item.get("value") == long_text, "desktop_inspect returned the entire UTF-8 text")
        menu, _, failed = client.call_json("desktop_menu", {"window": window, "path": ["Fixture"]})
        check(not failed and any(item.get("shortcut") == "⌘Y" and item["enabled"] for item in menu.get("items", [])),
              f"validated menu with shortcut: {menu}")
        swift_controls = [(role, name, ref, value) for _, role, name, ref, value in before
                          if role == "popupbutton" and name == "Swift Choice"]
        if swift_controls:
            _, _, ref, _ = swift_controls[0]
            swift, _, _ = run_plan(client, window, [{"id": "swift", "steps": [
                {"op": "setValue", "target": {"ref": ref}, "value": "Swift Two"},
            ]}])
            check(swift.get("done") == 1, f"SwiftUI picker {swift_controls}: {swift}")
        else:
            check(False, "SwiftUI picker did not expose an accessibility control")

        sheet, _, _ = run_plan(client, window, [
            {"id": "open-sheet", "steps": [step("press", "Open Sheet")],
             "expect": {"target": target("Sheet Field"), "state": "exists"}},
            {"id": "blocked", "steps": [step("press", "Reset")]},
            {"id": "sheet-type", "steps": [{"op": "type", "text": "panel text", "background": True}],
             "expect": {"target": target("Sheet Field"), "equals": "panel text"}},
            {"id": "close-sheet", "steps": [step("press", "Close Sheet")]},
        ], settleMs=800)
        log(f"  sheet actions: {sheet}")
        check(any(f["id"] == "blocked" and "sheet" in f.get("detail", "") for f in sheet.get("failures", [])),
              "sheet blocks presses on its parent")
        check(not any(f["id"] == "sheet-type" for f in sheet.get("failures", [])), "typing reaches the sheet field")
        if not report.skip_screenshot:
            row = find_window(client, lambda r: r["id"] == window)
            shot, _ = client.call("desktop_screenshot", {"window": window})
            status = next(c["text"] for c in shot["content"] if c["type"] == "text")
            frame, width, height = re.search(r"frame (f\d+) · (\d+)x(\d+) px", status).groups()

            def point(name, dx, dy):
                ref = next(r for _, _, n, r, _ in before if n == name)
                item, _, failed = client.call_json("desktop_inspect", {"ref": ref})
                if failed:
                    raise RuntimeError(f"missing {name} frame: {item}")
                bounds = item["frame"]
                x = bounds["x"] + dx(bounds["width"])
                y = bounds["y"] + dy(bounds["height"])
                return {"frame": frame, "x": (x - row["x"]) * int(width) / row["width"],
                        "y": (y - row["y"]) * int(height) / row["height"]}

            editor_start = point("Fixture Editor", lambda _: 8, lambda _: 10)
            editor_end = point("Fixture Editor", lambda _: 60, lambda _: 10)
            slider_start = point("Fixture Slider", lambda w: w - 10, lambda h: h / 2)
            slider_end = point("Fixture Slider", lambda w: w / 2, lambda h: h / 2)
            drags, _, _ = run_plan(client, window, [
                {"id": "editor-drag", "steps": [{"op": "drag", "path": [editor_start, editor_end], "background": True}]},
                {"id": "slider-drag", "steps": [{"op": "drag", "path": [slider_start, slider_end], "background": True}]},
            ])
            log(f"  background drags: {drags}")
            check(drags.get("done") == 2, "native text and slider drags are delivered")
            state = fx.wait_state(lambda s: s["selectionLength"] > 0 and s["slider"] < 10)
            check(state["selectionLength"] > 0 and state["slider"] < 10,
                  f"fixture observes range selection and slider change: {state['selectionLength']}, {state['slider']}")
        minimize, _, _ = run_plan(client, window, [
            {"id": "minimize", "steps": [step("press", "Minimize Fixture")]},
        ])
        check(minimize.get("done") == 1, f"minimize action delivered: {minimize}")
        minimized = observe(client, window)
        menu, _, menu_failed = client.call_json("desktop_menu", {"window": window})
        check("(minimized)" in minimized and "Notes" in minimized, "the same minimized window stays readable")
        check(menu_failed and "minimized" in menu.get("message", ""), f"minimized menu is not operated: {menu}")


    log(f"[{'PASS' if not problems else 'FAIL'}] mac-parity")
    for problem in problems:
        log(f"  - {problem}")
    report.results.append({"name": "mac-parity", "ok": not problems, "problems": problems})


def scenario_mac_release(client, report):
    problems = []
    name = {"role": "slider", "name": "Release Test Pad"}
    mouse_repeats = int(os.environ.get("A11Y_MAC_RELEASE_REPEATS", "1"))
    if not 1 <= mouse_repeats <= 20:
        raise ValueError("A11Y_MAC_RELEASE_REPEATS must be between 1 and 20")
    build_screen_probe()
    cases = [
        ("mouse", {"op": "click", "target": name, "background": True, "holdMs": 5000}, "click", "mouse-up 0", mouse_repeats),
        ("key", {"op": "key", "key": "space", "background": True, "holdMs": 5000}, "key-down", "key-up 49", 1),
    ]
    for device, step, down, released, repeats in cases:
        passes = 0
        with Fixture(client) as fx:
            for iteration in range(1, repeats + 1):
                case = f"{device} {iteration}/{repeats}"
                if device == "mouse" and screen_probe("left-button").strip() != "0 0":
                    problems.append(f"{case}: button already down; stopping before sending input")
                    break
                child = McpClient(binary=client.proc.args[0], stderr=sys.stderr)
                try:
                    child.initialize()
                    rows, _, failed = child.call_json("desktop_windows", {
                        "app": FIXTURE_BUNDLE_ID, "title": FIXTURE_TITLE,
                    })
                    row = next((r for r in rows.get("windows", []) if r["pid"] == fx.pid), None)
                    if failed or row is None:
                        problems.append(f"{case}: the exact release fixture window is unavailable: {rows}")
                        continue
                    window = row["id"]
                    if device == "key":
                        data, _, failed = run_plan(child, window, [{"id": "focus", "steps": [
                            {"op": "click", "target": name, "background": True},
                        ]}])
                        if failed or data.get("done") != 1:
                            problems.append(f"{case}: could not focus the release pad: {data}")
                            continue
                    before = fx.wait_state(lambda _: True)
                    request = child.send_request("tools/call", {"name": "desktop_run", "arguments": {
                        "window": window, "items": [{"id": device, "steps": [step]}],
                    }})
                    held = lambda s: s["releasePadDowns"] > before["releasePadDowns"] and s["event"].startswith(down)
                    state = fx.wait_state(held, timeout=3)
                    if not state or not held(state):
                        try:
                            response = child.wait_response(request, timeout=3)
                        except McpError as error:
                            response = str(error)
                        problems.append(f"{case}: no held input before SIGKILL: fixture={state}, response={response}")
                        continue
                    quartz_held = state["releasePadButtons"]
                    child.proc.kill()
                    child.proc.wait(timeout=5)
                    started = time.monotonic()
                    observed = lambda s: s["releasePadUps"] > before["releasePadUps"] and s["release"] == released
                    state = fx.wait_state(observed, timeout=3)
                    elapsed = 1000 * (time.monotonic() - started)
                    if device == "mouse":
                        quartz_after = list(map(int, screen_probe("left-button").split()))
                        local_up = state and state["localMouseUps"] > before["localMouseUps"]
                        log(f"  {case}: CG combined/HID {quartz_held} -> {quartz_after}; AppKit monitor up: {bool(local_up)}")
                        if any(quartz_held) or any(quartz_after):
                            problems.append(f"{case}: physical or combined button state changed unexpectedly")
                            break
                    if state and observed(state):
                        passes += 1
                        log(f"  {case}: fixture observed {released} {elapsed:.0f} ms after the server died")
                    else:
                        problems.append(f"{case}: fixture did not see {released} after server death: {state}")
                finally:
                    child.close()
        log(f"  {device}: {passes}/{repeats} observed releases")
    for problem in problems:
        log(f"  - {problem}")
    report.results.append({"name": "mac-release", "ok": not problems, "problems": problems})


def scenario_gesture(client, report):
    """Read the app's actual mouse events, not only the server's submission receipt."""
    wayland = os.environ.get("XDG_SESSION_TYPE") == "wayland"

    def call(server, action, **args):
        response, _ = server.call("desktop_gesture", {"action": action, **args})
        result = response["structuredContent"]
        if response.get("isError"):
            raise RuntimeError(f"{action} failed: {result}")
        return result, response["content"]

    def observed(fx, predicate, description):
        state = fx.wait_state(predicate, timeout=3)
        if not state or not predicate(state):
            raise RuntimeError(f"{description}: {state}")
        return state

    def start(server, window, target):
        reply, _ = call(server, "start", window=window, steps=[{"op": "down", "target": target}])
        return reply["gesture"]

    with Fixture(client, parity=True) as fx:
        target = {"name": "Release Test Pad" if IS_MAC else "Input Surface"}
        gesture = start(client, fx.window, target)
        try:
            before = observed(
                fx,
                lambda s: s["releasePadDowns"] > 0 and s["releasePadUps"] == 0 if IS_MAC else
                          any(event["kind"] == "press" for event in s["inputEvents"]),
                "the fixture did not receive the first press",
            )
            reply, images = call(client, "advance", gesture=gesture, screenshot=True, steps=[
                {"op": "move", "dx": 30, "dy": 3, "durationMs": 100},
            ])
            if not reply.get("frame") or not any(item["type"] == "image" for item in images):
                raise RuntimeError("advance did not return an image frame")
            if IS_MAC:
                observed(fx, lambda s: s["event"].startswith("drag") and s["releasePadUps"] == 0,
                         "the fixture did not receive a drag while held")
            else:
                press = before["inputEvents"][-1]
                during = observed(fx, lambda s: (last := s["inputEvents"][-1])["kind"] == "drag"
                                  and last["x"] >= press["x"] + 28
                                  and not any(e["kind"] == "release" for e in s["inputEvents"]),
                                  "the fixture did not receive a drag while held")
                first_leg = during["inputEvents"][-1]
                call(client, "advance", gesture=gesture, steps=[
                    {"op": "move", "dx": -12, "dy": 15, "durationMs": 100},
                ])
                observed(fx, lambda s: (last := s["inputEvents"][-1])["kind"] == "drag"
                         and last["x"] < first_leg["x"] - 5 and last["y"] > first_leg["y"] + 8,
                         "the held pointer did not change direction after capture")
        finally:
            call(client, "finish", gesture=gesture)
        observed(fx, lambda s: s["releasePadUps"] > before["releasePadUps"] if IS_MAC else
                 s["inputEvents"][-1]["kind"] == "release", "the first gesture did not release")

        if not IS_MAC:
            begin_count = len(fx.state()["inputEvents"])
            down = {"op": "down", "target": target}
            reply, _ = client.call("desktop_run", {"window": fx.window, "items": [{"steps": [
                {"op": "gesture", "takeover": True, "steps": [
                    {"op": "keyDown", "key": "shift"},
                    down, {"op": "up"}, {"op": "wait", "ms": 80},
                    down, {"op": "screenshot", "as": "with-shift"}, {"op": "up"},
                    {"op": "keyUp", "key": "shift"},
                ]},
            ]}]})
            result = reply["structuredContent"]
            if reply.get("isError") or result["done"] != 1 or not any(
                    part["type"] == "image" for part in reply["content"]):
                raise RuntimeError(f"inline gesture did not return its held capture: {result}")
            shifted = observed(fx, lambda s: len([
                e for e in s["inputEvents"][begin_count:] if e["kind"] == "press" and e["count"] == 1
            ]) >= 2 and s["inputEvents"][-1]["kind"] == "release", "two clicks did not arrive")
            assert all(e["modifiers"] & 1 for e in shifted["inputEvents"][begin_count:]
                       if e["kind"] in ("press", "release")), shifted

            begin_count = len(shifted["inputEvents"])
            idle, _ = call(client, "start", window=fx.window, idleMs=350, steps=[down])
            observed(fx, lambda s: len(s["inputEvents"]) >= begin_count + 2
                     and s["inputEvents"][begin_count]["kind"] == "press"
                     and s["inputEvents"][-1]["kind"] == "release", "idle timeout did not release")
            ended, _, failed = client.call_json("desktop_gesture", {"action": "finish", "gesture": idle["gesture"]})
            assert failed and ended["reason"] == "idle_timeout", ended

            if wayland:
                check_wayland_control(client, fx, target, call)

            child = McpClient(binary=client.proc.args[0], stderr=sys.stderr)
            try:
                child.initialize()
                row = find_window(child, lambda r: r["pid"] == fx.pid and r["title"] == FIXTURE_TITLE)
                call(child, "start", window=row["id"], steps=[{"op": "keyDown", "key": "shift"}, down])
                pressed = observed(fx, lambda s: s["inputEvents"][-1]["kind"] == "press"
                                   and s["inputEvents"][-1]["modifiers"] & 1,
                                   "no Shift-modified button was held before SIGKILL")
                child.proc.kill()
                child.proc.wait(timeout=5)
                released = observed(fx, lambda s: len(s["inputEvents"]) > len(pressed["inputEvents"])
                                    and s["inputEvents"][-1]["kind"] == "release",
                                    "the crash guard did not release the pressed button")
                resumed, _, failed = client.call_json("desktop_run", {"window": fx.window, "items": [
                    {"steps": [{"op": "click", "target": target, "takeover": True}]}
                ]})
                assert not failed and resumed["done"] == 1, resumed
                observed(fx, lambda s: any(e["kind"] == "press" and not e["modifiers"] & 1
                                          for e in s["inputEvents"][len(released["inputEvents"]):]),
                         "the crash guard did not release Shift")
            finally:
                child.close()

    report.results.append({"name": "gesture", "ok": True})
    log("[PASS] gesture: held movement, captured frame and release observed by the fixture")


def scenario_read_input_guard(client, report):
    target = {"name": "Input Surface"}
    with Fixture(client, parity=True) as fx:
        def call(tool, args):
            result, _, error = client.call_json(tool, args)
            assert not error, result
            return result

        def run(steps):
            result = call("desktop_run", {"window": fx.window, "items": [{"steps": steps}]})
            assert result["done"] == 1 and not result.get("stopped"), result

        row = find_window(client, lambda w: w["id"] == fx.window)
        ref = next(r for _, _, name, r, _ in parse_tree(observe(client, fx.window))
                   if name == target["name"])
        pad = call("desktop_inspect", {"ref": ref})["frame"]
        shot, _ = client.call("desktop_screenshot", {"window": fx.window})
        status = next(item["text"] for item in shot["content"] if item["type"] == "text")
        frame, width, height = re.search(r"frame (f\d+) · (\d+)x(\d+) px", status).groups()
        drag_to = {
            "frame": frame,
            "x": (pad["x"] + pad["width"] / 2 + 24 - row["x"]) * int(width) / row["width"],
            "y": (pad["y"] + pad["height"] / 2 - row["y"]) * int(height) / row["height"],
        }
        # Keep the delivering watcher alive before starting the read; it must
        # still own the XTEST stream or the Wayland seat after the read starts.
        held = call("desktop_gesture", {"action": "start", "window": fx.window,
                                        "steps": [{"op": "down", "target": target}]})
        read = client.send_request("tools/call", {"name": "desktop_run", "arguments": {
            "window": fx.window, "items": [{"steps": [
                *({"op": "wait", "ms": 500} for _ in range(6)),
                {"op": "read", "target": {"name": "Notes"}, "as": "notes"},
            ]}],
        }})
        try:
            call("desktop_gesture", {"action": "advance", "gesture": held["gesture"], "steps": [
                {"op": "wait", "ms": 120}, {"op": "move", "dx": 24, "dy": 5, "durationMs": 80},
            ]})
        finally:
            call("desktop_gesture", {"action": "finish", "gesture": held["gesture"]})
        run([{"op": "click", "target": target, "takeover": True}])
        run([{"op": "drag", "from": target, "to": drag_to,
              "durationMs": 150, "takeover": True}])
        assert read not in client._pending, "the read ended before the input plans"
        response = client.wait_response(read)["result"]
        reads = response["structuredContent"]
        assert not response.get("isError") and reads["done"] == 1 and "notes" in reads["reads"], reads
        assert not reads.get("stopped"), reads

        def all_arrived(state):
            events = state["inputEvents"]
            return (sum(e["kind"] == "release" for e in events) == 3
                    and sum(events[i - 1]["kind"] == "drag" for i in range(1, len(events))
                            if events[i]["kind"] == "release") >= 2)

        delivered = fx.wait_state(all_arrived, timeout=3)
        assert delivered and all_arrived(delivered), delivered
    report.results.append({"name": "read-input-guard", "ok": True})
    log("[PASS] read-input-guard: concurrent reads, held gestures, clicks and drags completed")


def check_wayland_control(client, fx, target, gesture_call):
    from pathlib import Path
    from verify_wayland_input import VirtualPointer

    old_count = len(fx.state()["inputEvents"])
    acquire, _, error = client.call_json("desktop_control", {"action": "acquire", "reason": "fixture"})
    assert not error and acquire["active"] and any("any user input" in w for w in acquire["warnings"]), acquire
    pointer = VirtualPointer(Path(os.environ["XDG_RUNTIME_DIR"]), bool(os.environ.get("UMBRIEL_SOCKET")))
    try:
        gesture, _ = gesture_call(client, "start", window=fx.window, steps=[{"op": "down", "target": target}])
        gesture_call(client, "advance", gesture=gesture["gesture"], steps=[{"op": "move", "dx": 12, "dy": 4}])
        active, _, error = client.call_json("desktop_control", {"action": "state"})
        assert not error and active["active"], active
        # An independent client moves the private seat while the gesture is held.
        pointer.move(37, 62)
        wait_for_wayland_control_end(client)
        reply, _, error = client.call_json("desktop_gesture", {"action": "finish", "gesture": gesture["gesture"]})
        assert error and reply["reason"] == "user_abort", reply
        released = fx.wait_state(lambda s: any(e["kind"] == "release" for e in s["inputEvents"][old_count:]), timeout=3)
        assert released and any(e["kind"] == "release" for e in released["inputEvents"][old_count:]), released
        acquired, _, error = client.call_json("desktop_control", {"action": "acquire"})
        assert not error and acquired["active"], acquired
        # No pointer motion: the idle notification must catch the incoming key.
        pointer.key(42)  # KEY_LEFTSHIFT
        wait_for_wayland_control_end(client)
    finally:
        pointer.close()
        client.call_json("desktop_control", {"action": "release"})


def wait_for_wayland_control_end(client):
    end = time.monotonic() + 3
    while time.monotonic() < end:
        active, _, error = client.call_json("desktop_control", {"action": "state"})
        if not error and not active["active"]:
            return
        time.sleep(0.025)
    raise AssertionError(f"Wayland control remained active: {active}")


def build_post_key():
    exe = os.path.join(ROOT, "target", "fixtures", "post_key")
    source = os.path.join(ROOT, "tests", "fixtures", "post_key.swift")
    os.makedirs(os.path.dirname(exe), exist_ok=True)
    if not os.path.exists(exe) or os.path.getmtime(exe) < os.path.getmtime(source):
        subprocess.run(["swiftc", "-O", source, "-o", exe], check=True)
    return exe


def scenario_guard(client, report):
    """User input guard, end to end (macOS)."""
    if not IS_MAC:
        raise RuntimeError("the guard scenario needs macOS")
    problems = []

    def check(condition, message):
        if not condition:
            problems.append(message)

    post_key = build_post_key()
    original_front = frontmost_app()
    long_plan = lambda window: {  # noqa: E731
        "window": window,
        "items": [{"id": "long", "steps": [{"op": "wait", "ms": 8000}]}],
    }

    def start_run(window):
        return client.send_request("tools/call", {"name": "desktop_run", "arguments": long_plan(window)})

    def finish_run(request_id, timeout):
        response = client.wait_response(request_id, timeout)
        result = response["result"]
        text = next(c["text"] for c in result["content"] if c["type"] == "text")
        return json.loads(text), result.get("isError", False)

    def still_running(request_id, seconds):
        """True if no response arrives within `seconds`."""
        try:
            client.wait_response(request_id, seconds)
            return False
        except Exception:  # noqa: BLE001 - a timeout is the expected outcome
            return True

    def activate(target):
        subprocess.run(["open", "-a", target], check=True)
        time.sleep(0.8)

    subprocess.run(["open", "-g", "-a", "Calculator"], check=True)
    calc = find_window(client, lambda r: r["appId"] == "com.apple.calculator")
    try:
        with Fixture(client) as fx:
            bundle = os.path.join(ROOT, "target", "fixtures", "AXCheckboxFixture.app")

            # 1. A key press in another app (Calculator is in front) must not stop the run.
            request = start_run(fx.window)
            time.sleep(0.4)
            activate("Calculator")
            subprocess.run([post_key, KEY_Z], check=True)  # Calculator ignores the letter z
            check(still_running(request, 1.2), "a key press in another app stopped the run")

            # 2. A key press in the target app stops it.
            activate(bundle)
            started = time.monotonic()
            subprocess.run([post_key, KEY_Z], check=True)  # the test app beeps and ignores it
            data, is_error = finish_run(request, 5)
            check(data.get("stopped", {}).get("reason") == "user_intervened", f"expected user_intervened: {data}")
            check(is_error, "a stopped run is flagged as an error result")
            check(time.monotonic() - started < 2, "the run stopped promptly")

            # 3. Esc twice stops a run whichever app is in front (Calculator is the one in front).
            request = start_run(fx.window)
            time.sleep(0.4)
            activate("Calculator")
            subprocess.run([post_key, "53", "2", "120"], check=True)
            data, _ = finish_run(request, 5)
            check(data.get("stopped", {}).get("reason") == "user_abort", f"expected user_abort: {data}")

            # 4. After all of that a normal run still works (the tap is released and re-armed).
            item = {"id": "one", "steps": [{"op": "press", "target": {"role": "checkbox", "name": "Item 1"}}]}
            data, _, _ = run_plan(client, fx.window, [item])
            check(data["done"] == 1 and not data["failures"], f"normal run after the guard tests: {data}")
    finally:
        kill(calc["pid"])
        if original_front and original_front != frontmost_app():
            subprocess.run(["open", "-b", original_front], check=False)
            time.sleep(0.5)

    ok = not problems
    log(f"[{'PASS' if ok else 'FAIL'}] guard: other-app input ignored, target-app input and double Esc stop the run")
    for p in problems:
        log(f"    - {p}")
    report.results.append({"name": "guard", "ok": ok, "problems": problems})


def verify_banner_shutdown(binary, fixture_pid, check):
    for forced in (False, True):
        label = "SIGKILL" if forced else "normal shutdown"
        client = McpClient(binary=binary, stderr=sys.stderr)
        try:
            client.initialize()
            window = find_window(client, lambda row: row["pid"] == fixture_pid)["id"]
            data, _, failed = run_plan(client, window, [
                {"id": "warm", "steps": [{"op": "wait", "ms": 1}]},
            ])
            check(not failed and data["done"] == 1, f"{label}: the prewarming plan completed: {data}")
            workers = banner_children(client.proc.pid)
            check(bool(workers), f"{label}: the server started a banner worker")
            check(not banner_windows(), f"{label}: the idle worker did not show a banner")
            if forced:
                client.proc.kill()
        finally:
            client.close()
        expected = -signal.SIGKILL if forced else 0
        check(client.proc.returncode == expected, f"{label}: server exit code {client.proc.returncode}")
        deadline = time.monotonic() + 3
        remaining = running_processes(workers)
        while remaining and time.monotonic() < deadline:
            time.sleep(0.05)
            remaining = running_processes(remaining)
        check(not remaining, f"{label}: banner workers still running: {remaining}")


def scenario_takeover(client, report):
    """Takeover: click, key and type, the banner, and everything given back afterwards."""
    problems = []

    def check(condition, message):
        if not condition:
            problems.append(message)

    original_front = frontmost_app()
    displays = display_count()
    notes = {"role": "textfield", "name": "Notes"}
    secret = {"role": "securetextfield", "name": "Password"}
    box3 = {"role": "checkbox", "name": "Item 3"}
    try:
        with Fixture(client) as fx:
            window = fx.window
            password_before = fx.wait_state(lambda _: True)["passwordLength"]

            # 1. A synthetic step without "takeover": true is an invalid plan; nothing runs, not even the other step.
            data, _, is_error = client.call_json(
                "desktop_run",
                {
                    "window": window,
                    "items": [
                        {"id": "ok", "steps": [{"op": "press", "target": {"role": "checkbox", "name": "Item 1"}}]},
                        {"id": "no-flag", "steps": [{"op": "click", "target": box3}]},
                    ],
                },
            )
            check(is_error and data.get("error") == "invalid_arguments", f"click without takeover is refused: {data}")
            check("takeover" in data.get("message", ""), f"the refusal names takeover: {data}")
            check(fx.state()["checked"] == [], "nothing ran when the plan was refused")

            # 2. click, type and keys in one plan. The banner is sampled while it runs.
            # The test app has no Edit menu, so editing is done with the text field's own
            # key bindings: ctrl+a / ctrl+e move to the start / end of the line on macOS;
            # GTK selects all with ctrl+a, so there the text is replaced.
            if IS_MAC:
                edit_steps = [
                    {"op": "key", "key": "ctrl+a", "takeover": True},
                    {"op": "type", "text": "x", "takeover": True},
                    {"op": "key", "key": "ctrl+e", "takeover": True},
                    {"op": "type", "text": "y", "takeover": True},
                    {"op": "key", "key": "backspace", "takeover": True},
                ]
                edited = "xhello 한글 abc"
            else:
                edit_steps = [
                    {"op": "key", "key": "ctrl+a", "takeover": True},
                    {"op": "type", "text": "x", "takeover": True},
                    {"op": "key", "key": "end", "takeover": True},
                    {"op": "type", "text": "y", "takeover": True},
                    {"op": "key", "key": "backspace", "takeover": True},
                ]
                edited = "x"
            items = [
                {
                    "id": "click-box",
                    "steps": [{"op": "click", "target": box3, "takeover": True}],
                    "expect": {"target": box3, "state": "checked"},
                },
                {
                    "id": "double-escape",
                    "steps": [
                        # A synthetic double Esc must not be taken for the user's abort.
                        {"op": "key", "key": "escape", "takeover": True},
                        {"op": "key", "key": "escape", "takeover": True},
                        {"op": "wait", "ms": 1200},
                    ],
                },
                {
                    "id": "type",
                    "steps": [
                        {"op": "click", "target": notes, "takeover": True},
                        {"op": "type", "text": "hello 한글 abc", "takeover": True},
                    ],
                    "expect": {"target": notes, "equals": "hello 한글 abc"},
                },
                {
                    "id": "keys",
                    "steps": edit_steps,
                    "expect": {"target": notes, "equals": edited},
                },
            ]
            front_before = frontmost_app()
            cursor_before = cursor_position()
            seen = []
            stop = threading.Event()

            def sample():
                while not stop.is_set():
                    windows = banner_windows()
                    if windows is not None:
                        seen.append(len(windows))
                    time.sleep(0.15)

            sampler = threading.Thread(target=sample, daemon=True)
            sampler.start()
            try:
                data, seconds, is_error = run_plan(client, window, items, settleMs=1500)
            finally:
                stop.set()
                sampler.join()
            check(data["done"] == len(items) and not data["failures"], f"the plan passes: {data}")
            check("stopped" not in data, f"synthetic input did not stop the run (it is not the user's): {data.get('stopped')}")
            check(not is_error, "the run is not flagged as an error")
            check(not data.get("warnings"), f"the user input guard is active: {data.get('warnings')}")
            if seen:
                check(max(seen) >= displays, f"a banner is shown on every screen while the run lasts (saw at most {max(seen)} of {displays})")
            else:
                log("  banner windows cannot be listed on this system; the on-screen check is skipped")
            state = fx.wait_state(lambda s: 3 in s["checked"] and s["notes"] == edited)
            check(state is not None and 3 in state["checked"], f"the click reached the test app: {state}")
            check(state is not None and state["notes"] == edited, f"the typed text and the keys reached the test app: {state}")
            log(f"  takeover plan: {data['done']}/{len(items)} items, server {data['ms']} ms, banner windows seen: {sorted(set(seen))}")

            # 3. Afterwards: no banner, the app in front and the pointer are back.
            time.sleep(0.4)
            check(not banner_windows(), "no banner window is left")
            if IS_MAC:
                check(frontmost_app() == front_before, f"the app that was in front is back: {frontmost_app()} != {front_before}")
            if cursor_before is not None:
                check(same_place(cursor_position(), cursor_before), f"the pointer is back: {cursor_position()} != {cursor_before}")

            # 4. A password field is refused for keys and text (a click on it is allowed).
            data, _, _ = run_plan(
                client,
                window,
                [
                    {"id": "pw-click", "steps": [{"op": "click", "target": secret, "takeover": True}]},
                    {"id": "pw-type", "steps": [{"op": "type", "text": "zzz", "takeover": True}]},
                    {"id": "pw-key", "steps": [{"op": "key", "key": "a", "takeover": True}]},
                ],
                settleMs=0,
            )
            reasons = {f["id"]: f["reason"] for f in data["failures"]}
            log(f"  password field: refused with {reasons}")
            refusals = ("secure_field", "secure_input")  # macOS reports secure input as soon as the field has focus
            check(reasons.get("pw-type") in refusals, f"typing into a password field is refused: {data}")
            check(reasons.get("pw-key") in refusals, f"a key in a password field is refused: {data}")
            check("pw-click" not in reasons, f"a click on the password field is allowed: {data}")
            password_after = fx.state()["passwordLength"]
            check(password_after == password_before,
                  f"the password field was not modified: {password_before} -> {password_after} characters")
            time.sleep(0.4)
            check(not banner_windows(), "no banner window is left after the refusals")
            verify_banner_shutdown(client.proc.args[0], fx.pid, check)
    finally:
        give_back_front(original_front)

    ok = not problems
    log(f"[{'PASS' if ok else 'FAIL'}] takeover: click, key and type, banner, app in front and pointer given back, password field refused")
    for p in problems:
        log(f"    - {p}")
    report.results.append({"name": "takeover", "ok": ok, "problems": problems})


def scenario_mac_occlusion(client, report):
    """Floating windows block input only when they actually receive it."""
    import plistlib

    with Fixture(client) as fx:
        ref = next(r for _, _, n, r, _ in parse_tree(observe(client, fx.window)) if n == "Item 1")
        info, _, is_error = client.call_json("desktop_inspect", {"ref": ref})
        if is_error:
            raise RuntimeError(f"cannot read the target's frame: {info}")
        rect = info["frame"]
        x, y = rect["x"] + rect["width"] / 2, rect["y"] + rect["height"] / 2
        bundle = os.path.join(os.path.dirname(fx.state_path), "AXOccluder.app", "Contents")
        exe = os.path.join(bundle, "MacOS", "AXOccluder")
        os.makedirs(os.path.dirname(exe))
        shutil.copy2(os.path.join(build_macos_fixture(), "Contents", "MacOS", "AXCheckboxFixture"), exe)
        with open(os.path.join(bundle, "Info.plist"), "wb") as f:
            plistlib.dump({"CFBundleIdentifier": "dev.a11y-autopilot.occluder",
                           "CFBundleName": "AXOccluder", "CFBundleExecutable": "AXOccluder",
                           "CFBundlePackageType": "APPL"}, f)
        events = os.path.join(os.path.dirname(fx.state_path), "occluder-events")
        cursor = cursor_position()
        front = frontmost_app()
        first = {"role": "checkbox", "name": "Item 1"}
        second = {"role": "checkbox", "name": "Item 2"}
        click = {"op": "click", "target": first, "takeover": True}
        for mode in ("--cover", "--cover-clear", "--cover-passthrough"):
            with subprocess.Popen([exe, mode, str(x), str(y), events]) as blocker:
                try:
                    deadline = time.monotonic() + 4
                    while True:
                        windows = [dict(part.split("=") for part in row.split())
                                   for row in screen_probe("windows", "AXOccluder").splitlines()]
                        if any(int(w["pid"]) == blocker.pid and w["onscreen"] == "1"
                               and int(w["layer"]) > 0
                               and float(w["x"]) <= x < float(w["x"]) + float(w["w"])
                               and float(w["y"]) <= y < float(w["y"]) + float(w["h"])
                               for w in windows):
                            break
                        if time.monotonic() >= deadline or blocker.poll() is not None:
                            raise RuntimeError(f"{mode}: the owned floating window was not shown: {windows}")
                        time.sleep(0.04)
                    before = fx.state()["checked"]
                    if mode == "--cover":
                        steps = [
                            click,
                            {"op": "move", "target": first, "takeover": True},
                            {"op": "scroll", "target": first, "dy": 50, "takeover": True},
                            {"op": "drag", "from": first, "to": second, "takeover": True},
                        ]
                        items = [{"id": step["op"], "steps": [step]} for step in steps]
                        result, seconds, is_error = run_plan(client, fx.window, items)
                        failures = result.get("failures", [])
                        correct = not is_error and result.get("done") == 0 and len(failures) == len(steps)
                        correct &= all(f["reason"] == "occluded" and "AXOccluder" in f.get("detail", "")
                                       for f in failures)
                        correct &= fx.state()["checked"] == before
                    else:
                        expected = before + [1] if 1 not in before else [box for box in before if box != 1]
                        state = "checked" if 1 in expected else "unchecked"
                        result, seconds, is_error = run_plan(client, fx.window, [
                            {"id": "click", "steps": [click], "expect": {"target": first, "state": state}},
                        ], settleMs=1000)
                        correct = not is_error and result.get("done") == 1 and not result.get("failures")
                        correct &= fx.wait_state(lambda s: s["checked"] == expected)["checked"] == expected
                    correct &= not os.path.exists(events)
                    correct &= cursor_position() == cursor and frontmost_app() == front
                    report.results.append({"name": f"mac-occlusion {mode}", "ok": correct,
                                           "result": result, "client_ms": seconds * 1000})
                    log(f"  {mode}: {result}")
                finally:
                    if blocker.poll() is None:
                        blocker.terminate()
                        try:
                            blocker.wait(timeout=3)
                        except subprocess.TimeoutExpired:
                            blocker.kill()
                            blocker.wait()


def scenario_takeover_guard(client, report):
    """During a takeover the user's own input stops the run and everything is given back (macOS)."""
    if not IS_MAC:
        raise RuntimeError("the takeover-guard scenario needs macOS")
    problems = []

    def check(condition, message):
        if not condition:
            problems.append(message)

    post_key = build_post_key()
    original_front = frontmost_app()
    box5 = {"role": "checkbox", "name": "Item 5"}

    def start_run(window):
        plan = {
            "window": window,
            "items": [{"id": "long", "steps": [{"op": "click", "target": box5, "takeover": True}, {"op": "wait", "ms": 8000}]}],
        }
        return client.send_request("tools/call", {"name": "desktop_run", "arguments": plan})

    def finish_run(request_id, timeout):
        result = client.wait_response(request_id, timeout)["result"]
        text = next(c["text"] for c in result["content"] if c["type"] == "text")
        return json.loads(text), result.get("isError", False)

    def given_back(label, front_before, cursor_before):
        time.sleep(0.5)
        check(not banner_windows(), f"{label}: no banner window is left")
        check(frontmost_app() == front_before, f"{label}: the app that was in front is back ({frontmost_app()} != {front_before})")
        check(same_place(cursor_position(), cursor_before), f"{label}: the pointer is back ({cursor_position()} != {cursor_before})")

    try:
        with Fixture(client) as fx:
            # While the test app is in front, the first Esc already counts as input in it
            # (user_intervened); the double Esc (user_abort) is what stops it when the
            # first Esc is not seen as such. Either stops the run.
            for label, keys, reasons in [
                ("a key pressed by the user", [KEY_Z], ("user_intervened",)),
                ("Esc twice by the user", ["53", "2", "120"], ("user_abort", "user_intervened")),
            ]:
                front_before = frontmost_app()
                cursor_before = cursor_position()
                item5_before = 5 in fx.state()["checked"]
                request = start_run(fx.window)
                time.sleep(2.2)  # the banner is up, the test app is in front and the click is done
                check(len(banner_windows()) >= display_count(), f"{label}: the banner is on every screen during the takeover")
                check(frontmost_app() == FIXTURE_BUNDLE_ID, f"{label}: the test app is in front during the takeover")
                started = time.monotonic()
                subprocess.run([post_key, *keys], check=True)
                data, is_error = finish_run(request, 6)
                check(data.get("stopped", {}).get("reason") in reasons, f"{label}: expected one of {reasons}: {data}")
                check(is_error, f"{label}: a stopped run is flagged as an error result")
                check(time.monotonic() - started < 3, f"{label}: the run stopped promptly")
                given_back(label, front_before, cursor_before)
                # Every run clicks Item 5 once, which flips it: on in the first run, off again in the second.
                state = fx.wait_state(lambda s: (5 in s["checked"]) != item5_before, timeout=2)
                flipped = state is not None and (5 in state["checked"]) != item5_before
                check(flipped, f"{label}: the click of the takeover reached the test app (Item 5 was {item5_before}, state {state})")
            verify_banner_shutdown(client.proc.args[0], fx.pid, check)
    finally:
        give_back_front(original_front)

    ok = not problems
    log(f"[{'PASS' if ok else 'FAIL'}] takeover-guard: the user's key and double Esc stop a takeover and everything is given back")
    for p in problems:
        log(f"    - {p}")
    report.results.append({"name": "takeover-guard", "ok": ok, "problems": problems})


# --------------------------------------------------------------------------- reporting


class Report:
    def __init__(self, skip_screenshot=False):
        self.results = []
        self.skip_screenshot = skip_screenshot

    def __call__(self, name, items, data, client_seconds, is_error, app_state_ok=True):
        failed = len(data["failures"])
        ok = data["done"] == len(items) and failed == 0 and not is_error and app_state_ok
        self.results.append(
            {
                "name": name,
                "ok": ok,
                "items": len(items),
                "done": data["done"],
                "failures": failed,
                "server_ms": data["ms"],
                "client_ms": round(client_seconds * 1000),
                "warnings": data.get("warnings", []),
                "app_state_ok": app_state_ok,
            }
        )
        log(
            f"[{'PASS' if ok else 'FAIL'}] {name}: done {data['done']}/{len(items)}, failures {failed}, "
            f"server {data['ms']} ms, client round trip {round(client_seconds * 1000)} ms"
        )
        if data["failures"]:
            for f in data["failures"]:
                log(f"    failure: {json.dumps(f, ensure_ascii=False)}")
        for w in data.get("warnings", []):
            log(f"    warning: {w}")
        if not app_state_ok:
            log("    the app's own state does not match the request")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bin", help="server binary (default: target/debug/a11y-autopilot)")
    parser.add_argument(
        "--scenario",
        action="append",
        choices=["calculator", "calculator-background", "checkboxes", "extras", "mac-parity",
                 "mac-release", "mac-occlusion", "guard", "takeover", "takeover-guard", "gesture", "virtual-tools",
                 "read-input-guard"],
    )
    parser.add_argument("--json", metavar="PATH", help="also write the results as JSON to PATH")
    parser.add_argument("--no-screenshot", action="store_true", help="leave the screenshot check out of the extras scenario")
    args = parser.parse_args()

    scenarios = args.scenario or (["calculator", "checkboxes", "extras"] if IS_MAC else ["checkboxes", "extras"])
    mac_only = {"calculator", "calculator-background", "mac-parity", "mac-release", "mac-occlusion", "guard", "takeover-guard"}
    if not IS_MAC and mac_only.intersection(scenarios):
        parser.error(f"{', '.join(sorted(mac_only.intersection(scenarios)))} need macOS")

    isolated_tools = {"virtual-tools", "read-input-guard"}
    if not IS_MAC:
        isolated_tools.add("gesture")
    isolated = isolated_tools.intersection(scenarios)
    if isolated:
        runtime = os.environ.get("XDG_RUNTIME_DIR", "")
        lock = os.environ.get("A11Y_AUTOPILOT_LOCK_FILE")
        names = ", ".join(sorted(isolated))
        if IS_MAC or not os.path.basename(runtime).startswith(("a11y-iso.", "a11y-x11.")) or lock != os.path.join(runtime, "input.lock"):
            parser.error(f"{names} requires scripts/isolated_x11.sh or isolated_session.sh")
        if os.environ.get("XDG_SESSION_TYPE") == "wayland":
            if os.environ.get("XDG_DATA_HOME") != os.path.join(runtime, "data"):
                parser.error(f"{names} requires A11Y_ISOLATED_PORTALS=1 with isolated_session.sh")
            from mcp_client import DEFAULT_BIN
            binary = args.bin or os.environ.get("A11Y_AUTOPILOT_BIN") or DEFAULT_BIN
            # Register capabilities only in the disposable session's XDG data
            # and permission store, not the user's desktop.
            subprocess.run([binary, "install", "--allow-input"], check=True, stdout=subprocess.DEVNULL)

    report = Report(skip_screenshot=args.no_screenshot)
    funcs = {
        "calculator": scenario_calculator,
        "calculator-background": scenario_calculator_background,
        "checkboxes": scenario_checkboxes,
        "extras": scenario_extras,
        "virtual-tools": scenario_virtual_tools,
        "mac-parity": scenario_mac_parity,
        "mac-release": scenario_mac_release,
        "gesture": scenario_gesture,
        "read-input-guard": scenario_read_input_guard,
        "mac-occlusion": scenario_mac_occlusion,
        "guard": scenario_guard,
        "takeover": scenario_takeover,
        "takeover-guard": scenario_takeover_guard,
    }
    log(f"platform: {platform.system()} {platform.release()}")

    for name in scenarios:
        before = frontmost_app()
        client = McpClient(binary=args.bin, stderr=sys.stderr)
        try:
            client.initialize()
            funcs[name](client, report)
        except Exception as e:  # noqa: BLE001 - report and keep going with cleanup
            report.results.append({"name": name, "ok": False, "error": str(e)})
            log(f"[FAIL] {name}: {e}")
        finally:
            client.close()
        after = frontmost_app()
        if IS_MAC:
            same = after == before
            report.results.append({"name": f"frontmost app unchanged after {name}", "ok": same})
            log(f"[{'PASS' if same else 'FAIL'}] frontmost app unchanged after {name} ({before} -> {after})")

    if args.json:
        with open(args.json, "w", encoding="utf-8") as f:
            json.dump(report.results, f, ensure_ascii=False, indent=2)
    return 0 if all(r["ok"] for r in report.results) else 1


if __name__ == "__main__":
    sys.exit(main())
