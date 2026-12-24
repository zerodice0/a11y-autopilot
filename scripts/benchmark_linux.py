#!/usr/bin/env python3
"""Compares two a11y-autopilot binaries on one GTK3 test app (Linux).

    scripts/isolated_session.sh /usr/bin/python3 scripts/benchmark_linux.py \\
        --baseline PATH --candidate PATH --rounds 5 [--large 600] [--skip-screenshot]

One GTK3 fixture is shared by both binaries in each phase. The small phase
times ten odd checkbox presses in one run and an optional PNG screenshot.
The large phase adds a scrolled list of named checkboxes and measures:

  large-name-cold  press the last row by role+name on a newly started server
  large-name-warm  the same press on the persistent connection
  large-ref        press the same row by ref
  observe          read the full live tree
  observe-diff     read the live tree and render a diff with no changes
  observe-diff-1   read the live tree and render a diff after one untimed press
  run-app-name     press the last row by role+name, selecting the window by app
  run-20-names     press twenty distinct checkboxes by role+name in one call
  expect-only      look up the enabled last row by role+name without pressing it
  not-found        look for a missing name, which requires a live read

Only the MCP request round trip is timed. The binaries alternate and use the
same preparation: reset the fixture, then consume the reset with an untimed
diff before each warm sample. A cold sample initializes a fresh server
and lists windows but never observes the window before timing the first run.

Each result is checked against the fixture state, the expected tree or diff,
or the decoded PNG as appropriate. A violation exits non-zero. The large
tree must not be truncated at the 800-node limit. Child processes are stopped
on exit. The fixture needs system Python with GTK3; set FIXTURE_PYTHON to
override it. Screenshot validation also needs GdkPixbuf 2.0.

The report gives median, mean and minimum times, and the baseline/candidate
median ratio. --warmup N runs N unrecorded rounds first (default 1).
--json PATH also writes the samples and summary.
"""

import argparse
import base64
import binascii
import json
import os
import platform
import shutil
import signal
import statistics
import struct
import subprocess
import sys
import tempfile
import time
import zlib
from collections import Counter

try:
    import gi

    gi.require_version("GdkPixbuf", "2.0")
    from gi.repository import GdkPixbuf, GLib
except (ImportError, ValueError):
    GdkPixbuf = GLib = None

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, HERE)

from mcp_client import McpClient  # noqa: E402
from verify_live import parse_tree  # noqa: E402
from verify_tracking import apply_diff, diff_lines, full_tree, node_fields  # noqa: E402

FIXTURE_TITLE = "AX Checkbox Fixture"
FIXTURE_SCRIPT = os.path.join(ROOT, "tests", "fixtures", "gtk_checkboxes.py")
NODE_LIMIT = 800
MAX_LARGE = 700
SETTLE_MS = 1000
MIN_SHOT_SIDE = 100
ODD = list(range(1, 21, 2))
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"


class BenchError(RuntimeError):
    pass


def log(message):
    print(message, flush=True)


def large_name(index):
    return f"Large row {index:04d}"


# --------------------------------------------------------------------------- PNG


def check_png(data):
    """Checks the chunk framing and CRCs, decodes `data` with gdk-pixbuf; returns (width, height)."""
    if not data.startswith(PNG_SIGNATURE):
        raise BenchError("screenshot is not a PNG (bad signature)")
    pos = len(PNG_SIGNATURE)
    kinds = []
    header = None
    while pos < len(data) and (not kinds or kinds[-1] != b"IEND"):
        if pos + 12 > len(data):
            raise BenchError("PNG is truncated inside a chunk")
        length, kind = struct.unpack(">I4s", data[pos : pos + 8])
        end = pos + 8 + length
        if end + 4 > len(data):
            raise BenchError(f"PNG is truncated inside a {kind!r} chunk")
        body = data[pos + 8 : end]
        (crc,) = struct.unpack(">I", data[end : end + 4])
        if zlib.crc32(body, zlib.crc32(kind)) & 0xFFFFFFFF != crc:
            raise BenchError(f"PNG chunk {kind!r} fails its CRC")
        if kind == b"IHDR":
            header = body
        kinds.append(kind)
        pos = end + 4
    if kinds[:1] != [b"IHDR"] or kinds.count(b"IHDR") != 1 or len(header) != 13 or b"IDAT" not in kinds:
        raise BenchError("PNG has a bad or missing IHDR or no image data")
    if kinds[-1] != b"IEND":
        raise BenchError("PNG has no IEND")
    if pos != len(data):
        raise BenchError("PNG has data after IEND")
    width, height = struct.unpack(">II", header[:8])
    if width < MIN_SHOT_SIDE or height < MIN_SHOT_SIDE:
        raise BenchError(f"screenshot is {width}x{height}, smaller than {MIN_SHOT_SIDE}x{MIN_SHOT_SIDE}")
    loader = GdkPixbuf.PixbufLoader.new_with_type("png")
    try:
        loader.write(data)
        loader.close()
    except GLib.Error as e:
        raise BenchError(f"PNG does not decode: {e.message}")
    pixbuf = loader.get_pixbuf()
    if pixbuf is None or (pixbuf.get_width(), pixbuf.get_height()) != (width, height):
        raise BenchError(f"PNG decodes to a different size than its {width}x{height} header")
    if pixels_are_uniform(pixbuf):
        raise BenchError(
            "screenshot is a single uniform color; the benchmark fixture always shows several colors, "
            "so the screen is probably off or locked (DPMS, screensaver, lock screen): check the display power and unlock the session"
        )
    return width, height


def pixels_are_uniform(pixbuf):
    """True when every pixel has the same RGB; stops at the first differing row."""
    width, height = pixbuf.get_width(), pixbuf.get_height()
    stride, channels = pixbuf.get_rowstride(), pixbuf.get_n_channels()
    if channels < 3:
        raise BenchError(f"decoded screenshot has {channels} channels, expected RGB or RGBA")
    pixels = pixbuf.get_pixels()
    row_bytes = width * channels
    if len(pixels) < stride * (height - 1) + row_bytes:
        raise BenchError("decoded screenshot is shorter than its stride and height imply")
    first = pixels[:3]
    expected = [bytes([first[c]]) * width for c in range(3)]
    for y in range(height):
        row = pixels[y * stride : y * stride + row_bytes]
        if any(row[c::channels] != expected[c] for c in range(3)):
            return False
    return True


# --------------------------------------------------------------------------- app


class App:
    """One fixture process, its state file and its clean-state resets."""

    def __init__(self, large):
        self.large = large
        temp_root = os.environ.get("XDG_RUNTIME_DIR") or os.environ.get("TMPDIR") or "/var/tmp"
        self.dir = tempfile.mkdtemp(prefix="dax-bench-", dir=temp_root)
        self.state_path = os.path.join(self.dir, "state.json")
        self.stderr_path = os.path.join(self.dir, "stderr.log")
        self.proc = None
        self.resets = 0

    def start(self):
        python = os.environ.get("FIXTURE_PYTHON", "/usr/bin/python3")
        with open(self.stderr_path, "wb") as err:
            self.proc = subprocess.Popen(
                [python, FIXTURE_SCRIPT, self.state_path, f"--large={self.large}", "--sigusr1-reset"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=err,
            )
        state = self.wait_state(lambda s: True, timeout=30)
        if state is None:
            raise BenchError(f"fixture did not write a state file: {self.diagnostics()}")
        expected = self.clean_state()
        if state != expected:
            raise BenchError(f"fixture's first state {state} differs from the expected initial state {expected}")

    def diagnostics(self):
        code = self.proc.poll() if self.proc else None
        try:
            with open(self.stderr_path, encoding="utf-8", errors="replace") as f:
                err = f.read()[-800:]
        except OSError:
            err = ""
        return f"exit={code} stderr={err!r}"

    def read_state(self):
        try:
            with open(self.state_path, encoding="utf-8") as f:
                return json.load(f)
        except (OSError, ValueError):
            return None

    def wait_state(self, predicate, timeout=5):
        """Returns the first state satisfying `predicate`, or None after `timeout` seconds."""
        deadline = time.monotonic() + timeout
        while True:
            if self.proc.poll() is not None:
                raise BenchError(f"fixture exited early: {self.diagnostics()}")
            state = self.read_state()
            if state is not None and predicate(state):
                return state
            if time.monotonic() >= deadline:
                return None
            time.sleep(0.02)

    def clean_state(self, **changes):
        state = {
            "checked": [],
            "notes": "",
            "passwordLength": 7,
            "resetPresses": 0,
            "resetSeq": self.resets,
        }
        if self.large:  # the fixture only reports largeChecked with --large
            state["largeChecked"] = []
        state.update(changes)
        return state

    def reset(self):
        """Unchecks everything through SIGUSR1 and waits for the state file to say so."""
        self.resets += 1
        os.kill(self.proc.pid, signal.SIGUSR1)
        self.expect_state(self.clean_state())  # built after the count moved on

    def expect_state(self, expected):
        """The app's own state must equal `expected`, and still equal it a moment later."""
        state = self.wait_state(lambda s: s == expected)
        if state is None:
            raise BenchError(f"app state {self.read_state()} is not the expected {expected}")
        time.sleep(0.15)  # three write intervals: a late duplicate press would show up
        later = self.read_state()
        if later != expected:
            raise BenchError(f"app state changed after the call: {later} (expected {expected})")

    def stop(self):
        proc = self.proc
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        shutil.rmtree(self.dir, ignore_errors=True)


# --------------------------------------------------------------------------- server side


def call(client, tool, arguments, timeout=120):
    """Returns (result, seconds, text)."""
    result, seconds = client.call(tool, arguments, timeout)
    text = "".join(c.get("text", "") for c in result.get("content", []) if c.get("type") == "text")
    return result, seconds, text


def fixture_rows(client):
    result, _, text = call(client, "desktop_windows", {})
    if result.get("isError"):
        raise BenchError(f"desktop_windows failed: {text}")
    return [r for r in json.loads(text)["windows"] if r.get("title") == FIXTURE_TITLE]


def observe(client, window, *, diff=False):
    result, seconds, text = call(client, "desktop_observe", {"window": window, "diff": diff})
    if result.get("isError"):
        raise BenchError(f"desktop_observe failed: {text}")
    return text, seconds


def check_tree(text, large):
    """Checks the observed tree on a real GTK window; returns (node count, ref of the last large row or None)."""
    if "truncated at" in text:
        raise BenchError(f"the observe tree is cut at {NODE_LIMIT} nodes; use a smaller --large")
    nodes = list(parse_tree(text))
    if len(nodes) > NODE_LIMIT:
        raise BenchError(f"the observe tree has {len(nodes)} nodes, over the {NODE_LIMIT} node limit")
    seen = Counter((role, name) for _, role, name, _, _ in nodes)
    wanted = [("checkbox", f"Item {i}") for i in range(1, 21)] + [("checkbox", large_name(i)) for i in range(1, large + 1)]
    for key in wanted:
        if seen[key] != 1:
            raise BenchError(f"the tree lists {key} {seen[key]} times, expected once")
    if not large:
        return len(nodes), None
    last = ("checkbox", large_name(large))
    refs = [ref for _, role, name, ref, _ in nodes if (role, name) == last]
    if len(refs) != 1 or not refs[0]:
        raise BenchError(f"no single ref for {last}")
    return len(nodes), refs[0]


def check_run(data, ep, items, missing=False):
    if data.get("window") != ep.window:
        raise BenchError(f"{ep.label}: the run used window {data.get('window')!r}, not {ep.window!r}")
    done = len(items) - int(missing)
    if data.get("total") != len(items) or data.get("done") != done:
        raise BenchError(f"{ep.label}: done {data.get('done')} of {data.get('total')}, expected {done} of {len(items)}: {data}")
    for key in ("stopped", "notRun"):
        if key in data:
            raise BenchError(f"{ep.label}: the run reports {key}: {data[key]}")
    failures = data.get("failures")
    if missing and isinstance(failures, list) and len(failures) == 1:
        failure = failures[0]
        if (failure.get("id"), failure.get("reason"), failure.get("step"), failure.get("op")) != (
            items[0]["id"], "not_found", 0, "press"
        ):
            raise BenchError(f"{ep.label}: expected not_found for the missing name, got {failures!r}")
    elif missing or failures != []:
        raise BenchError(f"{ep.label}: unexpected failures: {failures!r}")
    if not isinstance(data.get("ms"), int):
        raise BenchError(f"{ep.label}: the run reports no server time")


def press_item(item_id, target, state="checked"):
    return {
        "id": item_id,
        "steps": [{"op": "press", "target": target}],
        "expect": {"target": target, "state": state},
    }


class Endpoint:
    """One binary with its own MCP connection and its samples."""

    def __init__(self, label, path):
        self.label = label
        self.path = path
        self.client = None
        self.window = None
        self.app = None
        self.view = {}
        self.nodes = {}
        self.client_s = {}
        self.server_ms = {}
        self.shot = None

    def connect(self):
        self.client = McpClient(binary=self.path, stderr=sys.stderr)
        self.client.initialize()

    def close(self):
        if self.client is not None:
            self.client.close()
            self.client = None

    def find_fixture(self):
        """Registers the window without observing it, including for cold samples."""
        deadline = time.monotonic() + 20
        rows = fixture_rows(self.client)
        while not rows and time.monotonic() < deadline:
            time.sleep(0.25)
            rows = fixture_rows(self.client)
        if len(rows) != 1:
            raise BenchError(f"{self.label}: expected exactly one '{FIXTURE_TITLE}' window, found {len(rows)}")
        self.window = rows[0]["id"]
        self.app = rows[0]["app"]

    def prepare(self, phase, large):
        self.find_fixture()
        text, _ = observe(self.client, self.window)
        self.nodes[phase], _ = check_tree(text, large)
        self.view = full_tree(text)

    def sync(self):
        """Consume the fixture reset using the ordinary warm observe path."""
        text, _ = observe(self.client, self.window, diff=True)
        self.view = apply_diff(self.view, text)

    def last_ref(self, large):
        key = json.dumps(large_name(large))
        prefix = f"checkbox {key} [ref="
        refs = [ref for ref, body in self.view.items() if body.startswith(prefix)]
        if len(refs) != 1:
            raise BenchError(f"{self.label}: expected one ref for {key}, got {refs!r}")
        return refs[0]

    def run(self, app, items, changes, *, by_app=False, missing=False):
        """Times one desktop_run and checks the result and the app's own state."""
        selector = {"app": self.app} if by_app else {"window": self.window}
        result, seconds, text = call(
            self.client, "desktop_run", {**selector, "items": items, "settleMs": SETTLE_MS}
        )
        if result.get("isError"):
            raise BenchError(f"{self.label}: desktop_run failed: {text}")
        data = json.loads(text)
        check_run(data, self, items, missing=missing)
        app.expect_state(app.clean_state(**changes))
        return seconds, data["ms"]

    def screenshot(self, app):
        result, seconds, text = call(self.client, "desktop_screenshot", {"window": self.window})
        if result.get("isError"):
            raise BenchError(f"{self.label}: desktop_screenshot failed: {text}")
        images = [c for c in result.get("content", []) if c.get("type") == "image"]
        if len(images) != 1 or images[0].get("mimeType") != "image/png" or not images[0].get("data"):
            raise BenchError(f"{self.label}: expected one non-empty image/png, got {[c.get('type') for c in result.get('content', [])]}")
        try:
            png = base64.b64decode(images[0]["data"], validate=True)
        except binascii.Error as e:
            raise BenchError(f"{self.label}: screenshot is not valid base64: {e}")
        del result, images
        width, height = check_png(png)
        self.shot = (width, height, len(png))
        del png
        app.expect_state(app.clean_state())
        return seconds, None

    def add(self, key, seconds, server_ms):
        self.client_s.setdefault(key, []).append(seconds * 1000)
        if server_ms is not None:
            self.server_ms.setdefault(key, []).append(float(server_ms))


# --------------------------------------------------------------------------- measurements


def m_odd(ep, app, large):
    items = [press_item(f"Item {i}", {"role": "checkbox", "name": f"Item {i}"}) for i in ODD]
    return ep.run(app, items, {"checked": ODD})


def name_item(name):
    return press_item(name, {"role": "checkbox", "name": name})


def m_large_name(ep, app, large):
    return ep.run(app, [name_item(large_name(large))], {"largeChecked": [large]})


def m_large_name_cold(ep, app, large):
    cold = Endpoint(ep.label, ep.path)
    try:
        cold.connect()
        cold.find_fixture()
        return m_large_name(cold, app, large)
    finally:
        cold.close()


def m_large_ref(ep, app, large):
    ref = ep.last_ref(large)
    items = [press_item(large_name(large), {"ref": ref})]
    return ep.run(app, items, {"largeChecked": [large]})


def m_observe(ep, app, large):
    text, seconds = observe(ep.client, ep.window)
    check_tree(text, large)
    view = full_tree(text)
    if view != ep.view:
        raise BenchError(f"{ep.label}: plain observation after reset differs from its warm observation")
    ep.view = view
    app.expect_state(app.clean_state())
    return seconds, None


def m_observe_diff(ep, app, large):
    text, seconds = observe(ep.client, ep.window, diff=True)
    nodes, changes = diff_lines(text)
    if changes or nodes != len(ep.view):
        raise BenchError(f"{ep.label}: expected no changes after observing the reset, got {text!r}")
    app.expect_state(app.clean_state())
    return seconds, None


def m_observe_diff_one(ep, app, large):
    ref = ep.last_ref(large)
    before = ep.view[ref]
    fields = node_fields(before)
    if " (checked)" in fields["flags"] or " (mixed)" in fields["flags"]:
        raise BenchError(f"{ep.label}: {large_name(large)} was not unchecked after reset")
    offset = fields.start("flags")
    after = before[:offset] + " (checked)" + before[offset:]
    m_large_ref(ep, app, large)  # put the mutation (not its diff) outside the timed part
    text, seconds = observe(ep.client, ep.window, diff=True)
    nodes, changes = diff_lines(text)
    if changes != [("~", ref, after)] or nodes != len(ep.view):
        raise BenchError(f"{ep.label}: expected only '~ {after}', got {text!r}")
    ep.view[ref] = after
    app.expect_state(app.clean_state(largeChecked=[large]))
    return seconds, None


def m_run_app_name(ep, app, large):
    return ep.run(app, [name_item(large_name(large))], {"largeChecked": [large]}, by_app=True)


def m_run_20_names(ep, app, large):
    large_rows = list(range(max(1, large - 19), large + 1))
    # The original grid supplies the remaining distinct checkboxes for small --large values.
    small_rows = list(range(1, 21 - len(large_rows)))
    items = [name_item(large_name(i)) for i in large_rows]
    items += [name_item(f"Item {i}") for i in small_rows]
    return ep.run(app, items, {"largeChecked": large_rows, "checked": small_rows})


def m_expect_only(ep, app, large):
    name = large_name(large)
    item = {"id": name, "expect": {"target": {"role": "checkbox", "name": name}, "state": "enabled"}}
    return ep.run(app, [item], {})


def m_not_found(ep, app, large):
    name = "No such benchmark checkbox"
    item = {"id": name, "steps": [{"op": "press", "target": {"role": "checkbox", "name": name}}]}
    return ep.run(app, [item], {}, missing=True)


def m_screenshot(ep, app, large):
    return ep.screenshot(app)


def query(ep, tool, **arguments):
    result, seconds, text = call(ep.client, tool, arguments)
    if result.get("isError"):
        raise BenchError(f"{ep.label}: {tool}: {text}")
    return seconds, text


def m_windows(ep, app, large):
    seconds, text = query(ep, "desktop_windows")
    if not any(row["id"] == ep.window for row in json.loads(text)["windows"]):
        raise BenchError(f"{ep.label}: desktop_windows omitted the fixture")
    return seconds, None


def m_find(ep, app, large):
    seconds, text = query(ep, "desktop_find", window=ep.window, role="checkbox", name=large_name(large))
    if f"[ref={ep.last_ref(large)}]" not in text:
        raise BenchError(f"{ep.label}: desktop_find did not find the last row")
    return seconds, None


def m_inspect(ep, app, large):
    seconds, text = query(ep, "desktop_inspect", ref=ep.last_ref(large))
    if json.loads(text).get("name") != large_name(large):
        raise BenchError(f"{ep.label}: desktop_inspect did not read the last row")
    return seconds, None


def m_start(ep, app, large):
    cold = Endpoint(ep.label, ep.path)
    started = time.perf_counter()
    try:
        cold.connect()
        return time.perf_counter() - started, None
    finally:
        cold.close()


NOTES = {"role": "textfield", "name": "Notes"}


def m_text(ep, app, op, expected_text, **arguments):
    step = {"op": op, **arguments}
    expected = {"target": NOTES, "equals": expected_text}
    seconds, ms = ep.run(app, [{"id": op, "steps": [step], "expect": expected}], {"notes": expected_text})
    ep.run(app, [{"id": "clear", "steps": [{"op": "setValue", "target": NOTES, "value": ""}]}], {})
    return seconds, ms


def m_set_value(ep, app, large):
    return m_text(ep, app, "setValue", "Benchmark", target=NOTES, value="Benchmark")


def m_insert_text(ep, app, large):
    return m_text(ep, app, "insertText", "Benchmark", target=NOTES, text="Benchmark")


def m_type(ep, app, large):
    ep.run(app, [{"id": "focus", "steps": [{"op": "focus", "target": NOTES}]}], {})
    text = "Ab3Def012 " * 9 + "Ab3Def012."
    return m_text(ep, app, "type", text, text=text, takeover=True)


def m_takeover_move(ep, app, large):
    return ep.run(app, [{"id": "move", "steps": [
        {"op": "move", "target": {"role": "checkbox", "name": "Item 1"}, "takeover": True},
    ]}], {})


def m_takeover_click(ep, app, large):
    target = {"role": "checkbox", "name": "Item 1"}
    item = {"id": "click", "steps": [{"op": "click", "target": target, "takeover": True}],
            "expect": {"target": target, "state": "checked"}}
    return ep.run(app, [item], {"checked": [1]})


# (key, description, phase, measure); the report lists them in this order.
MEASUREMENTS = [
    ("odd-20", "20 checkboxes: press the 10 odd ones by role+name, one desktop_run", "small", m_odd),
    ("large-name-cold", "press the last row by role+name on a fresh MCP connection", "large", m_large_name_cold),
    ("large-name-warm", "press the last row by role+name on the warm MCP connection", "large", m_large_name),
    ("large-ref", "press the last row by ref, one desktop_run", "large", m_large_ref),
    ("observe", "desktop_observe: live read of the entire tree", "large", m_observe),
    ("observe-diff", "live desktop_observe diff: no changes", "large", m_observe_diff),
    ("observe-diff-1", "live desktop_observe diff: one checkbox changed", "large", m_observe_diff_one),
    ("run-app-name", "press the last row by role+name using the app selector", "large", m_run_app_name),
    ("run-20-names", "press twenty distinct checkboxes by role+name in one desktop_run", "large", m_run_20_names),
    ("expect-only", "check that the last row is enabled by role+name without an action", "large", m_expect_only),
    ("not-found", "look up a missing checkbox by role+name without changing the app", "large", m_not_found),
    ("windows", "desktop_windows: fixture and other windows", "large", m_windows),
    ("find", "desktop_find: search for the last row", "large", m_find),
    ("inspect", "desktop_inspect: inspect the last row", "large", m_inspect),
    ("startup", "start the MCP process and initialize the connection", "small", m_start),
    ("set-value", "set the Notes field and check its value", "small", m_set_value),
    ("insert-text", "insert into Notes and check its value", "small", m_insert_text),
    ("screenshot", "desktop_screenshot: complete PNG response (small window)", "capture", m_screenshot),
    ("takeover-move", "start and finish takeover with one pointer move", "input", m_takeover_move),
    ("takeover-click", "start and finish takeover with one mouse click and check its effect", "input", m_takeover_click),
    ("type-100", "start and finish takeover with 100 ASCII characters and verify the field", "input", m_type),
]


def enabled(measurement, args):
    key, _, phase, _ = measurement
    return (
        (args.phase is None or args.phase == phase)
        and (args.takeover or phase != "input")
        and not (args.skip_screenshot and key == "screenshot")
    )


def run_phase(phase, rows, args, endpoints):
    """One fixture copy for all warm-up and measured rounds of `phase`."""
    plan = [m for m in MEASUREMENTS if m[2] == phase and enabled(m, args)]
    app = App(rows)
    try:
        # A fixture window left over from elsewhere would make the window ambiguous.
        deadline = time.monotonic() + 10
        while fixture_rows(endpoints[0].client):
            if time.monotonic() >= deadline:
                raise BenchError(f"a '{FIXTURE_TITLE}' window is already open; close it first")
            time.sleep(0.25)
        app.start()
        for ep in endpoints:
            ep.prepare(phase, rows)
        for index in range(args.warmup + args.rounds):
            record = index >= args.warmup
            log(f"{phase}: {'round ' + str(index - args.warmup + 1) + '/' + str(args.rounds) if record else 'warm-up ' + str(index + 1)}")
            for position, (key, _, _, measure) in enumerate(plan):
                order = endpoints if (index + position) % 2 == 0 else endpoints[::-1]
                for ep in order:
                    app.reset()
                    if key != "large-name-cold":
                        ep.sync()
                    seconds, server_ms = measure(ep, app, rows)
                    if record:
                        ep.add(key, seconds, server_ms)
                if key == "screenshot" and endpoints[0].shot[:2] != endpoints[1].shot[:2]:
                    raise BenchError(
                        f"screenshot sizes differ: baseline {endpoints[0].shot[:2]}, candidate {endpoints[1].shot[:2]}"
                    )
    finally:
        app.stop()


# --------------------------------------------------------------------------- report


def summarize(values):
    return {"mean": statistics.mean(values), "median": statistics.median(values), "min": min(values), "samples": values}


def ratio(a, b):
    return a / b if b else float("inf")


def report(base, cand, args):
    rows = []
    log("")
    log(f"rounds: {args.rounds}  large list: {args.large} rows")
    for phase in base.nodes:
        log(f"nodes in {phase} tree: baseline {base.nodes[phase]}, candidate {cand.nodes[phase]}")
    log("client time = MCP request round trip in ms; speedup = baseline / candidate")
    log(f"{'measurement':<16} {'base med':>9} {'base mean':>9} {'base min':>9} "
        f"{'cand med':>9} {'cand mean':>9} {'cand min':>9} {'x median':>9}")
    for measurement in MEASUREMENTS:
        if not enabled(measurement, args):
            continue
        key, description, _, _ = measurement
        b, c = summarize(base.client_s[key]), summarize(cand.client_s[key])
        row = {
            "measurement": key,
            "description": description,
            "baseline": b,
            "candidate": c,
            "speedupMean": ratio(b["mean"], c["mean"]),
            "speedupMedian": ratio(b["median"], c["median"]),
        }
        if key in base.server_ms and key in cand.server_ms:
            row["baselineServerMs"] = summarize(base.server_ms[key])
            row["candidateServerMs"] = summarize(cand.server_ms[key])
        rows.append(row)
        log(
            f"{key:<16} {b['median']:>9.1f} {b['mean']:>9.1f} {b['min']:>9.1f}"
            f" {c['median']:>9.1f} {c['mean']:>9.1f} {c['min']:>9.1f} {row['speedupMedian']:>8.2f}x"
        )
    log("")
    log("server time inside desktop_run (the `ms` of its result), in ms:")
    for row in rows:
        if "baselineServerMs" in row:
            b, c = row["baselineServerMs"], row["candidateServerMs"]
            log(
                f"{row['measurement']:<16} base med {b['median']:.1f} mean {b['mean']:.1f} min {b['min']:.1f}"
                f" | cand med {c['median']:.1f} mean {c['mean']:.1f} min {c['min']:.1f}"
                f" | x median {ratio(b['median'], c['median']):.2f}"
            )
    for ep in (base, cand):
        if ep.shot:
            log(f"{ep.label} screenshot (last round): {ep.shot[0]}x{ep.shot[1]} px, {ep.shot[2]} PNG bytes")
    if args.json:
        with open(args.json, "w", encoding="utf-8") as f:
            json.dump(
                {
                    "baseline": base.path,
                    "candidate": cand.path,
                    "rounds": args.rounds,
                    "large": args.large,
                    "nodes": {"baseline": base.nodes, "candidate": cand.nodes},
                    "results": rows,
                },
                f,
                indent=2,
            )


# --------------------------------------------------------------------------- main


def executable(path):
    if not os.path.isfile(path) or not os.access(path, os.X_OK):
        raise argparse.ArgumentTypeError(f"{path}: not an executable file")
    return os.path.abspath(path)


def large_count(text):
    n = int(text)
    if not 1 <= n <= MAX_LARGE:
        raise argparse.ArgumentTypeError(f"must be between 1 and {MAX_LARGE} (the observe tree is limited to {NODE_LIMIT} nodes)")
    return n


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--baseline", required=True, type=executable, metavar="PATH")
    parser.add_argument("--candidate", required=True, type=executable, metavar="PATH")
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--large", type=large_count, default=600, help="rows in the scrolled list (default 600)")
    parser.add_argument("--warmup", type=int, default=1, help="unrecorded rounds first (default 1)")
    parser.add_argument("--skip-screenshot", action="store_true", help="skip PNG capture and validation")
    parser.add_argument("--takeover", action="store_true", help="include synthetic input; only on an isolated desktop")
    parser.add_argument("--phase", choices=("small", "large", "capture", "input"), help="measure only one phase")
    parser.add_argument("--json", metavar="PATH", help="also write the results as JSON")
    args = parser.parse_args()
    if args.rounds < 1 or args.warmup < 0:
        parser.error("--rounds must be at least 1 and --warmup at least 0")
    if platform.system() != "Linux":
        parser.error("this benchmark needs Linux (GTK3 fixture and AT-SPI)")
    if args.phase == "input" and not args.takeover:
        parser.error("--phase input requires --takeover and an isolated desktop")
    if args.phase == "capture" and args.skip_screenshot:
        parser.error("--phase capture conflicts with --skip-screenshot")
    if any(enabled(m, args) and m[0] == "screenshot" for m in MEASUREMENTS) and GdkPixbuf is None:
        parser.error("PNG decoding needs python-gobject with GdkPixbuf 2.0 (run this script with the system python3)")

    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))  # still run the cleanup below
    base, cand = Endpoint("baseline", args.baseline), Endpoint("candidate", args.candidate)
    endpoints = [base, cand]
    try:
        for ep in endpoints:
            ep.connect()
        for phase in dict.fromkeys(m[2] for m in MEASUREMENTS if enabled(m, args)):
            run_phase(phase, args.large if phase == "large" else 0, args, endpoints)
        report(base, cand, args)
    except Exception as e:  # noqa: BLE001 - every failure must end the run with a non-zero status
        print(f"FAIL: {type(e).__name__}: {e}", file=sys.stderr)
        return 1
    finally:
        for ep in endpoints:
            ep.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
