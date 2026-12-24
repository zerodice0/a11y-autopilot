#!/usr/bin/env python3
"""Differential test of Linux accessibility tracking on a mutable GTK3 app.

    scripts/isolated_session.sh /usr/bin/python3 scripts/verify_tracking.py --binary PATH

Only desktop_run keeps lookup candidates across calls. A separate server
reads the live GTK tree on every step to supply the expected names and states.
On observation steps, compare the tested server's reconstructed live diffs
with that reference; every 25 steps, also check the exact refs on the tested
server. Alternate diff-first and run-first observations, with stretches of
lookup-only steps so observing cannot reseed the lookup tree on every step.

Repeat a failure with its printed seed. Use --no-listbox to exercise the
bulk reader without GtkListBox requiring the ordinary walk.
"""

import argparse
import json
import os
import random
import re
import select
import signal
import subprocess
import sys
import time
from collections import Counter, deque
from contextlib import ExitStack
from pathlib import Path

from mcp_client import McpClient
from verify_live import FIXTURE_TITLE, find_window

FIXTURE = Path(__file__).resolve().parents[1] / "tests" / "fixtures" / "gtk_checkboxes.py"
SECONDARY_TITLE = "AX Checkbox Fixture Secondary"
CHECKPOINT = 25
NODE_LIMIT = 800
MAX_LARGE = 450  # leaves room for the 200-node burst and mutable widgets
KINDS = ("button", "check", "label", "entry")
ADDRESSED = {"button": "button", "check": "checkbox"}
QUOTED = r'"(?:[^"\\]|\\.)*"'
CLIPPED = r"(?:… \(\+\d+ chars\))?"
NODE = re.compile(
    rf'(?P<role>\S+)(?: (?P<name>{QUOTED}){CLIPPED})? \[ref=(?P<ref>e\d+)\]'
    rf'(?:: (?P<value>{QUOTED}){CLIPPED})?(?P<flags>(?: \([a-z]+\))*)(?: actions=(?P<actions>.+))?'
)
FULL = re.compile(r" · (\d+) nodes(?: · no previous observation, full tree)?$")
DIFF = re.compile(r" · diff against the previous observation \(\+(\d+) -(\d+) ~(\d+), (\d+) nodes now\)$")


class TrackingError(RuntimeError):
    pass


def node_fields(body):
    fields = NODE.fullmatch(body)
    if fields is None:
        raise TrackingError(f"invalid node line: {body!r}")
    if fields["role"] == "securetextfield" and fields["value"] is not None:
        raise TrackingError("a secure field exposes its value")
    return fields


def full_tree(text):
    lines = text.splitlines()
    header = FULL.search(lines[0]) if lines else None
    if header is None:
        raise TrackingError(f"expected a full tree, got {text!r}")
    view = {}
    for line in lines[1:]:
        node = line.lstrip(" ")
        if not node.startswith("- "):
            raise TrackingError(f"unexpected full-tree line: {line!r}")
        body = node[2:]
        ref = node_fields(body)["ref"]
        if ref in view:
            raise TrackingError(f"repeated reference {ref} in the full tree")
        view[ref] = body
    if len(view) != int(header[1]) or not 0 < len(view) < NODE_LIMIT:
        raise TrackingError(f"full tree has {len(view)} nodes, header says {header[1]} (limit {NODE_LIMIT})")
    return view


def diff_lines(text):
    lines = text.splitlines()
    header = DIFF.search(lines[0]) if lines else None
    if header is None:
        raise TrackingError(f"expected a diff, got {text!r}")
    wanted = dict(zip("+-~", map(int, header.groups()[:3])))
    if lines[1:] == ["no changes"]:
        lines = lines[:1]
    elif len(lines) == 1 or not any(wanted.values()):
        raise TrackingError(f"diff needs changed lines or 'no changes': {text!r}")
    seen = Counter()
    refs = set()
    changes = []
    for line in lines[1:]:
        marker, body = line[:2], line[2:]
        if marker not in ("+ ", "- ", "~ "):
            raise TrackingError(f"unexpected diff line: {line!r}")
        ref = node_fields(body)["ref"]
        if ref in refs:
            raise TrackingError(f"repeated reference {ref} in the diff")
        refs.add(ref)
        seen[marker[0]] += 1
        changes.append((marker[0], ref, body))
    count = int(header[4])
    if any(seen[marker] != n for marker, n in wanted.items()) or not 0 < count < NODE_LIMIT:
        raise TrackingError(f"diff header does not match its lines, or tree was cut: {text!r}")
    return count, changes


def apply_diff(view, text):
    count, changes = diff_lines(text)
    result = view.copy()
    for marker, ref, body in changes:
        previous = result.get(ref)
        if (marker == "+" and previous is None) or (marker == "~" and previous is not None and previous != body):
            result[ref] = body
        elif marker == "-" and previous == body:
            del result[ref]
        else:
            raise TrackingError(f"invalid diff operation {marker} {body}; previously {previous!r}")
    if len(result) != count:
        raise TrackingError(f"applied diff has {len(result)} nodes, header says {count}")
    return result


def difference(got, expected, *, ignore_refs, inactive):
    def normalized(view):
        lines = Counter()
        for body in view.values():
            fields = node_fields(body)
            if inactive:
                start, end = fields.span("flags")
                flags = fields["flags"].replace(" (focused)", "")
                body = body[:start] + flags + body[end:]
            if ignore_refs:
                start, end = fields.span("ref")
                body = body[:start - len(" [ref=")] + body[end + 1:]
            lines[body] += 1
        return lines

    actual, wanted = normalized(got), normalized(expected)
    return "\n".join(
        [f"  A only x{n}: {line}" for line, n in sorted((actual - wanted).items())]
        + [f"  reference only x{n}: {line}" for line, n in sorted((wanted - actual).items())]
    )


class Fixture:
    def __init__(self, large, no_listbox):
        flags = ["--no-listbox"] if no_listbox else []
        self.proc = subprocess.Popen(
            ["/usr/bin/python3", FIXTURE, "--commands", "--large", str(large), *flags],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )

    def command(self, command, *, invalid=False):
        self.proc.stdin.write(json.dumps(command) + "\n")
        self.proc.stdin.flush()
        if not select.select([self.proc.stdout], [], [], 10)[0]:
            raise TrackingError(f"fixture did not answer {command}")
        line = self.proc.stdout.readline()
        if not line:
            raise TrackingError(f"fixture closed stdout while applying {command} (exit {self.proc.poll()})")
        reply = json.loads(line)
        if ("error" in reply) != invalid:
            raise TrackingError(f"fixture command {command}: {reply.get('error', 'expected an error')}")
        if reply["children"] != len(reply["playground"]):
            raise TrackingError(f"wrong child count after {command}: {reply['children']}")
        return reply

    def status(self):
        return self.command({"op": "status"})

    def close(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        for stream in (self.proc.stdin, self.proc.stdout):
            stream.close()


def observe(client, window, *, diff=False):
    result, _ = client.call("desktop_observe", {"window": window, "diff": diff})
    text = "".join(c["text"] for c in result["content"] if c["type"] == "text")
    if result.get("isError"):
        raise TrackingError(f"desktop_observe {window}: {text}")
    return text


def probe_start(state):
    return 2 if state["playground"][1]["kind"] == "listbox" else 1


def mutable_widgets(state):
    """Keep the notebook, list box and the three lookup probe widgets fixed."""
    first = probe_start(state) + 3
    for i, widget in enumerate(state["playground"][first:], first):
        if widget["name"].startswith("Burst label "):
            continue
        yield {"index": i}, widget
        for j, child in enumerate(widget.get("children", [])):
            yield {"box": i, "index": j}, child


class Mutations:
    def __init__(self, rng):
        self.rng = rng
        self.counts = Counter()
        self.serial = 0

    def name(self):
        self.serial += 1
        return f'Mutable {self.serial} "한" [ref=e42] (focused)'

    def choose(self, state, current_ops):
        rng = self.rng
        choices = []

        def offer(key, op, weight=1, **arguments):
            choices.append((key, weight, {"op": op, **arguments}))

        widgets = list(mutable_widgets(state))
        top = [p for p, w in widgets if "box" not in p]
        boxes = [p["index"] for p, w in widgets if w["kind"] == "box"]
        first = probe_start(state) + 3
        normal_end = first + len(top)
        if len(top) < 18:
            for kind in KINDS:
                for method in ("pack", "container"):
                    offer(f"add:{kind}:{method}", "add", index=rng.randint(first, normal_end), kind=kind, method=method)
            if len(boxes) < 4:
                offer("add_box", "add_box", 2, index=rng.randint(first, normal_end), method=rng.choice(("pack", "container")))
        leaf = [(p, w) for p, w in widgets if w["kind"] != "box"]
        if leaf:
            p, w = rng.choice(leaf)
            offer("remove", "remove", 3, **p)
            offer("rename", "rename", 3, **p)
            offer("clear", "clear", **p)
            offer("relabel_burst", "relabel_burst", **p)
            offer("sensitive", "sensitive", 2, **p, enabled=not w["sensitive"])
            offer("visible", "visible", 2, **p, visible=not w["visible"])
            if boxes:
                sources = [(p, w) for p, w in leaf if len(boxes) > 1 or p.get("box") != boxes[0]]
                if len(top) < 18:
                    sources = leaf
                if sources:
                    p, _ = rng.choice(sources)
                    destinations = [i for i in boxes if i != p.get("box")]
                    if "box" in p and len(top) < 18:
                        destinations.append(None)
                    dest = rng.choice(destinations)
                    end = normal_end if dest is None else len(state["playground"][dest]["children"])
                    offer("move", "move", 2, **p, to_box=dest, to_index=rng.randint(first if dest is None else 0, end))
        if len(top) >= 2:
            p = rng.choice(top)
            offer("reorder", "reorder", 2, **p, to=rng.choice([i for i in range(first, normal_end) if i != p["index"]]))
        if boxes:
            i = rng.choice(boxes)
            offer("remove_box", "remove", index=i)
            offer("container_sensitive:box", "container_sensitive", 2, box=i, enabled=not state["playground"][i]["sensitive"])
        for kind, op in (("check", "check"), ("entry", "text")):
            targets = [(p, w) for p, w in leaf if w["kind"] == kind]
            if targets:
                p, w = rng.choice(targets)
                offers = {"checked": not w["checked"]} if op == "check" else {"text": f'Entry "값" {rng.randrange(10000)}'}
                offer(op, op, 2, **p, **offers)
        offer("container_sensitive", "container_sensitive", enabled=not state["sensitive"])
        offer("page", "page", index=rng.choice([i for i in range(3) if i != state["playground"][0]["page"]]))
        if state["playground"][1]["kind"] == "listbox":
            offer("select", "select", index=rng.choice([i for i in range(3) if i != state["playground"][1]["row"]]))
        if not current_ops.intersection(("burst_add", "burst_remove")):
            key = "burst_add" if normal_end == state["children"] else "burst_remove"
            offer(key, key)
        if not current_ops.intersection(("open_window", "close_window")):
            key = "close_window" if state["secondaryOpen"] else "open_window"
            offer(key, key)
        # Give every applicable type a turn before settling into weighted random churn.
        choices = [row for row in choices if not self.counts[row[0]]] or choices
        key, _, command = rng.choices(choices, weights=[row[1] for row in choices])[0]
        if command["op"] in ("add", "add_box", "rename", "relabel_burst"):
            command["name"] = self.name()
        self.counts[key] += 1
        return command


def identities(view):
    result = {}
    for body in view.values():
        fields = node_fields(body)
        if fields["name"] is not None:
            name = json.loads(fields["name"])
            if name.strip():
                result.setdefault((fields["role"], name), []).append(fields)
    return result


def press_item(item_id, role, name):
    return {"id": item_id, "steps": [{"op": "press", "target": {"role": role, "name": name}}]}


def check_run(client, window, items, expected_failures=()):
    report, _, is_error = client.call_json("desktop_run", {"window": window, "items": items, "settleMs": 250})
    entries = report.get("failures")
    failures = (
        tuple((f.get("id"), f.get("reason"), f.get("step"), f.get("op")) for f in entries)
        if isinstance(entries, list) else None
    )
    if (is_error or report.get("window") != window or report.get("total") != len(items)
            or report.get("done") != len(items) - len(expected_failures) or "stopped" in report or "notRun" in report
            or failures != expected_failures):
        raise TrackingError(f"lookup for {items!r}: {report!r}")


def press_target(by_name, state, rng):
    if rng.random() >= 0.25:
        return None
    candidates = []
    for location, widget in mutable_widgets(state):
        identity = (ADDRESSED.get(widget["kind"]), widget["name"])
        fields = by_name.get(identity, [])
        parent = state["playground"][location["box"]] if "box" in location else None
        visible = widget["visible"] and (parent is None or parent["visible"])
        if len(fields) == 1 and visible and " (disabled)" not in fields[0]["flags"] and fields[0]["actions"]:
            candidates.append(identity)
    return rng.choice(candidates) if candidates else None


def rotate_probes(state, step):
    # Alternate boxes so the silent pack_start increases the child count of an
    # existing box by one, rather than cancelling a removal in the same box.
    start = probe_start(state)
    current = start + (step - 1) % 2
    other = start + step % 2
    removed = start + 2
    for index in reversed(range(len(state["playground"][other]["children"]))):
        yield {"op": "remove", "box": other, "index": index}
    yield {"op": "remove", "index": removed}
    yield {"op": "add", "kind": "button", "index": removed, "name": f"Tracking removed {step}", "method": "container"}
    yield {"op": "add", "kind": "button", "box": other, "index": 0, "name": f"Tracking duplicate {step + 1}", "method": "container"}
    yield {"op": "add", "kind": "button", "box": current, "index": 1, "name": f"Tracking duplicate {step}", "method": "pack"}


def lookup(client, window, prior, current, step, rng):
    added = current.keys() - prior.keys()
    removed = prior.keys() - current.keys()
    duplicate = ("button", f"Tracking duplicate {step}")
    new_probes = {("button", f"Tracking removed {step}"), ("button", f"Tracking duplicate {step + 1}")}
    if (len(prior.get(duplicate, [])) != 1 or len(current.get(duplicate, [])) != 2
            or ("button", f"Tracking removed {step - 1}") not in removed
            or not new_probes <= added or any(len(current[key]) != 1 for key in new_probes)):
        raise TrackingError("live observations do not show the expected lookup probe mutations")

    def state_items(keys):
        return [
            {
                "id": f"{role} {name}",
                "expect": {
                    "target": {"role": role, "name": name},
                    "state": "disabled" if " (disabled)" in current[role, name][0]["flags"] else "enabled",
                },
            }
            for role, name in keys
        ]

    def failure_group(keys, reason):
        items = [press_item(f"{role} {name}", role, name) for role, name in sorted(keys)]
        return items, tuple((item["id"], reason, 0, "press") for item in items)

    stable_unique = sorted(key for key in current.keys() & prior.keys() if len(current[key]) == 1)
    disabled = [key for key in stable_unique if " (disabled)" in current[key][0]["flags"]]
    # Include a disabled candidate when available, without sampling it twice.
    selected = [rng.choice(disabled)] if disabled else []
    pool = [key for key in stable_unique if key not in selected]
    selected += rng.sample(pool, min(4 - len(selected), len(pool)))
    if len(selected) < 2:
        raise TrackingError("not enough unique live lookup candidates")

    new_unique = sorted(key for key in added if len(current[key]) == 1)
    new_ambiguous = {key for key, matches in current.items() if len(matches) > 1 and len(prior.get(key, [])) < 2}
    groups = [
        (state_items(selected), ()),
        (state_items(new_unique), ()),
        failure_group(removed, "not_found"),
        failure_group(new_ambiguous, "ambiguous"),
    ]
    # Each kind gets a chance to run first, before a miss or a successful read
    # of another target can refresh the kept tree.
    first = (step - 1) % len(groups)
    for items, failures in groups[first:] + groups[:first]:
        check_run(client, window, items, failures)


def check_presses(state, expected):
    if Counter(state["presses"]) != expected:
        raise TrackingError(f"actual press counts: {state['presses']!r}; expected {dict(expected)!r}")


def windows(client, fixture):
    result, _, is_error = client.call_json("desktop_windows", {})
    if is_error:
        raise TrackingError(f"desktop_windows: {result}")
    return {row["title"]: row["id"] for row in result["windows"] if row["pid"] == fixture.proc.pid}


def compare_diff(a, wa, b, wb, view, reference, fixture, step):
    view = apply_diff(view, observe(a, wa, diff=True))
    state = fixture.status()
    mismatch = difference(view, reference, ignore_refs=True, inactive=not state["active"])
    if not mismatch:
        return view, reference, state, False
    # GTK can queue accessibility updates after replying. Compare fresh reads
    # on both servers, preserving A's diff baseline across the retry.
    time.sleep(0.05)
    view = apply_diff(view, observe(a, wa, diff=True))
    reference = full_tree(observe(b, wb))
    state = fixture.status()
    after_retry = difference(view, reference, ignore_refs=True, inactive=not state["active"])
    if after_retry:
        raise TrackingError(f"diff vs live tree before retry:\n{mismatch}\nafter retry:\n{after_retry}")
    print(f"step {step}: tree difference resolved after one retry", flush=True)
    return view, reference, state, True


def compare_find(client, window, reference, state, name):
    result, _ = client.call("desktop_find", {"window": window, "role": "button", "name": name})
    text = "".join(item["text"] for item in result.get("content", []) if item["type"] == "text")
    if result.get("isError"):
        raise TrackingError(f"desktop_find: {text}")
    got = {}
    for line in text.splitlines():
        if line.startswith("- "):
            fields = node_fields(line[2:])
            got[fields["ref"]] = line[2:]
        elif line != "no matching elements":
            raise TrackingError(f"desktop_find: unexpected result: {line!r}")
    expected = {
        ref: body for ref, body in reference.items()
        if (fields := node_fields(body))["role"] == "button"
        and fields["name"] is not None
        and name.lower() in json.loads(fields["name"]).lower()
    }
    mismatch = difference(got, expected, ignore_refs=True, inactive=not state["active"])
    if mismatch:
        raise TrackingError(f"find {name!r} vs live tree:\n{mismatch}")


def verify(args, stack, context):
    fixture = Fixture(args.large, args.no_listbox)
    stack.callback(fixture.close)
    rng = random.Random(args.seed)
    mutations = Mutations(rng)
    state = fixture.command({"op": "status"})
    fixture.command({"op": "invalid"}, invalid=True)
    fixture.command({"op": "remove", "index": state["children"]}, invalid=True)
    a = McpClient(binary=args.binary)
    stack.callback(a.close)
    a.initialize()
    b = McpClient(binary=args.live_binary or args.binary)
    stack.callback(b.close)
    b.initialize()

    def primary(client):
        return find_window(client, lambda row: row["pid"] == fixture.proc.pid and row["title"] == FIXTURE_TITLE)["id"]

    wa, wb = primary(a), primary(b)
    view = full_tree(observe(a, wa, diff=True))
    reference = full_tree(observe(b, wb))
    prior = identities(reference)
    retries = presses = diff_steps = 0
    for step in range(1, args.steps + 1):
        context["step"] = step
        ops = set()
        for _ in range(rng.randint(1, 4)):
            command = mutations.choose(state, ops)
            context["commands"].append(command)
            state = fixture.command(command)
            ops.add(command["op"])

        for command in rotate_probes(state, step):
            context["commands"].append(command)
            state = fixture.command(command)

        if ops.intersection(("open_window", "close_window")):
            expected_titles = {FIXTURE_TITLE, SECONDARY_TITLE} if state["secondaryOpen"] else {FIXTURE_TITLE}
            for client, primary_id in ((a, wa), (b, wb)):
                rows = windows(client, fixture)
                if rows.keys() != expected_titles or rows[FIXTURE_TITLE] != primary_id:
                    raise TrackingError(f"bad window set after opening or closing a second window: {rows!r}")

        reference = full_tree(observe(b, wb))
        checkpoint = step % CHECKPOINT == 0
        observe_a = (step - 1) // 5 % 2 == 0 or checkpoint
        diff_first = observe_a and step % 2 == 1 and not checkpoint
        diff_steps += observe_a
        if diff_first:
            view, reference, state, retried = compare_diff(a, wa, b, wb, view, reference, fixture, step)
            retries += retried

        by_name = identities(reference)
        expected_presses = Counter(state["presses"])
        lookup(a, wa, prior, by_name, step, rng)
        state = fixture.status()
        check_presses(state, expected_presses)
        target = press_target(by_name, state, rng)
        if target is not None:
            role, name = target
            context["commands"].append({"press": name})
            check_run(a, wa, [press_item("live press", role, name)])
            expected_presses[name] += 1
            presses += 1
            state = fixture.status()
            check_presses(state, expected_presses)
            if observe_a and not diff_first:
                reference = full_tree(observe(b, wb))

        if observe_a and not diff_first:
            view, reference, state, retried = compare_diff(a, wa, b, wb, view, reference, fixture, step)
            retries += retried
            if retried:
                by_name = identities(reference)
        prior = by_name

        if step % 3 == 0:
            # Exercise duplicated, missing and renamed button searches as
            # the candidate's own window history changes across calls.
            for name in (f"Tracking duplicate {step}", f"Tracking removed {step - 1}"):
                compare_find(a, wa, reference, state, name)

        if checkpoint:
            live = full_tree(observe(a, wa))
            mismatch = difference(live, reference, ignore_refs=True, inactive=not state["active"])
            if mismatch:
                raise TrackingError(f"plain observe vs live tree:\n{mismatch}")
            mismatch = difference(view, live, ignore_refs=False, inactive=not state["active"])
            if mismatch:
                raise TrackingError(f"reconstructed diff vs plain on A (including refs):\n{mismatch}")
            count, changes = diff_lines(observe(a, wa, diff=True))
            if changes or count != len(live):
                raise TrackingError(f"diff immediately after a plain observe on A was not empty: {changes!r}")
            view = live

    coverage = (
        {f"add:{kind}:{method}" for kind in KINDS for method in ("pack", "container")}
        | {"add_box", "remove_box", "remove", "rename", "clear", "relabel_burst", "sensitive", "visible",
           "check", "text", "move", "reorder", "container_sensitive", "container_sensitive:box", "page",
           "burst_add", "burst_remove", "open_window", "close_window"}
    )
    if not args.no_listbox:
        coverage.add("select")
    print(f"commands: {json.dumps({key: mutations.counts[key] for key in sorted(coverage)})}")
    if args.steps >= 100 and (coverage - mutations.counts.keys() or not presses):
        raise TrackingError(f"missing coverage: {sorted(coverage - mutations.counts.keys())}, presses={presses}")
    print(f"PASS seed={args.seed} steps={args.steps} diff_steps={diff_steps} retries={retries} presses={presses}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--binary", required=True, type=Path, metavar="PATH")
    parser.add_argument("--live-binary", type=Path, metavar="PATH", help="independent binary for fresh reference observations")
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--steps", type=int, default=300)
    parser.add_argument("--large", type=int, default=100)
    parser.add_argument("--no-listbox", action="store_true", help="leave GtkListBox out to exercise the bulk reader")
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    if args.live_binary is not None:
        args.live_binary = args.live_binary.resolve()
    for binary in filter(None, (args.binary, args.live_binary)):
        if not binary.is_file() or not os.access(binary, os.X_OK):
            parser.error(f"{binary}: not an executable file")
    if args.steps < 1 or not 0 <= args.large <= MAX_LARGE:
        parser.error(f"--steps must be positive and --large must be between 0 and {MAX_LARGE}")
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    context = {"step": 0, "commands": deque(maxlen=12)}
    try:
        with ExitStack() as stack:
            verify(args, stack, context)
    except Exception as e:
        print(f"FAIL seed={args.seed} step={context['step']}: {type(e).__name__}: {e}", file=sys.stderr)
        print(f"last commands: {json.dumps(list(context['commands']), ensure_ascii=False)}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
