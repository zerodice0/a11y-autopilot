#!/usr/bin/env python3
"""Exercise secure input in the owned AppKit, GTK3, or isolated GTK4 fixture."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import time

from mcp_client import McpClient
from verify_live import Fixture, IS_MAC, ROOT, find_window, observe, parse_tree, run_plan


class Gtk4Fixture(Fixture):
    def __enter__(self):
        script = Path(ROOT) / "tests" / "fixtures" / "gtk4_controls.py"
        self.proc = subprocess.Popen([os.environ.get("FIXTURE_PYTHON", "/usr/bin/python3"), script, self.state_path, "--password-focus"])
        try:
            self.window = find_window(self.client, lambda row: row.get("pid") == self.proc.pid)["id"]
            self.pid = self.proc.pid
            return self
        except BaseException:
            self.proc.terminate()
            self.__exit__()
            raise


def verify(binary, fixture, allow):
    client = McpClient(binary, {"A11Y_AUTOPILOT_ALLOW_SECURE_INPUT": str(int(allow)), "A11Y_AUTOPILOT_TAKEOVER": ""})
    secrets = ("hunter2", "verification-secret", "unaddressed-secret", "replacement-secret")
    try:
        client.initialize()
        with fixture(client) as fx:
            deadline = time.monotonic() + 3
            refs = []
            while not refs:
                snapshot = observe(client, fx.window)
                refs = [(depth, ref) for depth, role, _, ref, value in parse_tree(snapshot) if role == "securetextfield" and value is None]
                assert all(secret not in snapshot for secret in secrets), "password material leaked into the snapshot"
                if time.monotonic() >= deadline:
                    break
                if not refs:
                    time.sleep(0.05)
                    fx.window = find_window(client, lambda row: row.get("pid") == fx.pid)["id"]
            assert refs, "the fixture did not expose a redacted password field"
            ref = max(refs)[1]
            assert fx.wait_state(lambda state: state["passwordLength"] == 7)["passwordLength"] == 7

            def step(op, *, target=True, expected=None, required_length=None, **kwargs):
                if target:
                    kwargs["target"] = {"ref": ref}
                data, _, error = run_plan(client, fx.window, [{"steps": [{"op": op, **kwargs}]}])
                serialized = json.dumps(data)
                assert all(secret not in serialized for secret in secrets), f"{op}: password material leaked"
                reasons = [failure["reason"] for failure in data.get("failures", [])]
                assert not error, f"{op}: tool error {data.get('error')}"
                if expected is None:
                    assert data["done"] == 1, f"{op}: {reasons}"
                else:
                    assert len(reasons) == 1 and reasons[0] in expected, f"{op}: {reasons}"
                if required_length is not None:
                    length = fx.wait_state(lambda state: state["passwordLength"] == required_length)["passwordLength"]
                    assert length == required_length, f"{op}: observed length {length}; expected {required_length}"
                return data

            denied = ("secure_field", "secure_input")
            candidates = {len(secrets[1]), 7 + len(secrets[1])} if allow else {7}
            step("type", text=secrets[1], takeover=True, expected=None if allow else denied)
            inserted = fx.wait_state(lambda state: state["passwordLength"] in candidates)["passwordLength"]
            assert inserted in candidates, f"type: observed length {inserted}; expected one of {candidates}"
            step("key", key="backspace", takeover=True, expected=None if allow else denied, required_length=inserted - int(allow))
            if allow:
                step("activate", takeover=True, target=False)
                step("type", text=secrets[2], target=False, takeover=True, expected=("secure_field",), required_length=inserted - 1)
            step("setValue", value=secrets[3], expected=None if allow else denied, required_length=len(secrets[3]) if allow else 7)
            step("insertText", text="X", expected=None if allow else denied, required_length=len(secrets[3]) + 1 if allow else 7)
            step("read", expected=("secure_field",))
            data, _, error = client.call_json("desktop_inspect", {"ref": ref})
            assert not error and "value" not in data, "inspect returned a secure value"
            assert all(secret not in json.dumps(data) for secret in secrets), "inspect returned password material"
            data, _, error = run_plan(client, fx.window, [{"expect": {"target": ref, "equals": secrets[3]}}], observe=True)
            assert not error and data["failures"][0]["reason"] == "secure_field"
            assert all(secret not in json.dumps(data) for secret in secrets), "expect or observation returned password material"
    finally:
        client.close()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", required=True)
    parser.add_argument("--gtk4", action="store_true")
    args = parser.parse_args()
    if not IS_MAC and (not os.environ.get("XDG_CURRENT_DESKTOP") == "Openbox" or not os.environ.get("XAUTHORITY", "").startswith(os.environ.get("XDG_RUNTIME_DIR", "?") + "/")):
        parser.error("run Linux verification through scripts/isolated_x11.sh")
    fixture = Gtk4Fixture if args.gtk4 else Fixture
    for allow in (False, True):
        verify(args.bin, fixture, allow)
        print(f"{'AppKit' if IS_MAC else 'GTK4' if args.gtk4 else 'GTK3'}: {'opt-in' if allow else 'default'} passed", flush=True)


if __name__ == "__main__":
    main()
