#!/usr/bin/env python3
"""Survey installed desktop apps without acting on their controls.

Run Linux in scripts/isolated_session.sh with a disposable HOME and XDG paths
for the compositor and session services. --launch also uses a fresh per-app
profile and accepts --a11y-status off/on to compare launch-time AT-SPI registration. On macOS
--launch rechecks ten minutes of HID idle before every background launch.
Use --inventory for a fixed toolkit | name | id | category | executable inventory,
--app for a subset, or --running-only for a read-only survey of existing apps.
"""

import argparse
import base64
import configparser
from collections import Counter
from contextlib import contextmanager
from dataclasses import dataclass
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import tempfile
import time
import unicodedata
from xml.parsers.expat import ExpatError

from mcp_client import DEFAULT_BIN, McpClient, McpError


MAC = platform.system() == "Darwin"
IDLE_NS = 600_000_000_000
LINUX_TERMINALS = {"btop", "jshell-java-openjdk", "micro", "vim"}
LINUX_GAMES = {"steam", "protontricks", "winetricks"}
LINUX_PRIVILEGED = {"arch-update", "limine-snapper-restore", "btrfs-assistant", "cachyos-pi",
                    "org.cachyos.kernelmanager", "org.cachyos.scx-manager", "org.kde.partitionmanager"}
MAC_RESTRICTED = {
    "messenger or conferencing": ("kakaotalk", "telegram", "discord", "microsoft teams", "zoom", "facetime", "mobilesms", "messages", "mobilephone", "slack", "signal messenger", "whatsapp"),
    "VPN or hardware driver": ("tailscale", "displaylink", "wacom", "focusrite", "kensington", "elgato", "avermedia", "qmk toolbox", "airport utility"),
    "banking or certificate software": ("anysign4pc", "ipinside"),
    "installer, updater or uninstaller": ("installer", "updater", "library downloader", "app store", "migration assistant", "removewacom"),
    "streaming or recording utility": ("obs", "recentral", "broadcast-support", "방송 도우미", "vtube studio", "whisper auto captions", "voicemod", "blackbear-expressions"),
    "system or session control": ("docker", "bettertouchtool", "homerow", "rectangle", "balenaetcher", "siri", "mission control", "iphone mirroring", "screenshot", "screen sharing", "time machine", "bluetooth file exchange", "findmy", "com.apple.campo", "url handler", "browserplugin"),
}
# Only these role tokens (not node names, values or arbitrary payload text) can be emitted.
NODE = re.compile(r'^([ \t]*)- ([a-z][a-z0-9]*)(?: ("(?:[^"\\]|\\.)*")(… \(\+\d+ chars\))?)? \[ref=e\d+\](.*)$')
QUOTED = re.compile(r'^: "(?:[^"\\]|\\.)*"(?:… \(\+\d+ chars\))?')
ACTIONS = re.compile(r'^((?: \([a-z]+\))*)(?: actions=([a-z][a-z0-9_, -]*))?$')
VALUE_ROLES = {"textfield", "textarea", "searchfield", "combobox", "slider", "spinbutton", "stepper", "colorwell", "scrollbar"}
STRUCTURAL_ROLES = {"application", "window", "frame", "dialog", "filler", "group", "panel", "section", "container", "unknown"}
SHELL_CONTROLS = {"close", "close window", "minimize", "minimise", "minimize window", "zoom", "maximize", "maximize window", "fullscreen", "full screen", "toggle fullscreen", "enter full screen", "exit full screen", "restore", "restore window"}
CONTENT_ROLES = {"webarea", "document", "documentweb", "canvas", "terminal", "texteditor", "viewport", "drawingarea"}
SAFE_ERRORS = (
    ("password managers and system security prompts", "protected_app"),
    ("permission", "permission_denied"), ("accessibility access", "permission_denied"),
    ("screen recording", "permission_denied"), ("timed out", "timeout"),
    ("cannot find", "not_found"), ("no window", "not_found"), ("not known", "stale_window"),
    ("portal", "capture_portal_unavailable"), ("screen capture", "capture_unavailable"),
    ("org.a11y", "accessibility_bus_unavailable"), ("closed the output stream", "server_closed"),
    ("busy", "app_busy"),
)
JXA_APPS = '''
ObjC.import('AppKit');
const running = $.NSWorkspace.sharedWorkspace.runningApplications;
const apps = [];
for (let i = 0; i < running.count; i++) {
    const app = running.objectAtIndex(i);
    const url = app.bundleURL;
    if (!url.isNil()) apps.push({pid: app.processIdentifier, path: ObjC.unwrap(url.path), id: ObjC.unwrap(app.bundleIdentifier)});
}
JSON.stringify(apps);
'''
JXA_QUIT = '''
ObjC.import('AppKit');
function run(argv) {
    const app = $.NSRunningApplication.runningApplicationWithProcessIdentifier(Number(argv[0]));
    if (app.isNil()) return 'already_closed';
    if (ObjC.unwrap(app.bundleURL.path) !== argv[1]) return 'identity_changed';
    return app.terminate ? 'requested' : 'quit_not_accepted';
}
'''


@dataclass
class App:
    name: str
    id: str
    toolkit: str
    category: str = ""
    executable: str = ""
    path: Path | None = None
    argv: tuple = ()
    cwd: str | None = None


def fold(text):
    return unicodedata.normalize("NFKC", text).casefold()


def toolkit_hint(app):
    name = fold(app.name)
    if "firefox" in name:
        return "firefox/gtk" if not MAC else "firefox"
    if app.id in {"ghidra", "jconsole-java-openjdk"} or name == "android studio":
        return "java/swing"
    if name in {"blender", "alacritty", "kitty", "aseprite", "mpv media player"}:
        return "self-drawn"
    if app.id == "org.gnome.Meld":
        return "gtk3"
    if app.id in LINUX_TERMINALS and not MAC:
        return "terminal"
    return app.toolkit


def load_inventory(path):
    apps = []
    for line in path.read_text(encoding="utf-8").splitlines():
        fields = [part.strip() for part in line.split("|")]
        if len(fields) == 5:
            toolkit, name, app_id, category, executable = fields
            if name:
                apps.append(App(name, app_id if app_id != "None" else "", toolkit, category, executable))
    return apps


def mac_inventory():
    apps = []
    for root in (Path("/Applications"), Path.home() / "Applications", Path("/System/Applications"), Path("/System/Cryptexes/App/System/Applications")):
        for path in sorted((*root.glob("*.app"), *root.glob("*/*.app"))):
            if path.parent.suffix == ".app":
                continue
            try:
                with (path / "Contents/Info.plist").open("rb") as f:
                    info = plistlib.load(f)
            except (OSError, plistlib.InvalidFileException, ExpatError):
                info = {}
            frameworks = " ".join(p.name for p in (path / "Contents/Frameworks").glob("*"))
            actual = ("electron" if "Electron Framework" in frameworks else
                      "chromium" if re.search(r"(Chrom|Edge|Brave|Whale|Arc).*Framework", frameworks) else
                      "qt" if "QtCore" in frameworks else "flutter" if "FlutterMacOS" in frameworks else
                      "cef" if "Chromium Embedded" in frameworks else "ios" if (path / "Wrapper").is_dir() else "native")
            apps.append(App(path.stem, info.get("CFBundleIdentifier", ""), actual, info.get("LSApplicationCategoryType", ""), path=path))
    return apps


def linux_toolkit(executable):
    command = shutil.which(executable)
    if not command:
        return "unknown"
    path = Path(command).resolve()
    if any((path.parent / p).exists() for p in ("chrome_100_percent.pak", "resources/app.asar", "libffmpeg.so")):
        return "electron/chromium"
    try:
        with path.open("rb") as f:
            if f.read(4) != b"\x7fELF":
                return "script"
        libraries = run_quiet(["readelf", "-d", str(path)], timeout=2)
    except (OSError, subprocess.SubprocessError):
        return "unknown"
    if any(name in libraries for name in ("libQt6", "libQt5", "libKF")):
        return "qt"
    if "libgtk-4" in libraries:
        return "gtk4"
    if "libgtk-3" in libraries:
        return "gtk3"
    return "elf"


def linux_inventory():
    apps = {}
    user_data = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share")
    roots = [user_data, user_data / "flatpak/exports/share", Path("/var/lib/flatpak/exports/share")]
    roots.extend(map(Path, os.environ.get("XDG_DATA_DIRS", "/usr/local/share:/usr/share").split(":")))
    for root in roots:
        base = root / "applications"
        for path in sorted(base.glob("**/*.desktop")):
            app_id = str(path.relative_to(base)).replace("/", "-").removesuffix(".desktop")
            if app_id in apps:
                continue
            try:
                parser = configparser.ConfigParser(interpolation=None, strict=False)
                parser.read(path, encoding="utf-8")
                entry = parser["Desktop Entry"]
                if entry.get("Type") != "Application" or entry.getboolean("Hidden", False):
                    apps[app_id] = None
                    continue
                if entry.getboolean("NoDisplay", False):
                    continue
                argv = desktop_command(entry["Exec"], entry.get("Name", app_id), entry.get("Icon"), path)
                if not argv:
                    continue
                terminal = entry.getboolean("Terminal", False) and app_id not in LINUX_PRIVILEGED
                if terminal:
                    argv = ("konsole", "--separate", "-e", *argv)
                executable = next((word for word in argv if word != "env" and "=" not in word), "")
                apps[app_id] = App(entry.get("Name", app_id), app_id, "terminal" if terminal else linux_toolkit(executable),
                                   entry.get("Categories", ""), executable, path, argv, entry.get("Path"))
            except (KeyError, ValueError, configparser.Error, OSError):
                continue
    return [app for app in apps.values() if app]


def desktop_command(command, name, icon, path):
    argv = []
    for arg in shlex.split(command):
        if arg == "%i":
            if icon:
                argv.extend(("--icon", icon))
        elif arg == "%c":
            argv.append(name)
        elif arg == "%k":
            argv.append(str(path))
        elif re.search(r"(?<!%)%[fFuUdDnNickvm]", arg):
            remaining = re.sub(r"(?<!%)%[fFuUdDnNickvm]", "", arg)
            if remaining and not remaining.endswith("="):
                argv.append(remaining.replace("%%", "%"))
        else:
            argv.append(arg.replace("%%", "%"))
    return tuple(argv)


def attach_inventory(fixed, discovered):
    ids = {fold(app.id): app for app in discovered if app.id}
    names = {fold(app.name): app for app in reversed(discovered)}
    for app in fixed:
        installed = ids.get(fold(app.id)) if app.id else names.get(fold(app.name))
        if installed:
            app.path, app.argv, app.cwd = installed.path, installed.argv, installed.cwd
            if not app.executable:
                app.executable = installed.executable
    return fixed


def dedupe(apps):
    seen = set()
    for app in apps:
        key = fold(app.id or app.name)
        if key not in seen:
            seen.add(key)
            yield app


def run_quiet(argv, timeout=4):
    return subprocess.run(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                          text=True, timeout=timeout, check=True).stdout


def mac_running():
    return json.loads(run_quiet(["/usr/bin/osascript", "-l", "JavaScript", "-e", JXA_APPS]))


def idle_mac():
    try:
        ioreg = run_quiet(["/usr/sbin/ioreg", "-c", "IOHIDSystem"])
        times = [int(value) for value in re.findall(r'"HIDIdleTime"\s*=\s*(\d+)', ioreg)]
        return bool(times and min(times) >= IDLE_NS)
    except (OSError, subprocess.SubprocessError):
        return False


def matches_process(app, process):
    if app.id and fold(process.get("id") or "") == fold(app.id):
        return True
    path = process.get("path")
    return bool(path and (app.path and Path(path).resolve() == app.path.resolve() or
                          not app.id and fold(Path(path).stem) == fold(app.name)))


def launch_restriction(app):
    app_id = fold(app.id)
    name = fold(app.name)
    key = f"{name} {app_id}"
    if not MAC and (app_id.startswith("ally-mode-") or app_id == "steamos-gamemode"):
        return "session switch"
    if re.search(r"\bgames?\b", fold(app.category)) or app_id in LINUX_GAMES or "steam" in key:
        return "game or game launcher"
    if any(word in key for word in ("passwords", "bitwarden", "1password", "keychain access", "keepass", "kwallet")):
        return "password manager"
    if MAC:
        for reason, words in MAC_RESTRICTED.items():
            if any(re.search(r"\bobs\b", key) if word == "obs" else word in key for word in words):
                return reason
    elif app_id in LINUX_PRIVILEGED:
        return "system-changing launcher; no safe unauthenticated startup established"
    if not app.path:
        return "installed launch entry not found"
    return None


def safe_error(text):
    s = text.lower()
    return next((code for fragment, code in SAFE_ERRORS if fragment in s), "backend_error")


class ProbeError(Exception):
    pass


class Server:
    def __init__(self, binary):
        self.client = McpClient(str(binary), stderr=subprocess.DEVNULL)
        try:
            init = self.client.initialize()
            self.version = init.get("serverInfo", {}).get("version", "unknown")
            self.tools = {tool["name"]: tool.get("inputSchema", {}).get("properties", {})
                          for tool in self.client.request("tools/list", timeout=5)["tools"]}
        except BaseException:
            self.client.close()
            raise

    def call(self, tool, args, timeout=8):
        try:
            result, seconds = self.client.call(f"desktop_{tool}", args, timeout=timeout)
        except (McpError, OSError) as exc:
            raise ProbeError(safe_error(str(exc))) from None
        text = "\n".join(part["text"] for part in result.get("content", ()) if part.get("type") == "text")
        if result.get("isError"):
            raise ProbeError(safe_error(text))
        return result, text, seconds

    def window_rows(self):
        result, text, _ = self.call("windows", {})
        try:
            value = result.get("structuredContent") or json.loads(text)
            return value if isinstance(value, list) else value["windows"]
        except (TypeError, KeyError, ValueError):
            raise ProbeError("unexpected_windows_result") from None

    def close(self):
        self.client.close()


@dataclass
class Node:
    role: str
    name: str | None
    clipped: bool
    depth: int
    flags: set
    actions: tuple
    has_value: bool


def parse_nodes(text):
    for line in text.splitlines():
        match = NODE.match(line)
        if not match:
            continue
        indent, role, quoted, clipped, tail = match.groups()
        value = QUOTED.match(tail)
        caps = ACTIONS.fullmatch(tail[value.end():] if value else tail)
        if not caps:
            continue
        states, actions = caps.groups()
        if quoted:
            try:
                name = json.loads(quoted)
            except ValueError:
                # Display escapes that are not JSON are not safe lookup candidates.
                name, clipped = quoted[1:-1], True
            name = name if name.strip() else None
        else:
            name = None
        yield Node(role, name, bool(clipped), len(indent), set(re.findall(r"\(([a-z]+)\)", states)),
                   tuple(actions.split(",")) if actions else (), bool(value))


def analyze(text):
    nodes = list(parse_nodes(text))
    roles, unnamed, gaps = Counter(), Counter(), Counter()
    action_count = value_candidates = named = usable = usable_unnamed = 0
    shell = bool(nodes)
    keys = Counter((node.role, node.name) for node in nodes if node.name)
    candidates = []
    for i, node in enumerate(nodes):
        role, name, flags = node.role, node.name, node.flags
        roles[role] += 1
        decorative = role in STRUCTURAL_ROLES or role in {"image", "icon", "separator"} and not node.actions
        titlebar = role in {"button", "togglebutton"} and bool(name and fold(name) in SHELL_CONTROLS)
        shell &= decorative or titlebar
        writable = role in VALUE_ROLES and node.has_value and "disabled" not in flags and "readonly" not in flags
        action_count += bool(node.actions)
        value_candidates += writable and not node.actions
        actionable = bool(node.actions) or writable
        if actionable:
            if not name:
                unnamed[role] += 1
                usable_unnamed += not decorative
            else:
                named += 1
                usable += not titlebar and not decorative
        if name and not node.clipped and not titlebar and not decorative and keys[role, name] == 1:
            candidates.append((node, actionable))
        if role in CONTENT_ROLES and (i + 1 == len(nodes) or nodes[i + 1].depth <= node.depth):
            gaps[role] += 1
    return {
        "node_count": len(nodes), "roles": dict(roles), "with_actions": action_count,
        "value_role_candidates_without_actions": value_candidates, "actionable_or_value_candidate": action_count + value_candidates,
        "named": named, "usable_named": usable, "usable_unnamed": usable_unnamed,
        "unnamed_roles": dict(unnamed), "opaque_content_roles": dict(gaps),
        "empty": not nodes, "shell": shell,
        "truncated": bool(re.search(r"(?m)^… truncated\b", text)),
    }, candidates


def proof(server, window, candidates):
    candidates.sort(key=lambda candidate: (not candidate[1], "disabled" in candidate[0].flags,
                                            candidate[0].role not in {"button", "checkbox", "menuitem", "tab"}))
    for node, _ in candidates[:3]:
        args = {"window": window, "items": [{"id": "identity", "steps": [{"op": "wait", "timeoutMs": 0,
                 "until": {"target": {"role": node.role, "name": node.name},
                           "state": "disabled" if "disabled" in node.flags else "enabled"}}]}]}
        try:
            result, text, _ = server.call("run", args, timeout=3)
            response = result.get("structuredContent") or json.loads(text)
            if response.get("done") == 1:
                return {"matched": True, "role": node.role}
        except (ProbeError, ValueError):
            continue
    return {"matched": False} if candidates else None


def add_error(record, step, code):
    error = {"step": step, "code": code}
    if error not in record["errors"]:
        record["errors"].append(error)


def classify(record):
    main = record.get("not_started_reason")
    if main:
        return "none", [main]
    if not record["windows_found"]:
        errors = record["errors"]
        return "none", [errors[0]["code"] if errors else "no MCP windows"]
    named = record["usable_named_controls"]
    gaps = []
    if record.get("via_terminal"):
        gaps.append("accessibility is for the terminal host, not TUI controls")
    if record["empty_windows"] or record["shell_windows"]:
        gaps.append("empty or window-shell accessibility tree")
    if record["unnamed_roles"]:
        gaps.append("unnamed controls: " + ", ".join(sorted(record["unnamed_roles"])))
    if record["opaque_content_roles"]:
        gaps.append("opaque content: " + ", ".join(sorted(record["opaque_content_roles"])))
    if record["truncated_windows"]:
        gaps.append("observe limit reached")
    if any(e["step"] == "observe" for e in record["errors"]):
        gaps.append("observe failed for a window")
    if named and not (record["identity_proof"] or {}).get("matched"):
        gaps.append("named element could not be verified by role and name")
    if named:
        return ("partial", gaps) if gaps else ("full", [])
    gaps.insert(0, "no usable named controls")
    if record["screenshot_possible"] and record.get("pointer_reaches") is not False:
        return "pixels", gaps
    if record["usable_unnamed_controls"]:
        return "partial", gaps
    error = next((e["code"] for e in record["errors"] if e["step"] == "screenshot"), None)
    return "none", gaps + ([error] if error else [])


def png_size(image):
    header = base64.b64decode(image[:64]) if image else b""
    return struct.unpack(">II", header[16:24]) if header.startswith(b"\x89PNG") else None


def observe_app(server, rows, record):
    record["windows_found"] = len(rows)
    record["pointer_reaches"] = None
    for row in rows:
        window = row["id"]
        observe_ms = 0
        for attempt in range(2):
            started = time.perf_counter()
            try:
                _, text, _ = server.call("observe", {"window": window})
                stats, candidates = analyze(text)
            except ProbeError as exc:
                add_error(record, "observe", str(exc))
                stats, candidates = {"node_count": 0, "empty": True, "shell": False, "truncated": False}, []
            observe_ms += (time.perf_counter() - started) * 1000
            if attempt or record["status"] != "launched" or (not stats["empty"] and not stats["shell"]):
                break
            time.sleep(1)
        stats["observe_ms"] = round(observe_ms, 1)
        record["windows"].append(stats)
        if not (record["identity_proof"] or {}).get("matched"):
            record["identity_proof"] = proof(server, window, candidates) or record["identity_proof"]
        size = None
        if not record["screenshot_possible"] or not MAC:
            args = {"window": window}
            props = server.tools.get("desktop_screenshot", {})
            if "maxWidth" in props and "maxHeight" in props:
                args.update(maxWidth=640, maxHeight=450)
            try:
                response, _, _ = server.call("screenshot", args, timeout=15)
                image = next((part["data"] for part in response.get("content", ())
                              if part.get("type") == "image" and part.get("data")), None)
                size = png_size(image)
                record["screenshot_possible"] |= bool(image)
                if not image:
                    add_error(record, "screenshot", "no_image_returned")
            except ProbeError as exc:
                add_error(record, "screenshot", str(exc))
        # Moving the pointer over the window presses nothing, but takes the same
        # route as a click: raise the window, check it is in front, map the point.
        if not MAC and size and not record["pointer_reaches"]:
            step = {"op": "move", "at": {"x": size[0] / 2, "y": size[1] / 2}, "takeover": True}
            try:
                _, text, _ = server.call("run", {"window": window, "items": [{"id": "pointer", "steps": [step]}]}, timeout=20)
                result = json.loads(text)
                record["pointer_reaches"] = result["done"] == 1
                for failure in result.get("failures", ()):
                    add_error(record, "pointer", re.sub(r"[^a-z_]", "", failure["reason"]))
            except ProbeError as exc:
                add_error(record, "pointer", str(exc))


def finish(record):
    windows = record["windows"]
    for key in ("node_count", "with_actions", "value_role_candidates_without_actions", "actionable_or_value_candidate", "observe_ms"):
        record[key] = round(sum(w.get(key, 0) for w in windows), 1)
    record["named_actionable"] = sum(w.get("named", 0) for w in windows)
    record["usable_named_controls"] = sum(w.get("usable_named", 0) for w in windows)
    record["usable_unnamed_controls"] = sum(w.get("usable_unnamed", 0) for w in windows)
    record["screenshot_status"] = "captured" if record["screenshot_possible"] else "failed" if windows else "not attempted"
    total = record["actionable_or_value_candidate"]
    record["named_share"] = round(record["named_actionable"] / total, 4) if total else None
    for key in ("empty", "shell", "truncated"):
        record[f"{key}_windows"] = sum(w[key] for w in windows)
    for key in ("unnamed_roles", "opaque_content_roles"):
        distribution = Counter()
        for window in windows:
            distribution.update(window.get(key, {}))
        record[key] = dict(sorted(distribution.items()))
    record["class"], record["gaps"] = classify(record)
    return record


def linux_owned(marker):
    for path in Path("/proc").glob("[0-9]*/environ"):
        try:
            if marker in path.read_bytes().split(b"\0"):
                yield int(path.parent.name)
        except (OSError, ValueError):
            continue


def signal_group(proc, sig):
    try:
        os.killpg(proc.pid, sig)
    except ProcessLookupError:
        pass


@contextmanager
def linux_launch(app, home):
    env = {**os.environ, "HOME": str(home), "XDG_CONFIG_HOME": str(home / "config"),
           "XDG_CACHE_HOME": str(home / "cache"), "XDG_DATA_HOME": str(home / "data"),
           "XDG_STATE_HOME": str(home / "state"), "XAUTHORITY": str(home / "Xauthority"),
           "A11Y_SURVEY_PROFILE": str(home)}
    env.pop("PULSE_SERVER", None)
    argv = list(app.argv)
    if toolkit_hint(app) in {"electron", "chromium", "electron/chromium"}:
        # What desktop_open adds; the web content has no tree without it.
        argv.append("--force-renderer-accessibility")
    env.pop("SSH_AUTH_SOCK", None)
    marker = os.fsencode(f"A11Y_SURVEY_PROFILE={home}")
    # Keep the wrapper as process-group leader until cleanup, even if the app forks.
    proc = subprocess.Popen(["/bin/sh", "-c", '"$@"; printf "%s\\n" "$?" > "$HOME/.survey-exit"; read -r _',
                             "survey", *argv],
                            stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                            env=env, cwd=app.cwd or home, start_new_session=True)
    try:
        yield lambda: set(linux_owned(marker))
    finally:
        signal_group(proc, signal.SIGTERM)
        for pid in linux_owned(marker):
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        try:
            proc.wait(timeout=1)
        except subprocess.TimeoutExpired:
            pass
        signal_group(proc, signal.SIGKILL)
        for pid in linux_owned(marker):
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        proc.wait()
        proc.stdin.close()


def window_match(app, row, pids, direct=False):
    if row.get("pid") in pids:
        return True
    if direct:
        return False
    app_id = fold(app.id)
    app_name = fold(app.name)
    exe = fold(Path(app.executable).name)
    return fold(row.get("appId") or "") in {app_id, exe} - {""} or fold(row.get("app") or "") in {app_name, app_id, exe} - {""}


def poll_windows(server, app, owned, seconds, previous, mac=False):
    deadline = time.monotonic() + seconds
    while True:
        pids = owned()
        rows = [row for row in server.window_rows()
                if window_match(app, row, pids, direct=True)
                or not mac and row["id"] not in previous and window_match(app, row, pids)]
        if rows or time.monotonic() >= deadline:
            return rows
        time.sleep(0.15)


def linux_probe(server, app, args, record, temp_root):
    existing = server.window_rows()
    rows = [row for row in existing if window_match(app, row, set())]
    if rows:
        record["status"] = "running"
        observe_app(server, rows, record)
    elif not args.launch:
        record.update(status="not started", not_started_reason="not running")
    elif reason := launch_restriction(app):
        record.update(status="not started", not_started_reason=reason)
    else:
        if not app.argv:
            record.update(status="not started", not_started_reason="desktop entry has no launch command")
            return
        record["status"] = "launched"
        if app.argv[:3] == ("konsole", "--separate", "-e"):
            record["via_terminal"] = "Konsole"
        with tempfile.TemporaryDirectory(prefix="app-", dir=temp_root) as dirname, linux_launch(app, Path(dirname)) as owned:
            known = {row["id"] for row in existing}
            if poll_windows(server, app, owned, args.launch_wait, known):
                time.sleep(2)  # splash screens go, content loads
            rows = poll_windows(server, app, owned, 1, known)
            observe_app(server, rows, record)
            exit_file = Path(dirname) / ".survey-exit"
            if not rows and exit_file.exists():
                try:
                    record["launch_exit_code"] = int(exit_file.read_text().strip())
                except (ValueError, FileNotFoundError):
                    pass
                else:
                    add_error(record, "launch", "process_exited_before_window")


def mac_probe(server, app, args, record):
    current = mac_running()
    matches = [row for row in current if matches_process(app, row)]
    if matches:
        record["status"] = "running"
        observe_app(server, [row for row in server.window_rows() if row.get("pid") in {match["pid"] for match in matches}], record)
        if not record["windows_found"] and launch_restriction(app) == "password manager":
            add_error(record, "windows", "protected_app")
        return
    reason = launch_restriction(app)
    if not reason:
        if not args.launch:
            reason = "not running"
        elif args.launch_paused:
            reason = "previous app did not finish normal quit"
        elif not idle_mac():
            reason = "Mac user idle under 10 min"
    if reason:
        record.update(status="not started", not_started_reason=reason)
        return
    before = {row["pid"] for row in current}
    app_path = app.path.resolve()

    def owned():
        return [row for row in mac_running() if row["pid"] not in before and Path(row["path"]).resolve() == app_path]

    record["status"] = "launched"
    try:
        run_quiet(["/usr/bin/open", "-g", *([] if args.show else ["-j"]), "-a", str(app_path)])
        pids = lambda: {row["pid"] for row in owned()}
        if poll_windows(server, app, pids, args.launch_wait, set(), mac=True):
            time.sleep(2)  # splash screens go, content loads
        rows = poll_windows(server, app, pids, 1, set(), mac=True)
        observe_app(server, rows, record)
    finally:
        opened = owned()
        if len(opened) > 1:
            add_error(record, "quit", "multiple_new_processes_ownership_unclear")
        elif opened:
            proc = opened[0]
            try:
                status = run_quiet(["/usr/bin/osascript", "-l", "JavaScript", "-e", JXA_QUIT,
                                    str(proc["pid"]), proc["path"]]).strip()
            except (OSError, subprocess.SubprocessError):
                status = "quit_request_failed"
            if status not in {"already_closed", "requested"}:
                add_error(record, "quit", "quit_request_failed")
            else:
                started = time.monotonic()
                terminated = False
                while any(row["pid"] == proc["pid"] for row in mac_running()):
                    waited = time.monotonic() - started
                    if waited >= 25:
                        add_error(record, "quit", "normal_quit_pending_or_refused")
                        break
                    if waited >= 15 and not terminated:
                        # This survey started the process and changed nothing in it.
                        os.kill(proc["pid"], signal.SIGTERM)
                        terminated = True
                    time.sleep(0.15)
        if any(error["step"] == "quit" for error in record["errors"]):
            args.launch_paused = True


def set_a11y_status(state):
    location = ["--session", "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus"]
    if state:
        run_quiet(["gdbus", "call", *location, "--method", "org.freedesktop.DBus.Properties.Set",
                   "org.a11y.Status", "IsEnabled", f"<{str(state == 'on').lower()}>"])
    output = run_quiet(["gdbus", "call", *location, "--method", "org.freedesktop.DBus.Properties.Get",
                        "org.a11y.Status", "IsEnabled"])
    return "true" in output


def linux_isolated():
    runtime = Path(os.environ.get("XDG_RUNTIME_DIR", "/"))
    return (runtime.name.startswith("a11y-iso.") and (runtime / "wlb").is_socket() and
            os.environ.get("WAYLAND_DISPLAY") == "wlb" and "DBUS_SESSION_BUS_ADDRESS" in os.environ and
            os.environ.get("A11Y_AUTOPILOT_LOCK_FILE") == str(runtime / "input.lock"))


def save(path, output):
    with tempfile.NamedTemporaryFile(dir=path.parent, prefix=f".{path.name}.", mode="w", encoding="utf-8", delete=False) as tmp:
        try:
            json.dump(output, tmp, ensure_ascii=False, indent=2)
            tmp.write("\n")
            tmp.close()
            os.replace(tmp.name, path)
        finally:
            Path(tmp.name).unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=Path(os.environ.get("A11Y_AUTOPILOT_BIN") or shutil.which("a11y-autopilot") or DEFAULT_BIN))
    parser.add_argument("--app", action="append", help="filter by app name or ID; repeat for multiple apps")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--running-only", action="store_true")
    mode.add_argument("--launch", action="store_true")
    parser.add_argument("--inventory", type=Path)
    parser.add_argument("--launch-wait", type=float, default=4, help="seconds to wait for a launched app's MCP window")
    parser.add_argument("--show", action="store_true",
                        help="macOS: show launched windows behind the current app; hidden ones are never drawn, so they have no screenshot")
    parser.add_argument("--a11y-status", choices=["off", "on"], help="set org.a11y.Status IsEnabled on the isolated Linux bus")
    parser.add_argument("--profile-dir", type=Path, help="parent of throw-away Linux profiles (default: output directory)")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    args.bin = args.bin.expanduser().resolve()
    args.out = args.out.expanduser().resolve()
    if not MAC and not linux_isolated():
        parser.error("Linux surveys must run inside scripts/isolated_session.sh")
    if MAC and args.a11y_status:
        parser.error("--a11y-status is Linux-only")
    if not 0 <= args.launch_wait <= 20:
        parser.error("--launch-wait must be between 0 and 20 seconds")
    apps = mac_inventory() if MAC else linux_inventory()
    if args.inventory:
        apps = attach_inventory(load_inventory(args.inventory), apps)
    apps = list(dedupe(apps))
    if args.app:
        selected = []
        for term in map(fold, args.app):
            exact = [app for app in apps if term in {fold(app.name), fold(app.id)}]
            matches = exact or [app for app in apps if term in fold(app.name) or term in fold(app.id)]
            if not matches:
                parser.error(f"no installed app matches {term!r}")
            selected.extend(matches)
        apps = list(dedupe(selected))
    args.out.parent.mkdir(parents=True, exist_ok=True)
    temp_root = (args.profile_dir or args.out.parent).expanduser().resolve()
    if not MAC:
        temp_root.mkdir(parents=True, exist_ok=True)
        try:
            enabled = set_a11y_status(args.a11y_status)
        except (OSError, subprocess.SubprocessError):
            parser.error("could not read or set org.a11y.Status on the isolated bus")
        if args.a11y_status and enabled != (args.a11y_status == "on"):
            parser.error("isolated accessibility status did not reach the requested value")
    else:
        enabled = None
    server = Server(args.bin)
    output = {"host": socket.gethostname(), "platform": platform.system(), "server_version": server.version,
              "tools": sorted(server.tools), "a11y_enabled_at_start": enabled, "apps": [],
              "value_metric": "Actionless value roles with a readable value are settable candidates, not confirmed writable. No app controls were acted on."}

    def interrupted(signum, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, interrupted)
    signal.signal(signal.SIGHUP, interrupted)
    args.launch_paused = False
    try:
        for app in apps:
            record = {"app": app.name, "id": app.id or None, "toolkit": toolkit_hint(app), "status": "unobserved",
                      "windows_found": 0, "windows": [], "screenshot_possible": False, "identity_proof": None, "errors": []}
            try:
                if MAC:
                    mac_probe(server, app, args, record)
                else:
                    linux_probe(server, app, args, record, temp_root)
            except ProbeError as exc:
                add_error(record, "windows", str(exc))
            except (OSError, subprocess.SubprocessError):
                add_error(record, "process", "launch_or_discovery_failed")
            if not args.running_only or record["status"] == "running" or record["errors"]:
                output["apps"].append(finish(record))
                save(args.out, output)
    finally:
        server.close()
    save(args.out, output)


if __name__ == "__main__":
    main()
