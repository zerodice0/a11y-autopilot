#!/usr/bin/env python3
"""Live verification of desktop-ax-mcp through its MCP stdio interface.

Scenarios (all run a whole plan with one desktop_run call):

  calculator   macOS only. Opens Calculator in the background and runs ten
               multiplications (a = i*137, b = i+3, i = 1..10), pressing one
               button per digit and checking the display after each.
  checkboxes   Builds and starts a test app with 20 checkboxes (AppKit on macOS,
               GTK3 on Linux), turns on the odd ones and checks each, then
               compares the app's own state file with what was requested.
  extras       Same test app: setValue / insertText / focus on a text field,
               refusal of a password field, observe diff and a screenshot.
  guard        macOS only, not part of the default run. Checks the user input
               guard with synthetic key presses: input in another app does not
               stop a run, input in the target app does (user_intervened), Esc
               twice stops it from any app (user_abort). It briefly brings
               Calculator and the test app to the front and then restores the
               app that was in front.

Everything the script starts is stopped again. On macOS it also checks that the
frontmost app did not change.

    scripts/verify_live.py                      # every scenario of this platform
    scripts/verify_live.py --scenario calculator
    scripts/verify_live.py --bin target/release/desktop-ax-mcp --json results.json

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
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, HERE)

from mcp_client import McpClient  # noqa: E402

IS_MAC = platform.system() == "Darwin"
FIXTURE_TITLE = "AX Checkbox Fixture"
FIXTURE_BUNDLE_ID = "dev.desktop-ax-mcp.fixture"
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


def pids_named(pattern):
    out = subprocess.run(["pgrep", "-f", pattern], capture_output=True, text=True).stdout.split()
    return [int(p) for p in out]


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
        # The display is the static text inside the scroll area (a second static
        # text with the recent expression may exist next to it).
        display = None
        for index, (depth, role, name, _, value) in enumerate(tree):
            if role == "statictext" and value is not None:
                parent = next((t for t in reversed(tree[:index]) if t[0] == depth - 1), None)
                if parent is not None and parent[1] == "scrollarea":
                    display = name
                    break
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

    def __init__(self, client):
        self.client = client
        self.state_path = os.path.join(tempfile.mkdtemp(prefix="dax-fixture-"), "state.json")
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
            self.proc = subprocess.Popen([python, script, self.state_path], stderr=subprocess.PIPE, text=True)
        try:
            row = find_window(self.client, lambda r: r["title"] == FIXTURE_TITLE)
        except RuntimeError:
            if self.proc and self.proc.poll() is not None:
                raise RuntimeError(f"fixture exited early: {self.proc.stderr.read()}")
            raise
        self.window = row["id"]
        self.pid = self.proc.pid if self.proc else row["pid"]
        return self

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
        check(sum(1 for _, role, *_ in nodes if role == "checkbox") == 20, "observe lists 20 checkboxes")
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
    parser.add_argument("--bin", help="server binary (default: target/debug/desktop-ax-mcp)")
    parser.add_argument("--scenario", action="append", choices=["calculator", "checkboxes", "extras", "guard"])
    parser.add_argument("--json", metavar="PATH", help="also write the results as JSON to PATH")
    parser.add_argument("--no-screenshot", action="store_true", help="leave the screenshot check out of the extras scenario")
    args = parser.parse_args()

    scenarios = args.scenario or (["calculator", "checkboxes", "extras"] if IS_MAC else ["checkboxes", "extras"])
    if ("calculator" in scenarios or "guard" in scenarios) and not IS_MAC:
        parser.error("the calculator and guard scenarios need macOS")

    report = Report(skip_screenshot=args.no_screenshot)
    funcs = {
        "calculator": scenario_calculator,
        "checkboxes": scenario_checkboxes,
        "extras": scenario_extras,
        "guard": scenario_guard,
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
