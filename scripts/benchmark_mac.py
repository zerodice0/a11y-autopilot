#!/usr/bin/env python3
"""Compare two release builds on an idle macOS GUI session, using only owned fixtures.

Run under the local desktop lock; the input scenarios briefly activate the fixture.
Use --skip-input when the desktop cannot be brought to the fixture.
Raw completed samples are written to --json; a failed check aborts the comparison.
Timing is MCP round-trip time
unless prefixed with ax., which measures Accessibility directly in a Swift client.
"""

import argparse
import base64
from contextlib import ExitStack, contextmanager
import json
from pathlib import Path
import random
import signal
import statistics
import subprocess
import sys
import tempfile
import time

from mcp_client import McpClient
from verify_live import (FIXTURE_TITLE, Report, build_macos_fixture, parse_tree,
                         scenario_calculator, scenario_checkboxes)

ROOT = Path(__file__).resolve().parents[1]
CHROME = Path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")

# An ordinary AppKit app. Mutations deliberately include same-count changes with
# no explicit AX notification, which catches caches that trust notifications alone.
FIXTURE = r'''
import AppKit

@main final class Bench: NSObject, NSApplicationDelegate {
    var window: NSWindow!
    var changing: [NSButton] = []
    var timer: Timer?
    var generation = -1
    let command = CommandLine.arguments[1]

    static func main() {
        let app = NSApplication.shared
        app.setActivationPolicy(.regular)
        let delegate = Bench()
        app.delegate = delegate
        app.run()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        let rect = NSRect(x: 120, y: 120, width: 860, height: 640)
        window = NSWindow(contentRect: rect, styleMask: [.titled, .closable], backing: .buffered, defer: false)
        window.title = "AX Benchmark Large Fixture"
        for index in 0..<1200 {
            let label = NSTextField(labelWithString: "Row \(index)")
            label.frame = NSRect(x: 10 + (index % 20) * 42, y: 20 + (index / 20) * 10, width: 42, height: 11)
            window.contentView!.addSubview(label)
        }
        for index in 0..<5 {
            let button = NSButton(checkboxWithTitle: "Changing \(index)", target: nil, action: nil)
            button.frame = NSRect(x: 50 + index * 140, y: 0, width: 130, height: 20)
            window.contentView!.addSubview(button)
            changing.append(button)
        }
        window.orderBack(nil)
        timer = Timer.scheduledTimer(withTimeInterval: 0.005, repeats: true) { [weak self] _ in self?.update() }
    }

    func update() {
        guard let data = FileManager.default.contents(atPath: command),
              let change = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let number = change["generation"] as? Int, number != generation,
              let names = change["names"] as? [String], let states = change["checked"] as? [Bool]
        else { return }
        for index in changing.indices {
            if (number + index).isMultiple(of: 3) {
                let previous = changing[index]
                let button = NSButton(checkboxWithTitle: names[index], target: nil, action: nil)
                button.frame = previous.frame
                window.contentView!.replaceSubview(previous, with: button)
                changing[index] = button
            } else {
                changing[index].title = names[index]
            }
            changing[index].state = states[index] ? .on : .off
        }
        generation = number
        try? data.write(to: URL(fileURLWithPath: command + ".state"), options: .atomic)
    }
}
'''

PROBE = r'''
import AppKit
import ApplicationServices
import Foundation

let app = AXUIElementCreateApplication(Int32(CommandLine.arguments[1])!)
func attribute(_ el: AXUIElement, _ name: String) -> CFTypeRef? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(el, name as CFString, &value) == .success else { return nil }
    return value
}
func find(_ el: AXUIElement, _ role: String) -> [AXUIElement] {
    let children = (attribute(el, "AXChildren") as? [AXUIElement]) ?? []
    let matches = children.filter { attribute($0, "AXRole") as? String == role }
    return matches + children.flatMap { find($0, role) }
}
let window = (attribute(app, "AXWindows") as! [AXUIElement])[0]
let boxes = Array(find(window, "AXCheckBox").filter {
    (attribute($0, "AXTitle") as? String)?.hasPrefix("Item ") == true
}.prefix(10))
precondition(boxes.count == 10)
var result: [String: Any] = [:]
func measure(_ label: String, divide: Int = 1, _ body: () -> Void) {
    let start = DispatchTime.now().uptimeNanoseconds
    body()
    result[label] = Double(DispatchTime.now().uptimeNanoseconds - start) / 1_000_000 / Double(divide)
}
func checked(_ el: AXUIElement) -> Bool { (attribute(el, "AXValue") as? NSNumber)?.boolValue == true }
func now() -> UInt64 { DispatchTime.now().uptimeNanoseconds }
func press(_ el: AXUIElement) -> AXError { AXUIElementPerformAction(el, kAXPressAction as CFString) }
measure("ax.attribute", divide: 100) { for _ in 0..<100 { _ = attribute(boxes[0], "AXValue") } }
let keys = ["AXRole", "AXSubrole", "AXTitle", "AXDescription", "AXEnabled", "AXFocused", "AXSelected"] as CFArray
measure("ax.identity_batched", divide: 100) {
    for _ in 0..<100 {
        var value: CFArray?
        precondition(AXUIElementCopyMultipleAttributeValues(boxes[0], keys, [], &value) == .success)
    }
}
measure("ax.press_sequential_10") { for box in boxes { precondition(press(box) == .success) } }
precondition(boxes.allSatisfy(checked))
measure("ax.press_parallel_10") {
    DispatchQueue.concurrentPerform(iterations: boxes.count) { precondition(press(boxes[$0]) == .success) }
}
precondition(!boxes.contains(where: checked))
var setResults = [Int32]()
measure("ax.set_value_10") {
    for box in boxes { setResults.append(AXUIElementSetAttributeValue(box, kAXValueAttribute as CFString, kCFBooleanTrue).rawValue) }
}
result["ax.set_status"] = setResults
result["ax.set_checked"] = boxes.filter(checked).count
let box = boxes[0]
let before = checked(box)
precondition(AXUIElementSetMessagingTimeout(box, 0.008) == .success)
var shortStatus = AXError.failure
let started = now()
measure("ax.press_short_reply") { shortStatus = press(box) }
precondition(AXUIElementSetMessagingTimeout(box, 3) == .success)
while checked(box) == before && now() - started < 500_000_000 {
    Thread.sleep(forTimeInterval: 0.001)
}
result["ax.press_short_status"] = shortStatus.rawValue
result["ax.press_short_changed"] = checked(box) != before
result["ax.press_short_state"] = Double(now() - started) / 1_000_000
print(String(data: try! JSONSerialization.data(withJSONObject: result, options: [.sortedKeys]), encoding: .utf8)!)
'''


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


@contextmanager
def launched(args):
    with subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as proc:
        try:
            yield proc.pid
        finally:
            stop(proc)


def swift(directory, name, source):
    src, out = directory / (name + ".swift"), directory / name
    if not src.exists() or src.read_text() != source or not out.exists():
        src.write_text(source)
        flags = ["-parse-as-library"] if name == "large" else []
        subprocess.run(["swiftc", *flags, "-O", src, "-o", out], check=True)
    return out


class Sample:
    def __init__(self, client):
        self.client = client
        self.ms = {}

    def call(self, label, tool, **args):
        result, seconds = self.client.call("desktop_" + tool, args)
        if label:
            self.ms[label] = seconds * 1000
        text = next(c["text"] for c in result["content"] if c["type"] == "text")
        if result.get("isError"):
            raise RuntimeError(f"{label or tool}: {text}")
        return text, result

    def window(self, pid, title):
        until = time.monotonic() + 12
        while time.monotonic() < until:
            rows = json.loads(self.call(None, "windows", title=title)[0])["windows"]
            for row in rows:
                if row["pid"] == pid and title in row["title"]:
                    return row["id"]
            time.sleep(0.06)
        raise RuntimeError(f"missing window {title!r} of PID {pid}")

    def run(self, label, window, steps=(), expect=None, failure=None, settle=500):
        item = {"id": label, "steps": list(steps)}
        if expect is not None:
            item["expect"] = expect
        data = json.loads(self.call(label, "run", window=window, items=[item], settleMs=settle)[0])
        actual = [row["reason"] for row in data["failures"]]
        if actual != ([failure] if failure else []):
            raise RuntimeError(f"{label}: {data}")
        return data


def step(op, target, **args):
    return {"op": op, "target": target, **args}


def query(role, name):
    return {"role": role, "name": name}


def screenshot(sample, label, **args):
    shot = next(c for c in sample.call(label, "screenshot", **args)[1]["content"] if c["type"] == "image")
    before = time.perf_counter()
    data = base64.b64decode(shot["data"], validate=True)
    sample.ms[label + ".client_base64"] = (time.perf_counter() - before) * 1000
    if not data.startswith(b"\x89PNG\r\n\x1a\n"):
        raise RuntimeError("screenshot is not PNG")


def profile_small(s, window, use_input):
    box = query("checkbox", "Item 1")
    notes = query("textfield", "Notes")
    text = s.call("observe.small", "observe", window=window)[0]
    by_name = {name: ref for _, _, name, ref, _ in parse_tree(text)}
    s.call("observe.diff", "observe", window=window, diff=True)
    text = s.call("find.small", "find", window=window, role="checkbox", name="Item 1")[0]
    if by_name["Item 1"] not in text:
        raise RuntimeError("find did not return the observed checkbox")
    s.call("inspect", "inspect", ref=by_name["Item 1"])
    s.run("run.name", window, [step("press", box)])
    s.run("run.ref", window, [step("press", {"ref": by_name["Item 1"]})])
    s.run("run.expect", window, expect={"target": box, "state": "unchecked"}, settle=0)
    s.run("run.expect_timeout", window, expect={"target": box, "state": "checked"},
          failure="expect_mismatch", settle=25)
    s.run("run.not_found", window, [step("press", query("checkbox", "No Such Box"))], failure="not_found")
    s.run("run.focus", window, [step("focus", notes)])
    s.run("run.set_value", window, [step("setValue", notes, value="Bench")])
    s.run("run.insert_text", window, [step("insertText", notes, text=" Mark")],
          {"target": notes, "equals": "Bench Mark"})
    s.call("menu.list", "menu", window=window, path=["Fixture"])
    s.run("run.menu", window, [{"op": "menu", "path": ["Fixture", "Checked Item"]}])
    screenshot(s, "screenshot.window", window=window)
    screenshot(s, "screenshot.reduced", window=window, maxWidth=320, maxHeight=240)
    if not use_input:
        return
    pad = query("group", "Event Pad")
    s.run("background.click", window, [step("click", pad, background=True)])
    # This is intentionally measured separately: typing without taking the user's
    # focus is supported by some apps, rather than emulated by typing in front.
    s.run("background.click_type", window, [step("click", notes, background=True),
          {"op": "type", "text": "abc", "background": True}])
    s.run("takeover.click", window, [step("click", pad, takeover=True)])
    s.run("takeover.two_clicks", window, [step("click", pad, takeover=True)] * 2)


def independent_checkboxes(s, window, state_path):
    definitions = s.client.request("tools/list")["tools"]
    run_schema = next(tool["inputSchema"] for tool in definitions if tool["name"] == "desktop_run")
    odd = list(range(1, 21, 2))
    items = []
    for number in odd:
        target = query("checkbox", f"Item {number}")
        items.append({"id": number, "steps": [step("press", target)],
                      "expect": {"target": target, "state": "checked"}})
    options = {"unordered": True} if "unordered" in run_schema["properties"] else {}
    data = json.loads(s.call("run.checkboxes_independent_10", "run", window=window,
                             items=items, settleMs=1000, **options)[0])
    if data["done"] != len(items) or data["failures"]:
        raise RuntimeError(f"independent checkbox plan: {data}")
    until = time.monotonic() + 2
    while json.loads(state_path.read_text())["checked"] != odd:
        if time.monotonic() > until:
            raise RuntimeError("the checked items do not match the expected ground truth")
        time.sleep(0.005)
    s.run("run.reset", window, [step("press", query("button", "Reset"))])


def mutate(s, window, command, seed):
    seeded = random.Random(seed)
    for generation in range(2):
        names = [f"Changing {seeded.getrandbits(48):012x}" for _ in range(5)]
        checked = seeded.choices([True, False], k=5)
        change = dict(generation=generation, names=names, checked=checked)
        pending = command.with_suffix(".pending")
        pending.write_text(json.dumps(change))
        pending.replace(command)
        state = command.with_suffix(".state")
        until = time.monotonic() + 2
        while not state.exists() or json.loads(state.read_text()) != change:
            if time.monotonic() > until:
                raise RuntimeError("fixture did not apply mutation")
            time.sleep(0.002)
        output = s.call(f"observe.changed.{generation}", "observe", window=window, maxNodes=2000)[0]
        observed = {name: "(checked)" in line for line in output.splitlines()
                    for _, role, name, _, _ in parse_tree(line)
                    if role == "checkbox" and name and name.startswith("Changing ")}
        if observed != dict(zip(names, checked)):
            raise RuntimeError(f"observe disagreed with fixture: {observed!r} != {dict(zip(names, checked))!r}")
        found = s.call(f"find.changed.{generation}", "find", window=window,
                       role="checkbox", name="Changing ")[0]
        found = {name: "(checked)" in line for line in found.splitlines()
                 for _, role, name, _, _ in parse_tree(line) if role == "checkbox"}
        if found != observed:
            raise RuntimeError(f"find disagreed with fixture: {found!r} != {observed!r}")
        s.call(f"observe.diff_large.{generation}", "observe", window=window, maxNodes=2000, diff=True)


def check_calculator_unused():
    match = subprocess.run(["pgrep", "-f", "/Calculator.app/Contents/MacOS/Calculator$"],
                           stdout=subprocess.DEVNULL, check=False)
    if match.returncode != 1:
        raise RuntimeError("Calculator already runs; refusing to operate on or terminate it")


def profile(binary, fixture, large, probe, directory, seed, include_chrome, use_input):
    before = time.perf_counter()
    client = McpClient(str(binary), stderr=sys.stderr)
    try:
        client.initialize()
        sample = Sample(client)
        sample.ms["server.start"] = (time.perf_counter() - before) * 1000
        sample.call("windows.first", "windows")
        sample.call("windows.warm", "windows")
        sample.call("apps.first", "apps")
        sample.call("apps.warm", "apps")
        with tempfile.TemporaryDirectory(prefix="run-", dir=directory) as temp, ExitStack() as owned:
            temp = Path(temp)
            small_state = temp / "small.json"
            small_pid = owned.enter_context(launched([fixture, small_state]))
            window = sample.window(small_pid, FIXTURE_TITLE)
            sample.call("windows.app", "windows", app="dev.a11y-autopilot.fixture")
            profile_small(sample, window, use_input)
            independent_checkboxes(sample, window, small_state)
            command = temp / "large"
            large_pid = owned.enter_context(launched([large, command]))
            large_win = sample.window(large_pid, "AX Benchmark Large Fixture")
            text = sample.call("observe.large", "observe", window=large_win, maxNodes=2000)[0]
            if len(list(parse_tree(text))) < 1000:
                raise RuntimeError("large fixture exposed fewer than 1000 elements")
            mutate(sample, large_win, command, seed)
            # Probe uses only the owned fixture and leaves it in an arbitrary state.
            sample.ms.update(json.loads(subprocess.check_output([probe, str(small_pid)], text=True, timeout=12)))
        if include_chrome:
            with tempfile.TemporaryDirectory(prefix="chrome-", dir=directory) as temp:
                temp = Path(temp)
                page = temp / "page.html"
                page.write_text("<title>AX Benchmark Chrome</title>" +
                                "".join(f"<button>Benchmark button {i}</button>" for i in range(220)))
                with launched([CHROME, f"--user-data-dir={temp / 'profile'}", "--no-first-run",
                               "--no-default-browser-check", "--force-renderer-accessibility", page.as_uri()]) as pid:
                    chrome_win = sample.window(pid, "AX Benchmark Chrome")
                    text = sample.call("observe.chrome", "observe", window=chrome_win)[0]
                    if "Benchmark button 219" not in text:
                        raise RuntimeError("Chrome did not expose the fixture document")
        check_calculator_unused()
        report = Report()
        scenario_calculator(client, report)
        scenario_checkboxes(client, report)
        for label, row in zip(("run.calculator_10", "run.checkboxes_10"), report.results):
            if not row["ok"]:
                raise RuntimeError(f"{label}: {row}")
            sample.ms[label] = row["client_ms"]
        return sample.ms
    finally:
        client.close()


def table(samples):
    print("| Call | Baseline p50 / max (ms) | Candidate p50 / max (ms) | p50 speedup |")
    print("|---|---:|---:|---:|")
    for key in samples["baseline"][0]:
        if key in {"ax.press_short_status", "ax.set_checked"} or not all(
                type(sample.get(key)) in (int, float) for rows in samples.values() for sample in rows):
            continue
        old, new = ([row[key] for row in samples[side]] for side in ("baseline", "candidate"))
        base, cand = statistics.median(old), statistics.median(new)
        ratio = f"{base / cand:.2f}x" if cand else "n/a"
        print(f"| {key} | {base:.3f} / {max(old):.3f} | {cand:.3f} / {max(new):.3f} | {ratio} |")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=10)
    parser.add_argument("--json", type=Path, required=True)
    parser.add_argument("--skip-chrome", action="store_true")
    parser.add_argument("--skip-input", action="store_true")
    args = parser.parse_args()
    if sys.platform != "darwin" or args.rounds < 1:
        parser.error("run one or more rounds on macOS")
    directory = ROOT / "target" / "benchmark-mac"
    directory.mkdir(parents=True, exist_ok=True)
    tempfile.tempdir = str(directory)
    fixture = Path(build_macos_fixture()) / "Contents" / "MacOS" / "AXCheckboxFixture"
    large = swift(directory, "large", FIXTURE)
    probe = swift(directory, "probe", PROBE)
    samples = {"baseline": [], "candidate": []}
    # Turn a bounded shell timeout into normal Python cleanup of owned apps.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    try:
        for index in range(args.rounds):
            order = ("baseline", "candidate") if index % 2 == 0 else ("candidate", "baseline")
            for side in order:
                print(f"round {index + 1} / {args.rounds}: {side}", flush=True)
                samples[side].append(profile(getattr(args, side).resolve(), fixture, large, probe, directory,
                                             index, not args.skip_chrome, not args.skip_input))
    finally:
        args.json.write_text(json.dumps(samples, indent=2) + "\n")
    table(samples)


if __name__ == "__main__":
    main()
