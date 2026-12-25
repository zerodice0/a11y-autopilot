#!/usr/bin/env python3
"""Minimal MCP stdio client for a11y-autopilot.

Used by the live verification scripts and handy for ad-hoc calls:

    scripts/mcp_client.py windows '{"app": "Calculator"}'
    scripts/mcp_client.py observe '{"window": "w1"}'      # each call starts a fresh server

For several calls against one server (refs and window ids persist), import
`McpClient` and keep it open.
"""

import json
import os
import queue
import subprocess
import sys
import threading
import time

DEFAULT_BIN = os.path.join(os.path.dirname(__file__), "..", "target", "debug", "a11y-autopilot")


class McpError(RuntimeError):
    pass


class McpClient:
    def __init__(self, binary=None, env=None, stderr=None):
        binary = binary or os.environ.get("A11Y_AUTOPILOT_BIN") or DEFAULT_BIN
        full_env = dict(os.environ)
        if env:
            full_env.update(env)
        self.proc = subprocess.Popen(
            [binary],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=stderr,
            env=full_env,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        self._next_id = 0
        self._inbox = queue.Queue()
        self._pending = {}
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()

    def _read_loop(self):
        for line in self.proc.stdout:
            line = line.strip()
            if line:
                self._inbox.put(json.loads(line))
        self._inbox.put(None)

    def send(self, message):
        self.proc.stdin.write(json.dumps(message, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()

    def notify(self, method, params=None):
        message = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            message["params"] = params
        self.send(message)

    def send_request(self, method, params=None):
        self._next_id += 1
        message = {"jsonrpc": "2.0", "id": self._next_id, "method": method}
        if params is not None:
            message["params"] = params
        self.send(message)
        return self._next_id

    def wait_response(self, request_id, timeout=60):
        if request_id in self._pending:
            return self._pending.pop(request_id)
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise McpError(f"timed out waiting for response {request_id}")
            try:
                message = self._inbox.get(timeout=remaining)
            except queue.Empty:
                raise McpError(f"timed out waiting for response {request_id}")
            if message is None:
                raise McpError("server closed the output stream")
            if message.get("id") == request_id:
                return message
            if "id" in message:
                self._pending[message["id"]] = message

    def request(self, method, params=None, timeout=60):
        response = self.wait_response(self.send_request(method, params), timeout)
        if "error" in response:
            raise McpError(f"{method}: {response['error']}")
        return response["result"]

    def initialize(self):
        result = self.request(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "a11y-autopilot-scripts", "version": "0"},
            },
        )
        self.notify("notifications/initialized")
        return result

    def call(self, tool, arguments=None, timeout=60):
        """Returns (result, seconds). `result` is the CallToolResult object."""
        started = time.perf_counter()
        result = self.request("tools/call", {"name": tool, "arguments": arguments or {}}, timeout)
        return result, time.perf_counter() - started

    def call_json(self, tool, arguments=None, timeout=60):
        """Calls a tool whose text content is JSON; returns (parsed, seconds, is_error)."""
        result, seconds = self.call(tool, arguments, timeout)
        text = next((c["text"] for c in result["content"] if c["type"] == "text"), "")
        return json.loads(text), seconds, result.get("isError", False)

    def close(self):
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()


def main(argv):
    if len(argv) < 2:
        print(__doc__)
        return 2
    tool = argv[1]
    if not tool.startswith("desktop_"):
        tool = "desktop_" + tool
    arguments = json.loads(argv[2]) if len(argv) > 2 else {}
    client = McpClient(stderr=sys.stderr)
    try:
        client.initialize()
        result, seconds = client.call(tool, arguments)
    finally:
        client.close()
    for item in result["content"]:
        if item["type"] == "text":
            print(item["text"])
        else:
            print(f"<{item['type']} {item.get('mimeType', '')} {len(item.get('data', ''))} base64 chars>")
    print(f"-- {seconds * 1000:.0f} ms, isError={result.get('isError')}", file=sys.stderr)
    return 1 if result.get("isError") else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
