#!/usr/bin/env python3
"""In isolated_session.sh with A11Y_ISOLATED_PORTALS=1 and a temporary HOME:

    python3 scripts/verify_java.py --jdk /path/to/jdk17 --jdk /path/to/jdk21 \
        --jdk /path/to/jdk27 --jconsole --ghidra
"""
import argparse
import os
from pathlib import Path
import shlex
import signal
import subprocess
import tempfile
import time

from mcp_client import DEFAULT_BIN, McpClient

ROOT = Path(__file__).resolve().parent.parent


def until(query, description, timeout=12):
    deadline = time.monotonic() + timeout
    while True:
        if result := query():
            return result
        if time.monotonic() >= deadline:
            raise AssertionError(description)
        time.sleep(0.10)


def desktop_entry(app_id, command):
    path = Path(os.environ["XDG_DATA_HOME"]) / "applications" / f"{app_id}.desktop"
    path.parent.mkdir(exist_ok=True, parents=True)
    args = " ".join('"' + str(arg).replace('"', '\\"') + '"' for arg in command)
    path.write_text(f"[Desktop Entry]\nType=Application\nName={app_id}\nExec={args}\n")


class Desktop:
    def __init__(self, binary, environment):
        self.client = McpClient(binary, env=environment)
        self.client.initialize()

    def json(self, tool, **args):
        result, _, error = self.client.call_json("desktop_" + tool, args)
        assert not error, (tool, args, result)
        return result

    def open(self, app):
        start = time.monotonic()
        result = self.json("open", app=app, waitMs=8000)
        print(f"desktop_open {app}: {time.monotonic() - start:.3f}s, {len(result['windows'])} windows", flush=True)
        assert result["windows"], result
        return result

    def observe(self, window):
        result, _ = self.client.call("desktop_observe", {"window": window, "maxDepth": 25})
        return "\n".join(part["text"] for part in result["content"] if part["type"] == "text")

    def window(self, *, title=None, pid=None, with_text):
        def search():
            for row in self.json("windows", **({"title": title} if title else {}))["windows"]:
                if pid is None or row["pid"] == pid:
                    if with_text in self.observe(row["id"]):
                        return row["id"]
            return None
        return until(search, f"no window with {with_text!r}")

    def menu(self, window, parent, prefix):
        for item in self.json("menu", window=window, path=[parent])["items"]:
            if item["path"][-1].startswith(prefix):
                return {"op": "menu", "path": item["path"]}
        raise AssertionError((parent, prefix))

    def run(self, window, *steps):
        result = self.json("run", window=window, items=[{"steps": [step]} for step in steps], stopOnMismatch=True)
        assert result["done"] == len(steps) and not result["failures"], result
        return result


def press(role, name):
    return {"op": "press", "target": {"role": role, "name": name}}


def value(name, text):
    return {"op": "setValue", "target": {"role": "textfield", "name": name}, "value": text}


def read(name, key):
    return {"op": "read", "target": {"role": "textfield", "name": name}, "as": key}


def select(name):
    return {"op": "perform", "action": "select", "target": {"name": name}}


def stop_jvms(marker):
    marker = b"A11Y_JAVA_VERIFY=" + os.fsencode(marker)
    for env in Path("/proc").glob("[0-9]*/environ"):
        try:
            if marker in env.read_bytes().split(b"\0") and env.with_name("comm").read_text().strip() in ("java", "jconsole"):
                os.kill(int(env.parent.name), signal.SIGTERM)
        except (FileNotFoundError, PermissionError, ProcessLookupError):
            pass


def swing(desktop, java, work, ordinal):
    name = f"Swing-check-{ordinal}"
    state = work / f"state-{ordinal}"
    desktop_entry(name, ["env", "JAVA_TOOL_OPTIONS=" + os.environ["JAVA_TOOL_OPTIONS"],
                         "LD_LIBRARY_PATH=/usr/lib", java, "-cp", work, "JavaAccessibility", state, name])
    opened = desktop.open(name)
    window = desktop.window(title=name, with_text='button "Apply name"')
    result = desktop.run(window, value("Project name", "Verified"), press("button", "Apply name"),
                         desktop.menu(window, "File", "Save item"), press("tab", "Details"),
                         select("Silver"), select("Handle"))
    def verified():
        lines = state.read_text().splitlines()
        return lines if lines[:6] == ["Verified", "Verified", "Saved", "1", "1", "Handle"] else None
    lines = until(verified, f"unexpected Swing state in {state}")
    assert "/usr/lib" in lines[6].split(":"), lines
    assert "/a11y-autopilot/java" in lines[6], lines
    print(f"{java}: {result['done']} verified actions in {result['ms']}ms", flush=True)
    os.kill(opened["app"]["pid"], signal.SIGTERM)


def jconsole(desktop, jdk):
    desktop_entry("JConsole-check", [jdk / "bin/jconsole"])
    desktop.open("JConsole-check")
    window = desktop.window(title="Java Monitoring", with_text='textfield "Remote Process"')
    result = desktop.run(window, press("radiobutton", "Remote Process:"), value("Remote Process", "localhost:12345"),
                         read("Remote Process", "endpoint"), press("button", "Cancel"))
    assert result["reads"]["endpoint"] == "localhost:12345", result
    desktop.run(window, desktop.menu(window, "Connection", "New Connection"))
    desktop.window(title="Java Monitoring", with_text='textfield "Remote Process"')
    print("JConsole: edited Remote Process, cancelled, and reopened the connection dialog", flush=True)


def ghidra(desktop):
    opened = desktop.open("ghidra")
    pid = opened["windows"][0]["pid"]
    assert pid != opened["app"]["pid"], opened  # the launcher detaches the JVM
    agreement = desktop.window(pid=pid, with_text="Ghidra User Agreement")
    desktop.run(agreement, press("button", "OK"))
    main = desktop.window(title="NO ACTIVE PROJECT", pid=pid, with_text="New Project")
    for row in desktop.json("windows", title="Tip of the Day")["windows"]:
        if row["pid"] == pid:
            desktop.run(row["id"], press("button", "Close"))
    desktop.run(main, desktop.menu(main, "File", "New Project"))
    project = desktop.window(title="New Project", pid=pid, with_text='radiobutton "Non-Shared Project"')
    desktop.run(project, press("button", "Next >>"))
    project = desktop.window(title="New Project", pid=pid, with_text='textfield "Project Name Field"')
    result = desktop.run(project, value("Project Name Field", "AccessibilityProbe"),
                         read("Project Name Field", "project"))
    assert result["reads"]["project"] == "AccessibilityProbe", result
    desktop.run(project, press("button", "Cancel"))
    desktop.window(title="NO ACTIVE PROJECT", pid=pid, with_text="New Project")
    print("Ghidra: opened New Project from the menu, edited the name, and cancelled", flush=True)


def all_apps(desktop, binary, java, work):
    generator = Path("/usr/lib/systemd/user-environment-generators/30-systemd-environment-d-generator")
    subprocess.run([binary, "install", "--java", "--all-apps"], check=True)
    env = dict(os.environ, LD_LIBRARY_PATH="/usr/lib")
    output = subprocess.check_output([generator], env=env, text=True)
    for line in output.splitlines():
        key, _, val = line.partition("=")
        if key == "JAVA_TOOL_OPTIONS":
            # The generator's printer escapes nested quotes for shell consumers.
            env[key] = shlex.split(val)[0] if val.startswith('"') else val
        elif key == "LD_LIBRARY_PATH":
            env[key] = shlex.split(val)[0] if val.startswith('"') else val
    assert "-Duser.home=" in env["JAVA_TOOL_OPTIONS"] and "-javaagent:" in env["JAVA_TOOL_OPTIONS"], output
    with subprocess.Popen([java, "-cp", work, "JavaAccessibility", work / "global-state", "Direct-Swing"], env=env) as proc:
        try:
            window = desktop.window(title="Direct-Swing", with_text='button "Apply name"')
            desktop.run(window, value("Project name", "Direct"), press("button", "Apply name"))
            state = work / "global-state"
            until(lambda: state.read_text().splitlines()[:2] == ["Direct", "Direct"],
                  "the directly launched JVM did not apply the edited field")
        finally:
            proc.terminate()
            proc.wait()
    subprocess.run([binary, "uninstall", "--java"], env=env, check=True)
    subprocess.run([java, "-version"], env=env, check=True, capture_output=True)
    subprocess.run([binary, "uninstall", "--java"], check=True)
    print("all-apps: direct JVM launch accessible; uninstall tolerates stale session options", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jdk", type=Path, action="append", required=True)
    parser.add_argument("--bin", default=DEFAULT_BIN)
    parser.add_argument("--jconsole", action="store_true")
    parser.add_argument("--ghidra", action="store_true")
    parser.add_argument("--all-apps", action="store_true")
    args = parser.parse_args()
    runtime = Path(os.environ.get("XDG_RUNTIME_DIR", "/"))
    assert runtime.name.startswith("a11y-iso.") and os.getenv("WAYLAND_DISPLAY") == "wlb" and os.getenv("DISPLAY"), "a private KWin/Xwayland session is required"
    with tempfile.TemporaryDirectory(prefix="java-verify.", dir=runtime) as temp:
        work = Path(temp)
        home = work / "home"
        home.mkdir()
        os.environ["HOME"] = str(home)
        os.environ["JAVA_TOOL_OPTIONS"] = f"-Duser.home={home}"
        os.environ["A11Y_JAVA_VERIFY"] = temp
        latest = args.jdk[-1].resolve()
        os.environ["JAVA_HOME"] = str(latest)
        os.environ["PATH"] = f"{latest}/bin:{os.environ['PATH']}"
        subprocess.run([args.bin, "install", "--java"], check=True)
        subprocess.run([latest / "bin/javac", "--release", "17", "-d", work,
                        ROOT / "tests/fixtures/JavaAccessibility.java"], check=True)
        desktop = Desktop(args.bin, os.environ.copy())
        try:
            for ordinal, jdk in enumerate(args.jdk):
                swing(desktop, jdk.resolve() / "bin/java", work, ordinal)
            if args.jconsole:
                jconsole(desktop, latest)
            if args.ghidra:
                ghidra(desktop)
            if args.all_apps:
                all_apps(desktop, args.bin, latest / "bin/java", work)
        finally:
            desktop.client.close()
            stop_jvms(temp)


if __name__ == "__main__":
    main()
