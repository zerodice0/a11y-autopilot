#!/usr/bin/env python3
"""Live verification of the browser relay: the extension in a real Chrome.

Starts a Chrome for Testing (or Chromium) with a temporary profile, loads the
extension from `extension/` into it, serves `tests/fixtures/browser_page.html`
from a local HTTP server and drives that page through the MCP tools
`browser_tabs`, `browser_observe`, `browser_run` and `browser_screenshot` of the
built binary.

It never touches the Chrome of the user: the browser has its own profile
directory, its native messaging host manifest sits in that profile, and the
relay socket is in a temporary directory (`A11Y_AUTOPILOT_RELAY_SOCKET`).
Everything it starts is stopped and removed again.

    scripts/verify_browser.py
    scripts/verify_browser.py --chrome /path/to/chrome --bin target/release/a11y-autopilot
    scripts/verify_browser.py --headed        # show the browser window

Chrome 137 and later branded builds ignore `--load-extension`; use Chrome for
Testing or Chromium (Playwright's Chromium works). The script looks for it in
$CHROME_FOR_TESTING and in Playwright's browser cache.
"""

import argparse
import base64
import glob
import hashlib
import http.server
import json
import os
import platform
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, HERE)

from mcp_client import McpClient  # noqa: E402

HOST_NAME = "io.github.zerodice0.a11y_autopilot"
IS_MAC = platform.system() == "Darwin"


def log(message):
    print(message, flush=True)


# --------------------------------------------------------------------------- setup


def find_chrome(explicit):
    candidates = [explicit, os.environ.get("CHROME_FOR_TESTING")]
    home = os.path.expanduser("~")
    if IS_MAC:
        candidates += sorted(
            glob.glob(
                f"{home}/Library/Caches/ms-playwright/chromium-*/chrome-mac*/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"
            ),
            reverse=True,
        )
        candidates += sorted(
            glob.glob(f"{home}/Library/Caches/ms-playwright/chromium-*/chrome-mac*/Chromium.app/Contents/MacOS/Chromium"),
            reverse=True,
        )
    else:
        candidates += sorted(glob.glob(f"{home}/.cache/ms-playwright/chromium-*/chrome-linux*/chrome"), reverse=True)
    for c in candidates:
        if c and os.path.isfile(c) and os.access(c, os.X_OK):
            return c
    raise SystemExit("no Chrome for Testing or Chromium found; pass --chrome or set CHROME_FOR_TESTING")


def extension_id(manifest_path):
    """The extension id Chrome derives from the `key` of the manifest."""
    key = json.load(open(manifest_path))["key"]
    digest = hashlib.sha256(base64.b64decode(key)).digest()[:16]
    return "".join(chr(ord("a") + int(c, 16)) for c in digest.hex())


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path == "/browser_own_page.html?slow":
            time.sleep(0.75)
        super().do_GET()


def serve_fixtures():
    directory = os.path.join(ROOT, "tests", "fixtures")
    handler = lambda *a, **kw: QuietHandler(*a, directory=directory, **kw)  # noqa: E731
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


class Checks:
    def __init__(self):
        self.failed = []
        self.count = 0

    def check(self, name, ok, detail=""):
        self.count += 1
        log(f"  {'PASS' if ok else 'FAIL'}  {name}" + (f"  [{detail}]" if detail and not ok else ""))
        if not ok:
            self.failed.append(name)
        return ok


# --------------------------------------------------------------------------- browser


class Chrome:
    def __init__(self, binary, profile, socket_path, debug_port, page_url, headed):
        self.debug_port = debug_port
        args = [
            binary,
            f"--user-data-dir={profile}",
            f"--load-extension={os.path.join(ROOT, 'extension')}",
            f"--remote-debugging-port={debug_port}",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--password-store=basic",
            "--use-mock-keychain",
            "--host-resolver-rules=MAP vault.enpass.io 127.0.0.1",
        ]
        if not IS_MAC:
            args += ["--use-gl=angle", "--use-angle=gl-egl", "--ignore-gpu-blocklist", "--enable-gpu-rasterization"]
        if not headed:
            args.append("--headless=new")
        args.append(page_url)
        env = dict(os.environ, A11Y_AUTOPILOT_RELAY_SOCKET=socket_path)
        self.proc = subprocess.Popen(args, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)

    def targets(self):
        with urllib.request.urlopen(f"http://127.0.0.1:{self.debug_port}/json/list", timeout=5) as r:
            return json.load(r)

    def open_tab(self, url):
        request = urllib.request.Request(f"http://127.0.0.1:{self.debug_port}/json/new?{url}", method="PUT")
        with urllib.request.urlopen(request, timeout=5) as r:
            return json.load(r)

    def close_tab(self, target_id):
        with urllib.request.urlopen(f"http://127.0.0.1:{self.debug_port}/json/close/{target_id}", timeout=5):
            pass

    def cdp(self, url, method, **params):
        """One DevTools command over a WebSocket of its own."""
        host, _, path = url.removeprefix("ws://").partition("/")
        with socket.create_connection(("127.0.0.1", self.debug_port), timeout=15) as s, s.makefile("rb") as f:
            s.sendall(
                f"GET /{path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                f"Sec-WebSocket-Key: {base64.b64encode(os.urandom(16)).decode()}\r\nSec-WebSocket-Version: 13\r\n\r\n".encode()
            )
            while f.readline() != b"\r\n":
                pass
            body = json.dumps({"id": 1, "method": method, "params": params}).encode()
            # A masked text frame; a mask of zeros leaves the text as it is.
            s.sendall(b"\x81\xfe" + struct.pack(">H", len(body)) + bytes(4) + body)
            while True:
                length = f.read(2)[1] & 127
                if length > 125:
                    length = int.from_bytes(f.read(2 if length == 126 else 8), "big")
                message = json.loads(f.read(length))
                if message.get("id") == 1:
                    return message.get("result", message)

    def evaluate(self, target, expression):
        return self.cdp(target["webSocketDebuggerUrl"], "Runtime.evaluate", expression=expression, returnByValue=True)["result"].get("value")

    def browser_socket(self):
        with urllib.request.urlopen(f"http://127.0.0.1:{self.debug_port}/json/version", timeout=5) as r:
            return json.load(r)["webSocketDebuggerUrl"]

    def window_state(self, target, state=None):
        browser = self.browser_socket()
        window = self.cdp(browser, "Browser.getWindowForTarget", targetId=target["id"])
        if state:
            self.cdp(browser, "Browser.setWindowBounds", windowId=window["windowId"], bounds={"windowState": state})
        return window["bounds"]["windowState"]

    def stop(self):
        if self.proc.poll() is None:
            try:
                os.killpg(self.proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                os.killpg(self.proc.pid, signal.SIGKILL)
                self.proc.wait()


# --------------------------------------------------------------------------- helpers


def tool(client, name, args, timeout=90):
    """Calls a tool; returns (parsed JSON or text, is_error)."""
    result, _ = client.call(name, args, timeout)
    text = next((c["text"] for c in result["content"] if c["type"] == "text"), "")
    try:
        return json.loads(text), result.get("isError", False)
    except ValueError:
        return text, result.get("isError", False)


def run(client, tab, items, **options):
    return tool(client, "browser_run", {"tab": tab, "items": items, **options})


def tree(client, tab, **options):
    text, is_error = tool(client, "browser_observe", {"tab": tab, **options})
    return text


def with_page(client, name, args):
    """Like `tool`, plus the text about the page that follows the JSON."""
    result, _ = client.call(name, args, 90)
    texts = [c["text"] for c in result["content"] if c["type"] == "text"]
    return json.loads(texts[0]), texts[1] if len(texts) > 1 else "", result.get("isError", False)


def png_pixels(png):
    """Width, height and a function from (x, y) to the RGB of an 8-bit PNG."""
    at, data, header = 8, b"", None
    while at < len(png):
        length, kind = struct.unpack(">I4s", png[at : at + 8])
        body = png[at + 8 : at + 8 + length]
        header = struct.unpack(">IIBB", body[:10]) if kind == b"IHDR" else header
        data += body if kind == b"IDAT" else b""
        at += length + 12
    width, height, _, color = header
    size = {2: 3, 6: 4}[color]
    raw, stride, rows, above = zlib.decompress(data), width * size, [], bytes(width * size)
    for y in range(height):
        how, row = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1 : (y + 1) * (stride + 1)])
        for i in range(stride if how else 0):
            a, b, c = row[i - size] if i >= size else 0, above[i], above[i - size] if i >= size else 0
            p = a + b - c
            paeth = min((abs(p - a), 0, a), (abs(p - b), 1, b), (abs(p - c), 2, c))[2]
            row[i] = (row[i] + (0, a, b, (a + b) // 2, paeth)[how]) & 255
        rows.append(row)
        above = row
    return width, height, lambda x, y: tuple(rows[y][x * size : x * size + 3])


def picture(client, args):
    """A screenshot as (width, height, pixel function, text), or its error."""
    result, _ = client.call("browser_screenshot", args, 90)
    text = next((c["text"] for c in result["content"] if c["type"] == "text"), "")
    images = [c["data"] for c in result["content"] if c["type"] == "image"]
    if result.get("isError") or not images:
        return None, None, None, text
    return (*png_pixels(base64.b64decode(images[0])), text)


def reasons(report):
    return [f["reason"] for f in report.get("failures", [])]


def clear_log(client, tab):
    run(client, tab, [{"id": "clear", "steps": [{"op": "click", "target": {"selector": "#clear"}}], "expect": {"target": {"selector": "#log"}, "equals": ""}}])


def page_saw(client, tab, needles):
    """The needles the page's event log does not contain (the log is read as text)."""
    items = [{"id": n, "expect": {"target": {"role": "log", "name": "이벤트 기록"}, "contains": n}} for n in needles]
    report, _ = run(client, tab, items, settleMs=500)
    return [f["id"] for f in report.get("failures", [])]


def ref_of(text, role, name):
    for line in text.splitlines():
        stripped = line.strip()
        if stripped.startswith(f'- {role} "{name}"') and "[ref=" in stripped:
            return stripped.split("[ref=", 1)[1].split("]", 1)[0]
    return None


# --------------------------------------------------------------------------- scenarios


def scenario_connect(c, client):
    deadline = time.monotonic() + 45
    tab = None
    last = None
    while time.monotonic() < deadline:
        data, is_error = tool(client, "browser_tabs", {})
        last = data
        if not is_error:
            for t in data["tabs"]:
                if t["title"] == "Media tester":
                    tab = t
            if tab:
                break
        time.sleep(0.5)
    c.check("the extension connects and browser_tabs lists the fixture page", tab is not None, str(last)[:300])
    if not tab:
        return None
    c.check("a tab lists its id, title, url, active flag and window", {"tab", "title", "url", "active", "window"} <= set(tab), str(tab))
    data, _ = tool(client, "browser_tabs", {"query": "MEDIA"})
    c.check("browser_tabs filters by a case-insensitive part of the title", [t["tab"] for t in data["tabs"]] == [tab["tab"]], str(data))
    data, _ = tool(client, "browser_tabs", {"query": "no such page anywhere"})
    c.check("browser_tabs returns nothing for a query that matches no tab", data["tabs"] == [], str(data))
    return tab["tab"]


def scenario_observe(c, client, tab):
    text = tree(client, tab)
    c.check("observe prints the page as role/name/ref lines", '- button "이미지·영상 열기" [ref=b' in text and '- heading "Media tester"' in text, text[:600])
    c.check("observe shows states and values", '- button "원본"' in text and "(pressed)" in text and '- spinbutton "재생 시각(초)"' in text and ': "0"' in text, text[:900])
    c.check("observe never shows the value or length of a password field", "hunter2" not in text and "•" not in text and 'securetextfield "비밀번호"' in text, text[:900])
    c.check("observe leaves out wrappers and repeated text", "generic" not in text and "inlinetextbox" not in text.lower(), text[:900])
    again = tree(client, tab, diff=True)
    same = tree(client, tab, diff=True)
    c.check("observe diff reports no changes on an unchanged page", "no changes" in same, same[:300])


def scenario_media_workflow(c, client, tab, clip):
    plan = [
        {
            "id": "open-file",
            "steps": [{"op": "setFiles", "target": {"role": "button", "name": "이미지·영상 열기"}, "files": [clip["tilde"]]}],
            "expect": {"target": {"selector": "#status"}, "contains": "열린 파일: clip.mp4"},
        },
        {
            "id": "preview-mode",
            "steps": [{"op": "click", "target": {"role": "button", "name": "제거 결과"}}],
            "expect": {"target": {"role": "button", "name": "제거 결과"}, "state": "pressed"},
        },
        {
            "id": "seek",
            "steps": [{"op": "fill", "target": {"role": "spinbutton", "name": "재생 시각(초)"}, "value": 12}],
            "expect": {"target": {"role": "spinbutton", "name": "재생 시각(초)"}, "equals": "12"},
        },
    ]
    clear_log(client, tab)
    started = time.monotonic()
    report, is_error = run(client, tab, plan)
    elapsed = time.monotonic() - started
    c.check("open file, preview mode and seek run in one browser_run call", report.get("done") == 3 and not report.get("failures") and not is_error, json.dumps(report, ensure_ascii=False)[:600])
    log(f"        one call, {report.get('ms')} ms inside the server, {elapsed * 1000:.0f} ms round trip")
    missing = page_saw(client, tab, ["open-click", f"file:clip.mp4:{clip['size']}", "mode:m-removed", "t-input:12", "t-change:12"])
    c.check("the page saw the click, the chosen file (a path with ~ was expanded), the mode button and the number field's input and change", not missing, f"missing {missing}")
    text = tree(client, tab)
    c.check("the toggled button reads as pressed and the other as not", re.search(r'button "제거 결과" \[ref=b\d+\] \(pressed\)', text) is not None and not re.search(r'button "원본" \[ref=b\d+\] \(pressed\)', text), text[:900])


def scenario_fields(c, client, tab):
    plan = [
        {"id": "memo", "steps": [{"op": "fill", "target": {"role": "textbox", "name": "메모"}, "value": "안녕"}], "expect": {"target": {"role": "textbox", "name": "메모"}, "equals": "안녕"}},
        {"id": "append", "steps": [{"op": "type", "target": {"role": "textbox", "name": "메모"}, "text": " 하세요"}], "expect": {"target": {"role": "textbox", "name": "메모"}, "equals": "안녕 하세요"}},
        {"id": "enter", "steps": [{"op": "key", "target": {"role": "textbox", "name": "메모"}, "key": "Enter"}]},
        {"id": "replace", "steps": [{"op": "fill", "target": {"role": "textbox", "name": "메모"}, "value": "새 값"}], "expect": {"target": {"role": "textbox", "name": "메모"}, "equals": "새 값"}},
        {"id": "clear", "steps": [{"op": "fill", "target": {"role": "textbox", "name": "메모"}, "value": ""}], "expect": {"target": {"role": "textbox", "name": "메모"}, "equals": ""}},
        {"id": "textarea", "steps": [{"op": "fill", "target": {"selector": "#desc"}, "value": "첫 줄\n둘째 줄"}], "expect": {"target": {"selector": "#desc"}, "pattern": "^첫 줄\\n둘째 줄$"}},
        {"id": "editable", "steps": [{"op": "fill", "target": {"role": "textbox", "name": "편집기"}, "value": "편집 가능"}], "expect": {"target": {"role": "textbox", "name": "편집기"}, "contains": "편집 가능"}},
        {"id": "decimal", "steps": [{"op": "fill", "target": {"role": "spinbutton", "name": "재생 시각(초)"}, "value": "7.5"}], "expect": {"target": {"role": "spinbutton", "name": "재생 시각(초)"}, "equals": "7.5"}},
        {"id": "select-label", "steps": [{"op": "select", "target": {"role": "combobox", "name": "해상도"}, "label": "1080p"}], "expect": {"target": {"role": "combobox", "name": "해상도"}, "equals": "1080p"}},
        {"id": "select-index", "steps": [{"op": "select", "target": {"selector": "#res"}, "index": 2}], "expect": {"target": {"role": "combobox", "name": "해상도"}, "equals": "4K"}},
        {"id": "select-value", "steps": [{"op": "select", "target": {"selector": "#res"}, "value": "720"}], "expect": {"target": {"role": "combobox", "name": "해상도"}, "equals": "720p"}},
        {"id": "checkbox", "steps": [{"op": "click", "target": {"role": "checkbox", "name": "자동 재생"}}], "expect": {"target": {"role": "checkbox", "name": "자동 재생"}, "state": "checked"}},
        {"id": "scroll", "steps": [{"op": "click", "target": {"role": "button", "name": "맨 아래 버튼"}}]},
    ]
    clear_log(client, tab)
    report, is_error = run(client, tab, plan)
    c.check("fill, type, key, select and click work on fields, a textarea, an editable element and a select", report.get("done") == len(plan) and not report.get("failures"), json.dumps(report, ensure_ascii=False)[:900])
    for needle, what in [
        ("memo-input:안녕", "fill fires input"),
        ("memo-change:안녕", "fill fires change"),
        ("memo-input:안녕 하세요", "type appends at the end"),
        ("memo-enter", "key Enter reaches the field"),
        ("desc-input:첫 줄\n둘째 줄", "a textarea takes a multi-line value"),
        ("editor-input:편집 가능", "an editable element takes text"),
        ("res-change:1080", "select by label"),
        ("res-change:2160", "select by index"),
        ("res-change:720", "select by value"),
        ("auto-change:true", "a checkbox click"),
        ("bottom-click", "a button far below the fold is scrolled to and clicked"),
    ]:
        c.check(f"the page saw it: {what}", not page_saw(client, tab, [needle]), needle)


def scenario_refs(c, client, tab):
    text = tree(client, tab)
    removed, original = ref_of(text, "button", "제거 결과"), ref_of(text, "button", "원본")
    c.check("observe gives refs for buttons", removed is not None and original is not None, text[:500])
    report, _ = run(
        client,
        tab,
        [
            {"id": "by-ref", "steps": [{"op": "click", "target": original}], "expect": {"target": original, "state": "pressed"}},
            {"id": "by-ref-object", "steps": [{"op": "click", "target": {"ref": removed}}], "expect": {"target": {"ref": removed}, "state": "pressed"}},
        ],
    )
    c.check("refs from browser_observe work in a later browser_run", report.get("done") == 2 and not report.get("failures"), json.dumps(report, ensure_ascii=False)[:600])


def scenario_selectors(c, client, tab, clip):
    report, _ = run(
        client,
        tab,
        [
            {"id": "hidden-input", "steps": [{"op": "setFiles", "target": {"selector": "input[type=file]"}, "files": [clip["absolute"]]}], "expect": {"target": {"selector": "#status"}, "contains": "clip.mp4"}},
            {"id": "number", "steps": [{"op": "fill", "target": {"selector": "#t"}, "value": 3}], "expect": {"target": {"selector": "#t"}, "equals": "3"}},
        ],
    )
    c.check("a CSS selector reaches a hidden file input and a number field", report.get("done") == 2 and not report.get("failures"), json.dumps(report, ensure_ascii=False)[:600])
    report, _ = run(client, tab, [{"id": "many", "steps": [{"op": "click", "target": {"selector": "button"}}]}, {"id": "none", "steps": [{"op": "click", "target": {"selector": "#nothing"}}]}])
    c.check("a selector that matches several elements or none fails the item", reasons(report) == ["ambiguous", "not_found"], json.dumps(report, ensure_ascii=False)[:600])


def scenario_failures(c, client, tab):
    clear_log(client, tab)
    before = tree(client, tab)
    plan = [
        {"id": "disabled", "steps": [{"op": "click", "target": {"role": "button", "name": "비활성 버튼"}}]},
        {"id": "covered", "steps": [{"op": "click", "target": {"role": "button", "name": "가려진 버튼"}}]},
        {"id": "password", "steps": [{"op": "fill", "target": {"role": "password", "name": "비밀번호"}, "value": "x"}]},
        {"id": "password-read", "expect": {"target": {"role": "securetextfield", "name": "비밀번호"}, "equals": "hunter2"}},
        {"id": "missing", "steps": [{"op": "click", "target": {"role": "button", "name": "없는 버튼"}}]},
        {"id": "ambiguous", "steps": [{"op": "click", "target": {"role": "button"}}]},
        {"id": "wrong-number", "steps": [{"op": "fill", "target": {"selector": "#t"}, "value": 5}], "expect": {"target": {"selector": "#t"}, "equals": "6"}},
        {"id": "never-pressed", "steps": [{"op": "wait", "until": {"target": {"role": "checkbox", "name": "자동 재생"}, "state": "unchecked"}, "timeoutMs": 150}]},
        {"id": "bad-option", "steps": [{"op": "select", "target": {"selector": "#res"}, "label": "없는 해상도"}]},
        {"id": "not-a-select", "steps": [{"op": "select", "target": {"selector": "#t"}, "value": "1"}]},
    ]
    report, is_error = run(client, tab, plan, settleMs=300)
    got = {f["id"]: f for f in report.get("failures", [])}
    for item_id, reason in [
        ("disabled", "disabled"),
        ("covered", "obscured"),
        ("password", "secure_field"),
        ("password-read", "secure_field"),
        ("missing", "not_found"),
        ("ambiguous", "ambiguous"),
        ("wrong-number", "expect_mismatch"),
        ("never-pressed", "wait_timeout"),
        ("bad-option", "option_not_found"),
        ("not-a-select", "action_unsupported"),
    ]:
        c.check(f"failure '{item_id}' is reported as {reason}", got.get(item_id, {}).get("reason") == reason, json.dumps(got.get(item_id), ensure_ascii=False))
    wrong = got.get("wrong-number", {})
    c.check("a failed expectation reports expected and actual", wrong.get("expected") == "6" and wrong.get("actual") == "5", json.dumps(wrong, ensure_ascii=False))
    c.check("the covered button was not clicked", page_saw(client, tab, ["covered-click"]) == ["covered-click"])
    c.check("nothing was typed into the password field", page_saw(client, tab, ["pw-input"]) == ["pw-input"])
    text = tree(client, tab)
    c.check("the password value never shows in the tree", "hunter2" not in text and "•" not in text, text[:300])


def scenario_waits(c, client, tab):
    report, _ = run(
        client,
        tab,
        [
            {
                "id": "toast",
                "steps": [
                    {"op": "click", "target": {"role": "button", "name": "저장"}},
                    {"op": "wait", "until": {"target": {"role": "alert"}, "contains": "저장됨"}, "timeoutMs": 3000},
                    {"op": "wait", "until": {"target": {"role": "alert"}, "state": "gone"}, "timeoutMs": 3000},
                ],
            }
        ],
    )
    c.check("a plan waits for a message to appear and to go away", report.get("done") == 1 and not report.get("failures"), json.dumps(report, ensure_ascii=False)[:600])


def scenario_page_reports(c, client, chrome, base_url):
    # A page of its own that the shared client has never read.
    target = chrome.open_tab(f"{base_url}/browser_report_page.html")
    deadline, data, page = time.monotonic() + 15, {"tabs": []}, ""
    while time.monotonic() < deadline and "[ref=" not in page:
        data, page, _ = with_page(client, "browser_tabs", {"query": "Report page"})
        time.sleep(0.3)
    if not c.check("a query that leaves one tab also returns its tree", "[ref=" in page and '- button "목록 바꾸기"' in page, page[:400]):
        return
    c.check("the page listed with the tabs is kept to 16 KiB and says what it leaves out", len(page.encode()) <= 16 * 1024 and "more children not shown" in page, f"{len(page.encode())} bytes")
    tab = data["tabs"][0]["tab"]

    def go(*steps):
        started = time.monotonic()
        report, page, _ = with_page(client, "browser_run", {"tab": tab, "items": [{"id": "x", "steps": list(steps)}]})
        return report, page, (time.monotonic() - started) * 1000 - report.get("ms", 0)

    def click(name):
        return {"op": "click", "target": {"role": "button", "name": name}}

    found = tree(client, tab, query="주문 137")
    c.check("a query finds a row the listing leaves out, with its button", "주문 137" not in page and "around 1 match for" in found and '- cell "고객 137"' in found and '- button "수정"' in found and "주문 136" not in found, found[:400])
    ref = ref_of(found, "button", "수정")
    report, _, _ = go({"op": "click", "target": {"ref": ref}})
    c.check("a ref from a query works in a run", report["done"] == 1, json.dumps(report, ensure_ascii=False))
    report, page, extra = go(click("대화상자 열기"))
    log(f"        reading the page took {extra:.0f} ms more than the run")
    c.check("a dialog that hides a long table: the new dialog is listed within 8 KiB", report["done"] == 1 and "+ dialog" in page and '+ button "닫기"' in page and len(page.encode()) < 9 * 1024, f"{len(page.encode())} bytes: {page[:300]}")
    ref = ref_of(page.replace("+ ", "- "), "button", "닫기")
    report, page, _ = go({"op": "click", "target": {"ref": ref}})
    c.check("a ref from a run's page works in the next run", report["done"] == 1, json.dumps(report, ensure_ascii=False))
    c.check("a message at the end of a page that came back is not cut off", "대화상자를 닫았습니다" in page and len(page.encode()) < 9 * 1024, page[-400:])
    c.check("what is new comes before the table that is back", page.find("대화상자를 닫았습니다") < page.find("+ table"), page[:400])
    report, page, _ = go(click("늦게 바꾸기"))
    c.check("a change that takes a moment is in the page", "+ statictext \"늦은 결과\"" in page, page[:400])
    report, page, _ = go(click("없는 단추"))
    c.check("a failed item still comes with the page", reasons(report) == ["not_found"] and "no changes" in page, page[:300])
    report, page, extra = go(click("계속 바꾸기"))
    c.check("a page that never stops changing is reported after about a second", "still be loading or changing" in page and 800 < extra < 3000, f"{extra:.0f} ms: {page[-200:]}")
    report, page, _ = go(click("다른 페이지로"))
    c.check("a run that leaves the page lists the new one", "the tab shows a new page" in page and '- heading "Media tester"' in page and "목록 바꾸기" not in page and "hunter2" not in page and "•" not in page, page[:400])
    report, page, _ = go({"op": "type", "target": {"selector": "#memo"}, "text": "a"})
    c.check("the next run compares with the new page", "~ textbox \"메모\"" in page, page[:400])
    try:
        chrome.close_tab(target["id"])
    except OSError:
        pass
    target = chrome.open_tab(f"{base_url}/browser_report_page.html?vault")
    time.sleep(1)
    data, _, _ = with_page(client, "browser_tabs", {"query": "?vault"})
    tab = data["tabs"][0]["tab"]
    report, page, is_error = with_page(client, "browser_run", {"tab": tab, "items": [
        {"id": "leave", "steps": [click("금고로"), {"op": "wait", "ms": 1000}, {"op": "fill", "target": {"selector": "#memo"}, "value": "x"}]},
        {"id": "next", "steps": [click("원본")]},
    ]})
    arrived = [t["url"] for t in chrome.targets() if t["id"] == target["id"]]
    c.check("the tab did move to the password manager's address", arrived and arrived[0].startswith("http://vault.enpass.io:"), str(arrived))
    c.check("a run whose tab moves to a password manager stops before the next step", is_error and report.get("stopped") == {"reason": "forbidden_tab", "item": "leave", "step": 2} and report["notRun"] == 2 and not page, f"{report} {page[:200]}")
    chrome.close_tab(target["id"])
    target = chrome.open_tab(f"{base_url}/browser_report_page.html?closing")
    time.sleep(1)
    data, _, _ = with_page(client, "browser_tabs", {"query": "?closing"})
    tab = data["tabs"][0]["tab"]
    report, page, _ = go(click("탭 닫기"))
    c.check("a tab that closes itself: the run stands or is halted, and says so", (report["done"] == 1 and "page not read after the run" in page) or report.get("stopped", {}).get("reason") == "tab_closed", f"{report} {page[:200]}")


def scenario_concurrency(c, client, tab, second):
    result = {}

    def slow():
        result["slow"] = run(client, tab, [{"id": "slow", "steps": [{"op": "wait", "ms": 1500}, {"op": "fill", "target": {"selector": "#t"}, "value": 41}]}])

    thread = threading.Thread(target=slow)
    thread.start()
    time.sleep(0.5)
    started = time.monotonic()
    report, _ = run(second, tab, [{"id": "quick", "steps": [{"op": "fill", "target": {"selector": "#t"}, "value": 42}], "expect": {"target": {"selector": "#t"}, "equals": "42"}}])
    waited = time.monotonic() - started
    thread.join()
    slow_report, _ = result["slow"]
    c.check("two MCP servers on one tab are serialized: the second waits for the first", waited > 0.8 and report.get("done") == 1 and slow_report.get("done") == 1, f"waited {waited:.2f}s {report} {slow_report}")


def scenario_tab_closed(c, client, chrome, page_url):
    target = chrome.open_tab(page_url)
    time.sleep(1.0)
    tab, deadline = None, time.monotonic() + 15
    while time.monotonic() < deadline and tab is None:
        data, _ = tool(client, "browser_tabs", {})
        extra = [t for t in data["tabs"] if t["title"] == "Media tester"]
        if len(extra) >= 2:
            tab = max(extra, key=lambda t: t["tab"])["tab"]
        time.sleep(0.3)
    if tab is None:
        c.check("a second page tab is listed", False)
        return
    holder = {}

    def long_run():
        holder["r"] = run(client, tab, [{"id": "long", "steps": [{"op": "wait", "ms": 20000}]}, {"id": "next"}])

    thread = threading.Thread(target=long_run)
    thread.start()
    time.sleep(1.0)
    started = time.monotonic()
    chrome.close_tab(target["id"])
    thread.join(timeout=30)
    report, is_error = holder.get("r", ({}, False))
    c.check("closing the tab under a running plan stops it as tab_closed", report.get("stopped", {}).get("reason") == "tab_closed" and is_error, json.dumps(report, ensure_ascii=False)[:400])
    c.check("the stop comes promptly", time.monotonic() - started < 6, f"{time.monotonic() - started:.1f}s")


def scenario_restricted(c, client, chrome):
    target = chrome.open_tab("chrome://version")
    time.sleep(1.0)
    data, _ = tool(client, "browser_tabs", {"query": "chrome://version"})
    ids = [t["tab"] for t in data["tabs"]]
    c.check("a chrome:// tab is listed", len(ids) >= 1, str(data))
    if ids:
        out, is_error = tool(client, "browser_observe", {"tab": ids[0]})
        c.check("a chrome:// tab is refused as restricted", is_error and out.get("error") == "restricted_tab", str(out)[:400])
        out, is_error = tool(client, "browser_run", {"tab": ids[0], "items": [{"steps": [{"op": "activate"}]}]})
        c.check("browser_run refuses it too", is_error and out.get("error") == "restricted_tab", str(out)[:400])
    try:
        chrome.close_tab(target["id"])
    except OSError:
        pass


def scenario_big_page(c, client, chrome, base_url):
    target = chrome.open_tab(f"{base_url}/browser_big_page.html")
    tab, deadline = None, time.monotonic() + 15
    while time.monotonic() < deadline and tab is None:
        data, _ = tool(client, "browser_tabs", {"query": "Big page"})
        if data["tabs"]:
            tab = data["tabs"][0]["tab"]
        time.sleep(0.3)
    if tab is None:
        c.check("the big page is listed", False)
        return
    time.sleep(1.0)
    started = time.monotonic()
    text, is_error = tool(client, "browser_observe", {"tab": tab})
    took = time.monotonic() - started
    lines = text.count("\n")
    c.check("a list of 7000 buttons is shown in part, with a note and no more than 800 lines", not is_error and "more children not shown" in text and "no node lists more than" in text and 100 < lines <= 820, f"{lines} lines: {text[:200]}")
    c.check("observing the whole page of 7000 buttons takes a few seconds at most", took < 10, f"{took:.1f}s")
    c.check("the extension says when the page has more nodes than it reads", "more nodes than the relay reads" in text, text[-300:])
    started = time.monotonic()
    report, _ = run(client, tab, [{"id": "item", "steps": [{"op": "click", "target": {"role": "button", "name": "Item 1500"}}], "expect": {"target": {"selector": "#clicked"}, "contains": "clicked item 1500"}}])
    c.check("a button among thousands is found by role and name and clicked", report.get("done") == 1, json.dumps(report)[:400])
    log(f"        {time.monotonic() - started:.2f} s for the whole plan")
    report, _ = run(client, tab, [{"id": "beyond", "steps": [{"op": "click", "target": {"role": "button", "name": "Item 6999"}}]}])
    got = report.get("failures", [{}])[0]
    c.check("a button beyond the part of the page that is read is not_found with a hint", got.get("reason") == "not_found" and "more nodes" in got.get("detail", ""), json.dumps(report)[:400])
    try:
        chrome.close_tab(target["id"])
    except OSError:
        pass


def scenario_new_tab(c, client, chrome, base_url):
    front = chrome.open_tab(f"{base_url}/browser_shot_page.html?front")
    time.sleep(1)
    chrome.evaluate(front, "seen.length = 0")
    plan = {"stopOnMismatch": True, "items": [
        {"id": "1 fill", "steps": [
            {"op": "wait", "until": {"target": {"selector": "#memo"}, "state": "exists"}, "timeoutMs": 10000},
            {"op": "fill", "target": {"selector": "#memo"}, "value": "$${name}"}],
            "expect": {"target": {"selector": "#memo"}, "equals": "$${name}"}},
        {"id": "2 click", "steps": [
            {"op": "wait", "until": {"target": {"role": "button", "name": "제거 결과"}, "state": "exists"}, "timeoutMs": 10000},
            {"op": "click", "target": {"role": "button", "name": "제거 결과"}}],
            "expect": {"target": {"role": "button", "name": "제거 결과"}, "state": "pressed"}}]}
    started = time.monotonic()
    report, page, _ = with_page(client, "browser_run", {"url": f"{base_url}/browser_page.html?new", **plan})
    log(f"        {time.monotonic() - started:.2f} s from the call to the page after the plan")
    c.check("a plan with a url opens the page and runs there", report.get("done") == 2 and report.get("url", "").endswith("?new"), json.dumps(report, ensure_ascii=False)[:400])
    c.check("the new page is listed in full", '- button "원본" [ref=b' in page and "${name}" in page, page[:300])
    data, _ = tool(client, "browser_tabs", {})
    active = {t["tab"]: t["active"] for t in data["tabs"]}
    c.check("the new tab is behind the user's tab", active.get(report.get("tab")) is False, str(data)[:400])
    c.check("the user's tab kept the focus and saw nothing", chrome.evaluate(front, "document.visibilityState + seen.join()") == "visible", str(chrome.evaluate(front, "seen.join()")))
    again, _ = run(client, report["tab"], [{"id": "on", "steps": [{"op": "click", "target": {"role": "button", "name": "원본"}}]}])
    c.check("the next run goes on in the tab the result names", again.get("done") == 1, str(again)[:300])

    report, page, _ = with_page(client, "browser_run", {"url": f"{base_url}/browser_page.html?empty", "items": []})
    c.check("an empty plan opens and lists the page", report.get("total") == 0 and "[ref=b" in page, f"{report} {page[:200]}")
    report, page, _ = with_page(client, "browser_run", {"url": f"{base_url}/browser_page.html?fails", "stopOnMismatch": True, "items": [{"id": 1, "steps": [{"op": "click", "target": {"selector": "#nope"}}]}, {"id": 2}]})
    data, _ = tool(client, "browser_tabs", {"query": "?fails"})
    c.check("a plan that fails leaves its tab open", reasons(report) == ["not_found"] and [t["tab"] for t in data["tabs"]] == [report["tab"]], f"{report} {data}"[:400])
    report, page, _ = with_page(client, "browser_run", {"url": "http://127.0.0.1:1/", "items": []})
    c.check("a page that does not load shows Chrome's error page", "ERR_" in page, f"{report} {page[:400]}")

    count = len(chrome.targets())
    for url, code in [
        ("https://vault.bitwarden.com/", "forbidden_tab"),
        ("https://vault%2Ebitwarden.com/", "forbidden_tab"),
        ("https://ｖault。bitwarden.com./", "forbidden_tab"),
        ("https://user:pw@example.com/", "invalid_arguments"),
        ("https:///user@example.com/", "invalid_arguments"),
        ("file:///etc/hostname", "invalid_arguments"),
        ("https://chromewebstore.google.com/", "restricted_tab"),
    ]:
        out, is_error = tool(client, "browser_run", {"url": url, "items": []})
        c.check(f"{url} is refused as {code}", is_error and out.get("error") == code, str(out)[:300])
    c.check("nothing was opened for a refused url", len(chrome.targets()) == count)
    out, is_error = tool(client, "browser_run", {"url": f"{base_url}/browser_shot_page.html?vault", "items": [{"steps": [{"op": "wait", "ms": 1500}, {"op": "click", "target": {"selector": "#m-orig"}}]}]})
    stopped = out.get("error") == "forbidden_tab" or out.get("stopped", {}).get("reason") == "forbidden_tab"
    c.check("a page that leads to a password manager is not operated", is_error and stopped, str(out)[:300])
    chrome.close_tab(front["id"])


def scenario_own_tabs(c, client, second, chrome, base_url):
    page_url = f"{base_url}/browser_own_page.html"
    front = chrome.open_tab(f"{base_url}/browser_shot_page.html?owner-front")

    def tabs(client=client):
        data, _ = tool(client, "browser_tabs", {})
        return {t["tab"]: t for t in data["tabs"]}

    def current(mode):
        return next(t for t in chrome.targets() if t["url"] == f"{page_url}?{mode}")

    def open_page(mode, **params):
        report, tree, _ = with_page(client, "browser_run", {"url": f"{page_url}?{mode}", "items": [], **params})
        c.check(f"the tool opened {mode}", f"Owned page {mode}" in tree, f"{report} {tree[:150]}")
        return report["tab"]

    def type_draft(tab):
        report, _ = run(client, tab, [{"steps": [{"op": "type", "target": {"selector": "#draft"}, "text": "my draft"}]}])
        c.check("the tool typed the draft", report.get("done") == 1, str(report))

    def refuse_close(tab):
        report, _ = tool(client, "browser_run", {"tab": tab, "close": True, "items": []})
        return report.get("closed") is False and report.get("notClosed") == "unsaved_changes"

    try:
        deadline = time.monotonic() + 5
        while chrome.evaluate(front, "typeof seen === 'undefined'") and time.monotonic() < deadline:
            time.sleep(0.02)
        chrome.evaluate(front, "seen.length = 0")
        baseline = tabs()
        user_tab = next(i for i, t in baseline.items() if t["url"].endswith("?owner-front"))
        for change in ({"url": f"{page_url}?denied"}, {"close": True}):
            out, error = tool(client, "browser_run", {"tab": user_tab, "items": [{"steps": [{"op": "click", "target": {"selector": "#m-orig"}}]}], **change})
            c.check(f"a user tab refuses {next(iter(change))} before running an item", error and out.get("error") == "not_own_tab", str(out))
        after = tabs()
        c.check("the user tab and its page were unchanged", after.keys() == baseline.keys()
                and after[user_tab] == baseline[user_tab] and chrome.evaluate(front, "seen.length") == 0)

        tab = open_page("first")
        c.check("the tab is owned by this session only in its opener's list",
                tabs()[tab].get("openedBy") == "this session" and tabs(second)[tab].get("openedBy") == "another session")
        tip, _ = tool(client, "browser_run", {"url": f"{page_url}?extra", "items": [], "close": True})
        c.check("opening another tab reports the earlier tab and can close the new one", tab in tip.get("openTabs", []) and tip.get("closed") is True, str(tip))

        report, tree, _ = with_page(client, "browser_run", {"tab": tab, "url": f"{page_url}?first#new", "items": [
            {"expect": {"target": {"selector": "#anchor"}, "equals": "#new"}},
        ]})
        c.check("hash-only navigation finishes in the same tab and returns the whole tree",
                report.get("tab") == tab and report.get("done") == 1 and report.get("url", "").endswith("#new")
                and not report.get("loading") and 'heading "Owned page first"' in tree, str(report))

        started = time.monotonic()
        report, tree, _ = with_page(client, "browser_run", {"tab": tab, "url": f"{page_url}?slow", "settleMs": 0, "items": [
            {"expect": {"target": {"selector": "#page"}, "equals": "Owned page slow"}},
        ]})
        c.check("a slow response cannot run the plan against the old page",
                report.get("tab") == tab and report.get("done") == 1 and report.get("url", "").endswith("?slow")
                and time.monotonic() - started >= 0.75 and 'heading "Owned page slow"' in tree, str(report))

        report, tree, _ = with_page(client, "browser_run", {"tab": tab, "url": f"{page_url}?third", "close": True, "items": [
            {"steps": [{"op": "fill", "target": {"selector": "#draft"}, "value": "before closing"}]},
        ]})
        c.check("the third page is read before the same tab is closed", report.get("tab") == tab and report.get("closed") is True
                and report.get("done") == 1 and 'heading "Owned page third"' in tree and "before closing" in tree, str(report))
        after = tabs()
        c.check("reusing and closing returns the tab count and active tab to their starting values",
                after.keys() == baseline.keys() and after[user_tab]["active"])

        tab = open_page("unreachable")
        out, error = tool(client, "browser_run", {"tab": tab, "url": "http://127.0.0.1:1/", "items": []})
        c.check("an address that cannot be reached is reported", error and out.get("error") == "navigation_failed", str(out))
        report, tree, _ = with_page(client, "browser_run", {"tab": tab, "url": f"{page_url}?recovered", "items": []})
        c.check("the tab can go on from Chrome's error page", "Owned page recovered" in tree, str(report))
        tool(client, "browser_run", {"tab": tab, "url": "http://127.0.0.1:1/", "items": []})
        out, _ = tool(client, "browser_run", {"tab": tab, "close": True, "items": []})
        c.check("a tab on Chrome's error page can be closed", out.get("closed") is True, str(out))

        for mode in ("property", "prevent", "return"):
            tab = open_page(mode)
            page = current(mode)
            type_draft(tab)
            out, error = tool(client, "browser_run", {"tab": tab, "url": f"{page_url}?denied", "items": []})
            c.check(f"{mode} refuses navigation with unsaved changes", error and out.get("error") == "unsaved_changes", str(out))
            c.check(f"{mode} refuses closing with unsaved changes", refuse_close(tab))
            no_dialog = chrome.cdp(page["webSocketDebuggerUrl"], "Page.handleJavaScriptDialog", accept=False)
            c.check(f"{mode} leaves the draft, no dialog and the user tab active",
                    chrome.evaluate(page, "draft.value") == "my draft"
                    and "No dialog" in no_dialog.get("error", {}).get("message", "")
                    and tabs()[user_tab]["active"], str(no_dialog))
            chrome.evaluate(page, "draft.value = ''")
            out, _ = tool(client, "browser_run", {"tab": tab, "close": True, "items": []})
            c.check(f"{mode} closes once there is no unsaved draft", out.get("closed") is True, str(out))

        tab = open_page("allow")
        type_draft(tab)
        out, _ = tool(client, "browser_run", {"tab": tab, "url": f"{page_url}?allow-next", "items": []})
        c.check("an activated page with a nonblocking listener navigates", out.get("url", "").endswith("?allow-next"), str(out))
        type_draft(tab)
        out, _ = tool(client, "browser_run", {"tab": tab, "close": True, "items": []})
        c.check("an activated page with a nonblocking listener closes", out.get("closed") is True, str(out))

        tab = open_page("read")
        c.check("reading a page does not grant sticky activation", not chrome.evaluate(current("read"), "navigator.userActivation.hasBeenActive"))
        out, _ = tool(client, "browser_run", {"tab": tab, "close": True, "items": []})
        c.check("a read-only visit can close despite a blocking listener", out.get("closed") is True, str(out))

        tab = open_page("trusted")
        page = current("trusted")
        type_draft(tab)
        out, error = tool(client, "browser_run", {"tab": tab, "url": f"{page_url}?denied", "items": []})
        c.check("a native beforeunload dialog is cancelled during navigation", error and out.get("error") == "unsaved_changes", str(out))
        c.check("a native beforeunload dialog is cancelled during closing", refuse_close(tab))
        no_dialog = chrome.cdp(page["webSocketDebuggerUrl"], "Page.handleJavaScriptDialog", accept=False)
        c.check("the native dialog is gone and the draft is intact", chrome.evaluate(page, "draft.value") == "my draft"
                and "No dialog" in no_dialog.get("error", {}).get("message", ""), str(no_dialog))
        chrome.evaluate(page, "draft.value = ''")
        chrome.cdp(front["webSocketDebuggerUrl"], "Page.bringToFront")
        out, _ = tool(client, "browser_run", {"tab": tab, "close": True, "items": []})
        c.check("the native-dialog fixture tab closes after clearing its draft", out.get("closed") is True, str(out))

        tab = open_page("worker")
        worker = next(t for t in chrome.targets() if t["type"] == "service_worker" and t["url"].endswith("/background.js"))
        stopped = chrome.cdp(chrome.browser_socket(), "Target.closeTarget", targetId=worker["id"])
        if not stopped.get("success"):
            stopped = chrome.cdp(front["webSocketDebuggerUrl"], "ServiceWorker.stopAllWorkers")
        deadline = time.monotonic() + 35
        restarted = False
        while time.monotonic() < deadline:
            workers = [t for t in chrome.targets() if t["url"] == worker["url"] and t["id"] != worker["id"]]
            if workers:
                restarted = True
                break
            time.sleep(0.25)
        c.check("CDP can restart the extension service worker", restarted, str(stopped))
        # The new worker still has to connect to its host.
        while tool(client, "browser_tabs", {})[1] and time.monotonic() < deadline:
            time.sleep(0.25)
        c.check("the tab's ownership survives the service worker restart", tabs().get(tab, {}).get("openedBy") == "this session")
        out, _ = tool(second, "browser_run", {"tab": tab, "close": True, "items": []})
        c.check("another session can close an owned tab after the restart", out.get("closed") is True, str(out))
    finally:
        chrome.close_tab(front["id"])


def scenario_screenshot(c, client, chrome, base_url, work):
    def near(got, want):
        return got is not None and all(abs(a - b) <= 3 for a, b in zip(got, want))

    behind = chrome.open_tab(f"{base_url}/browser_shot_page.html?behind")
    front = chrome.open_tab(f"{base_url}/browser_shot_page.html?front")
    time.sleep(1)
    chrome.evaluate(front, "seen.length = 0")
    for name, target in [("a tab behind others", behind), ("the tab in front", front)]:
        query = "?behind" if target is behind else "?front"
        size = chrome.evaluate(target, "[innerWidth, innerHeight]")
        width, height, pixel, text = picture(client, {"tab": query, "maxWidth": 3840, "maxHeight": 2400})
        # Chrome's "debugging" bar takes some height while the debugger is on the tab.
        c.check(f"{name}: the picture is what its window shows", width == size[0] and size[1] - 80 <= height <= size[1] and near(pixel(width // 2, height // 2), (0, 0, 255)), f"{width}x{height} of {size}: {text[:300]}")
    c.check("a picture of either tab is nothing the front page notices", chrome.evaluate(front, "document.visibilityState + seen.join()") == "visible", str(chrome.evaluate(front, "seen.join()")))
    c.check("the tab behind stays behind", chrome.evaluate(behind, "document.visibilityState") == "hidden")

    slowest, wrong = 0, []
    for i in range(12):
        color = (0, 20 * i, 255 - 20 * i)
        chrome.evaluate(behind, f"document.querySelector('.screen').style.background = 'rgb{color}'")
        started = time.monotonic()
        width, height, pixel, text = picture(client, {"tab": "?behind" if i % 3 else "?front"})
        slowest = max(slowest, time.monotonic() - started)
        if width is None or not near(pixel(width // 2, height // 2), color if i % 3 else (0, 0, 255)):
            wrong.append(f"{i}: {text[:120]}")
    log(f"        {slowest:.2f} s for the slowest of 12 pictures")
    c.check("pictures of a tab behind others come every time, quickly and up to date", not wrong and slowest < 3, f"{slowest:.1f} s {wrong}")
    size = chrome.evaluate(behind, "[innerWidth, innerHeight]")
    started = time.monotonic()
    width, height, pixel, text = picture(client, {"tab": "?behind", "target": {"role": "button", "name": "빨간 상자"}})
    log(f"        {time.monotonic() - started:.2f} s for an element")
    c.check("an element below the window is cut out exactly", (width, height) == (300, 80) and all(near(pixel(*at), (255, 0, 0)) for at in [(0, 0), (299, 0), (0, 79), (299, 79)]), f"{width}x{height} {text[:300]}")
    width, height, pixel, text = picture(client, {"tab": "?behind", "target": {"selector": "#tall"}, "maxHeight": 2600})
    c.check("an element larger than the window is drawn whole", (width, height) == (400, 2600) and near(pixel(200, 100), (0, 255, 0)) and near(pixel(200, 2500), (255, 255, 0)), f"{width}x{height} {text[:300]}")
    path = os.path.join(work, "whole.png")
    result, _ = client.call("browser_screenshot", {"tab": "?behind", "fullPage": True, "maxHeight": 16384, "saveTo": path, "image": False}, 90)
    saved = json.loads(result["content"][0]["text"])
    data = open(path, "rb").read() if os.path.exists(path) else b""
    page = chrome.evaluate(behind, "[document.documentElement.scrollWidth, document.documentElement.scrollHeight]")
    c.check("the whole page is saved, though it is larger than one native message", len(data) > 1024 * 1024 and [saved["shows"]["width"], saved["shows"]["height"]] == page and struct.unpack(">II", data[16:24]) == (saved["width"], saved["height"]), f"{len(data)} bytes {saved} {page}"[:300])
    out, is_error = tool(client, "browser_screenshot", {"tab": "?behind", "saveTo": path})
    c.check("a file that exists is not replaced", is_error and out.get("error") == "file_exists", str(out)[:300])
    width, height, _, text = picture(client, {"tab": "?behind", "fullPage": True})
    c.check("by default a long page is shrunk, and the answer says so", height == 2000 and "shrunk from" in text, f"{width}x{height} {text}")
    _, _, _, text = picture(client, {"tab": "?behind", "target": {"selector": "#none"}})
    c.check("an element without a box is not_visible", "not_visible" in text, text[:300])
    c.check("the page keeps its size", chrome.evaluate(behind, "[innerWidth, innerHeight]") == size)

    holder = threading.Thread(target=run, args=(client, "?behind", [{"steps": [{"op": "wait", "ms": 1500}]}]))
    holder.start()
    time.sleep(0.5)
    started = time.monotonic()
    width, _, _, text = picture(client, {"tab": "?behind"})
    c.check("a picture waits for a run in the same tab", width is not None and time.monotonic() - started > 0.5, text[:300])
    holder.join()

    leaving = chrome.open_tab(f"{base_url}/browser_shot_page.html?leaving")
    time.sleep(1)
    tab = next(t["tab"] for t in tool(client, "browser_tabs", {})[0]["tabs"] if t["url"].endswith("?leaving"))
    chrome.evaluate(leaving, "location.search = '?vault'")
    pictures, code = 0, ""
    for _ in range(40):
        width, _, _, text = picture(client, {"tab": tab})
        if width is None:
            code = text
            break
        pictures += 1
    c.check("a tab that moves to a password manager is no longer pictured", '"forbidden_tab"' in code, f"after {pictures}: {code[:200]}")

    chrome.window_state(front, "minimized")
    time.sleep(1)
    if chrome.window_state(front) == "minimized":
        started = time.monotonic()
        out, is_error = tool(client, "browser_screenshot", {"tab": "?front"})
        c.check("a minimized window is refused at once, and stays minimized", is_error and out.get("error") == "window_minimized" and time.monotonic() - started < 2 and chrome.window_state(front) == "minimized", str(out)[:300])
        text = tree(client, "?front")
        c.check("its page can still be read", "빨간 상자" in text, text[:300])
        chrome.window_state(front, "normal")
    for target in (leaving, front, behind):
        chrome.close_tab(target["id"])


def host_pids(binary, ext_id):
    out = subprocess.run(["pgrep", "-f", f"{re.escape(binary)} chrome-extension://{ext_id}/"], capture_output=True, text=True).stdout
    return [int(p) for p in out.split()]


def scenario_reconnect(c, client, binary, ext_id):
    pids = host_pids(binary, ext_id)
    c.check("exactly one native host runs for the extension", len(pids) == 1, str(pids))
    for pid in pids:
        os.kill(pid, signal.SIGKILL)
    started = time.monotonic()
    saw_gone, back = False, None
    while time.monotonic() - started < 30:
        out, is_error = tool(client, "browser_tabs", {})
        if is_error:
            saw_gone = saw_gone or out.get("error") == "browser_unavailable"
        elif back is None:
            back = time.monotonic() - started
            break
        time.sleep(0.2)
    c.check("a killed host is noticed and the extension connects a new one by itself", back is not None, f"gone={saw_gone}")
    if back is not None:
        log(f"        reconnected after {back:.1f} s")
    new = host_pids(binary, ext_id)
    c.check("a different host process serves after the reconnect", len(new) == 1 and new[0] not in pids, f"{pids} -> {new}")


def scenario_idle(c, client, seconds):
    log(f"        idle for {seconds} s ...")
    time.sleep(seconds)
    out, is_error = tool(client, "browser_tabs", {})
    c.check(f"the relay is still connected after {seconds} s of silence (the worker stays alive)", not is_error and out["tabs"], str(out)[:300])


def scenario_unavailable(c, client, chrome):
    chrome.stop()
    deadline, out = time.monotonic() + 15, None
    while time.monotonic() < deadline:
        out, is_error = tool(client, "browser_tabs", {})
        if is_error and out.get("error") == "browser_unavailable":
            break
        time.sleep(0.3)
    c.check("with the browser gone the tools report browser_unavailable and how to set up", isinstance(out, dict) and out.get("error") == "browser_unavailable" and "Load unpacked" in out.get("message", ""), str(out)[:400])


# --------------------------------------------------------------------------- main


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--chrome", help="Chrome for Testing or Chromium executable")
    parser.add_argument("--bin", default=os.path.join(ROOT, "target", "debug", "a11y-autopilot"))
    parser.add_argument("--headed", action="store_true", help="show the browser window")
    parser.add_argument("--keep", action="store_true", help="keep the temporary directory")
    parser.add_argument("--use-install", action="store_true", help="write the host manifest with `a11y-autopilot install` instead of by hand (macOS: Linux would also register with the desktop portal)")
    parser.add_argument("--idle", type=int, default=0, metavar="SECONDS", help="also leave the relay idle this long and check that it is still connected")
    options = parser.parse_args()

    binary = os.path.abspath(options.bin)
    if not os.path.isfile(binary):
        raise SystemExit(f"{binary} does not exist; run cargo build first")
    chrome_binary = find_chrome(options.chrome)
    log(f"browser: {chrome_binary}")

    work = tempfile.mkdtemp(prefix="a11y-vb-")
    profile = os.path.join(work, "profile")
    hosts = os.path.join(profile, "NativeMessagingHosts")
    os.makedirs(hosts)
    socket_path = os.path.join(work, "relay.sock")
    ext_id = extension_id(os.path.join(ROOT, "extension", "manifest.json"))
    if options.use_install:
        subprocess.run([binary, "install"], env=dict(os.environ, A11Y_AUTOPILOT_NATIVE_HOSTS_DIR=hosts), check=False, stdout=subprocess.DEVNULL)
        written = json.load(open(os.path.join(hosts, f"{HOST_NAME}.json")))
        if written["allowed_origins"] != [f"chrome-extension://{ext_id}/"]:
            raise SystemExit(f"install wrote {written['allowed_origins']}, but the key of the extension gives {ext_id}")
    else:
        with open(os.path.join(hosts, f"{HOST_NAME}.json"), "w") as f:
            json.dump(
                {
                    "name": HOST_NAME,
                    "description": "a11y-autopilot browser relay (live check)",
                    "path": binary,
                    "type": "stdio",
                    "allowed_origins": [f"chrome-extension://{ext_id}/"],
                },
                f,
            )

    home_cache = os.path.join(os.path.expanduser("~"), ".cache", f"a11y-autopilot-verify-{os.getpid()}")
    os.makedirs(home_cache)
    clip_path = os.path.join(home_cache, "clip.mp4")
    with open(clip_path, "wb") as f:
        f.write(os.urandom(2345))
    clip = {
        "absolute": clip_path,
        "tilde": "~/" + os.path.relpath(clip_path, os.path.expanduser("~")),
        "size": os.path.getsize(clip_path),
    }

    server = serve_fixtures()
    page_url = f"http://127.0.0.1:{server.server_address[1]}/browser_page.html"
    chrome = Chrome(chrome_binary, profile, socket_path, free_port(), page_url, options.headed)
    env = {"A11Y_AUTOPILOT_RELAY_SOCKET": socket_path}
    clients = []
    checks = Checks()
    try:
        client = McpClient(binary=binary, env=env, stderr=subprocess.DEVNULL)
        clients.append(client)
        client.initialize()
        second = McpClient(binary=binary, env=env, stderr=subprocess.DEVNULL)
        clients.append(second)
        second.initialize()

        log("connect")
        tab = scenario_connect(checks, client)
        if tab is not None:
            log("observe")
            scenario_observe(checks, client, tab)
            log("media workflow (open file, preview mode, seek)")
            scenario_media_workflow(checks, client, tab, clip)
            log("fields")
            scenario_fields(checks, client, tab)
            log("refs")
            scenario_refs(checks, client, tab)
            log("selectors")
            scenario_selectors(checks, client, tab, clip)
            log("failures")
            scenario_failures(checks, client, tab)
            log("waits")
            scenario_waits(checks, client, tab)
            log("page reports")
            scenario_page_reports(checks, client, chrome, f"http://127.0.0.1:{server.server_address[1]}")
            log("concurrency")
            scenario_concurrency(checks, client, tab, second)
            log("a big page")
            scenario_big_page(checks, client, chrome, f"http://127.0.0.1:{server.server_address[1]}")
            log("a page in a new tab")
            scenario_new_tab(checks, client, chrome, f"http://127.0.0.1:{server.server_address[1]}")
            log("reusing and closing tool-opened tabs")
            scenario_own_tabs(checks, client, second, chrome, f"http://127.0.0.1:{server.server_address[1]}")
            log("screenshots")
            scenario_screenshot(checks, client, chrome, f"http://127.0.0.1:{server.server_address[1]}", work)
            log("tab closed under a run")
            scenario_tab_closed(checks, client, chrome, page_url)
            log("restricted tabs")
            scenario_restricted(checks, client, chrome)
            log("host killed")
            scenario_reconnect(checks, client, binary, ext_id)
            if options.idle:
                log("idle")
                scenario_idle(checks, client, options.idle)
            log("browser gone")
            scenario_unavailable(checks, client, chrome)
    finally:
        for cl in clients:
            try:
                cl.close()
            except Exception:  # noqa: BLE001
                pass
        chrome.stop()
        server.shutdown()
        shutil.rmtree(home_cache, ignore_errors=True)
        if options.keep:
            log(f"kept {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)
        leftovers = subprocess.run(["pgrep", "-f", socket_path], capture_output=True, text=True).stdout.split()
        if leftovers:
            log(f"leftover processes: {leftovers}")

    log(f"\n{checks.count - len(checks.failed)}/{checks.count} checks passed")
    if checks.failed:
        for name in checks.failed:
            log(f"  FAILED: {name}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
