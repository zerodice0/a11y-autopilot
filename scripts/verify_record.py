#!/usr/bin/env python3
"""Verify desktop_record with an isolated Linux desktop or Mac Studio's desk lock.

Linux: scripts/isolated_{session,x11}.sh /usr/bin/python3 scripts/verify_record.py
Umbriel: dbus-run-session -- /usr/bin/python3 scripts/verify_record.py --umbriel /path/to/umbriel --work-dir /short/absolute/agent-work/path
macOS: desk python3 scripts/verify_record.py --work-dir /absolute/agent-work/path
"""

import argparse
import base64
import math
import os
from pathlib import Path
import statistics
import struct
import subprocess
import sys
import tempfile
import time
import wave
from contextlib import ExitStack

from mcp_client import McpClient

HERE = Path(__file__).resolve().parent
TITLE = "A11y recording fixture"
RATE = 48000
FREQUENCY = 701
TONE_PEAK = 0.035

MAC_FIXTURE = r'''
import AppKit
import AVFAudio
let app = NSApplication.shared
if CommandLine.arguments.contains("--front") {
    print(NSWorkspace.shared.frontmostApplication?.bundleIdentifier ?? "(none)")
    exit(0)
}
let directory = CommandLine.arguments[1]
final class Fixture: NSView {
    var tick = 0
    override func draw(_ rect: NSRect) {
        NSColor(srgbRed: CGFloat((tick * 11) % 44) / 64 + 0.14,
                green: 0.27, blue: 0.63, alpha: 1).setFill()
        bounds.fill()
        NSColor.white.setFill()
        NSRect(x: CGFloat((tick * 29) % 280), y: 50, width: 72, height: 72).fill()
    }
}
app.setActivationPolicy(.accessory)
let window = NSWindow(contentRect: NSRect(x: 120, y: 160, width: 420, height: 280),
                      styleMask: [.titled, .closable], backing: .buffered, defer: false)
window.title = "A11y recording fixture"
let view = Fixture(frame: .zero)
window.contentView = view
window.orderFrontRegardless()
var player: AVAudioPlayer?
let request = directory + "/start-tone"
let ready = directory + "/tone-ready"
Timer.scheduledTimer(withTimeInterval: 0.047, repeats: true) { _ in
    if FileManager.default.fileExists(atPath: request) {
        if player == nil {
            player = try? AVAudioPlayer(contentsOf: URL(fileURLWithPath: directory + "/tone.wav"))
            if player?.play() == true {
                FileManager.default.createFile(atPath: ready, contents: Data())
            }
        }
    } else if player != nil {
        player?.stop()
        player = nil
    }
    if !FileManager.default.fileExists(atPath: directory + "/freeze") {
        view.tick += 1
        view.needsDisplay = true
    }
}
app.run()
'''


def gtk_fixture(directory):
    import gi
    gi.require_version("Gtk", "3.0")
    from gi.repository import GLib, Gtk

    win = Gtk.Window(title=TITLE)
    win.set_default_size(420, 280)
    drawing = Gtk.DrawingArea()
    tick = 0

    def draw(_widget, cr):
        cr.set_source_rgb(((tick * 11) % 44) / 64 + 0.14, 0.27, 0.63)
        cr.paint()
        cr.set_source_rgb(1, 1, 1)
        cr.rectangle((tick * 29) % 280, 50, 72, 72)
        cr.fill()

    def advance():
        nonlocal tick
        if not (directory / "freeze").exists():
            tick += 1
            drawing.queue_draw()
        return True

    drawing.connect("draw", draw)
    win.add(drawing)
    win.show_all()
    GLib.timeout_add(47, advance)
    Gtk.main()


def stop(process):
    if process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=2)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=2)


def child(stack, argv, **kwargs):
    process = subprocess.Popen(argv, **kwargs)
    stack.callback(stop, process)
    return process


def until(operation, timeout=8):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = operation()
        if result:
            return result
        time.sleep(0.03)
    raise AssertionError("fixture did not reach the expected state")


def call(mcp, tool, arguments):
    result, _ = mcp.call(tool, arguments)
    assert not result.get("isError"), result
    return result.get("structuredContent"), result["content"]


def expect_error(mcp, arguments, expected):
    value, _, error = mcp.call_json("desktop_record", arguments)
    assert error and value["error"] == expected, value
    return value["message"]


def assert_png(data):
    assert data[:8] == b"\x89PNG\r\n\x1a\n"
    return struct.unpack_from(">II", data, 16)


def frames(mcp, binary, directory, stack):
    if sys.platform != "darwin":
        if os.environ.get("XDG_CURRENT_DESKTOP") == "KDE":
            applications = Path(os.environ["XDG_DATA_HOME"]) / "applications"
            applications.mkdir(parents=True, exist_ok=True)
            (applications / "io.github.zerodice0.A11yAutopilot.desktop").write_text(
                f"[Desktop Entry]\nType=Application\nName=a11y-autopilot\nExec={binary}\n"
                "NoDisplay=true\nX-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n",
                encoding="utf-8",
            )
        child(stack, [sys.executable, __file__, "--gtk-fixture", str(directory)])

    def find():
        value, _, error = mcp.call_json("desktop_windows", {"title": TITLE})
        if error:
            return None
        return next((win["id"] for win in value["windows"] if win["title"] == TITLE), None)

    window = until(find)
    # The accessibility bus can list a window before the compositor maps it.
    until(lambda: not mcp.call("desktop_screenshot", {"window": window})[0].get("isError"))
    args = {"kind": "frames", "window": window, "count": 8, "fps": 8, "maxWidth": 360, "maxHeight": 240}
    expect_error(mcp, {**args, "count": 121}, "invalid_arguments")
    expect_error(mcp, {**args, "saveTo": "relative"}, "invalid_arguments")
    saved, content = call(mcp, "desktop_record", {**args, "saveTo": str(directory / "png")})
    data = saved["frames"]
    assert not any(chunk["type"] == "image" for chunk in content), content[0]["type"]
    images = [Path(frame["path"]).read_bytes() for frame in data]
    assert len(data) == len(images) == 8
    assert len(set(images)) >= 5, [frame["changed"] for frame in data]
    assert len({f["frame"] for f in data}) == 8
    assert [f["number"] for f in data] == list(range(1, 9))
    assert all(f["coordinates"] for f in data), data
    for i, (frame, image) in enumerate(zip(data, images)):
        assert assert_png(image) == (frame["width"], frame["height"])
        assert frame["changed"] == (i == 0 or image != images[i - 1]), frame
    spacing = [b["elapsedMs"] - a["elapsedMs"] for a, b in zip(data, data[1:])]
    assert all(80 <= ms <= 230 for ms in spacing), spacing
    assert abs(statistics.median(spacing) - 125) <= 35, spacing
    found, _ = mcp.call("desktop_find", {"window": window, "at": {"x": 25, "y": 55, "frame": data[0]["frame"]}})
    if found.get("isError"):
        assert found["structuredContent"]["error"] not in {"unknown_frame", "no_coordinates", "wrong_window"}, found
    expect_error(mcp, {**args, "saveTo": str(directory / "png")}, "file_exists")
    assert Path(data[0]["path"]).read_bytes() == images[0]

    (directory / "freeze").touch()
    time.sleep(0.25)
    static, content = call(mcp, "desktop_record", {**args, "count": 120, "durationMs": 400})
    data = static["frames"]
    assert len(data) == 4 and data[0]["changed"] and not any(f["changed"] for f in data[-2:]), data
    # The compositor may have one final redraw queued when the fixture freezes.
    # Only the initial and any final changed frame belong in the sheet.
    images = [base64.b64decode(chunk["data"]) for chunk in content if chunk["type"] == "image"]
    assert len(images) == 1 and all(("sheet" in f) == f["changed"] for f in data), data
    tiles = [f["sheet"] for f in data if "sheet" in f]
    assert assert_png(images[0]) == (max(t["x"] + t["width"] for t in tiles),
                                     max(t["y"] + t["height"] for t in tiles)), data
    if sys.platform != "darwin":
        whole, _ = call(mcp, "desktop_record", {"kind": "frames", "display": "active", "count": 2, "fps": 10, "maxWidth": 260})
        assert len(whole["frames"]) == 2 and all(f["coordinates"] for f in whole["frames"]), whole

    destination = directory / "cancel-frames"
    request = mcp.send_request("tools/call", {"name": "desktop_record", "arguments": {**args, "fps": 1, "saveTo": str(destination)}})
    until(lambda: (destination / "frame-001.png").exists())
    mcp.notify("notifications/cancelled", {"requestId": request})
    time.sleep(1.1)
    assert [p.name for p in destination.iterdir()] == ["frame-001.png"]
    print(f"frames: {len(tiles)} thumbnail(s) while freezing, 8 moving samples with gaps={spacing} ms; coordinate id, no overwrite, duration and cancellation verified", flush=True)


def isolated_sink(directory, stack):
    runtime = directory / "pipewire"
    runtime.mkdir(mode=0o700)
    config = directory / "audio-config"
    pw_config = config / "pipewire/pipewire.conf.d"
    pw_config.mkdir(parents=True)
    (pw_config / "probe.conf").write_text("""
context.objects = [
    { factory = adapter
      args = {
        factory.name = support.null-audio-sink
        node.name = a11y_record_test
        media.class = Audio/Sink
        audio.position = [ FL FR ]
      }
    }
]
""", encoding="utf-8")
    wp_config = config / "wireplumber/wireplumber.conf.d"
    wp_config.mkdir(parents=True)
    (wp_config / "probe.conf").write_text("""
wireplumber.profiles = {
    main = { monitor.alsa = disabled monitor.bluez = disabled monitor.v4l2 = disabled }
}
""", encoding="utf-8")
    env = {**os.environ, "PIPEWIRE_RUNTIME_DIR": str(runtime), "PIPEWIRE_REMOTE": "pipewire-0",
           "XDG_CONFIG_HOME": str(config)}
    log_path = directory / "pipewire.log"
    log = stack.enter_context(log_path.open("w"))
    child(stack, ["pipewire"], env=env, stdout=log, stderr=log)
    until(lambda: (runtime / "pipewire-0").is_socket())
    child(stack, ["wireplumber"], env=env, stdout=log, stderr=log)

    def defaults():
        probe = subprocess.run(["wpctl", "inspect", "@DEFAULT_AUDIO_SINK@"], env=env, capture_output=True, text=True, timeout=2)
        if 'node.name = "a11y_record_test"' in probe.stdout:
            return probe.stdout
        return None

    try:
        until(defaults)
    except AssertionError as error:
        status = subprocess.run(["wpctl", "status"], env=env, capture_output=True, text=True, timeout=2)
        raise AssertionError(f"{status.stdout}\n{status.stderr}\n{log_path.read_text()}") from error
    return env


def tone(path):
    with wave.open(str(path), "wb") as file:
        file.setparams((2, 2, RATE, 0, "NONE", "not compressed"))
        second = b"".join(
            struct.pack("<hh", sample, sample)
            for i in range(RATE)
            for sample in [round(32768 * TONE_PEAK * math.sin(2 * math.pi * FREQUENCY * i / RATE))]
        )
        file.writeframes(second * 5)


def magnitude(signal, frequency, rate):
    factor = 2 * math.cos(2 * math.pi * frequency / rate)
    first = second = 0.0
    for sample in signal:
        first, second = float(sample) + factor * first - second, first
    return math.sqrt(max(0, first * first + second * second - factor * first * second)) / len(signal)


def audio(binary, directory, stack):
    disabled = McpClient(binary, env={"A11Y_AUTOPILOT_ALLOW_AUDIO": "0"}, stderr=sys.stderr)
    stack.callback(disabled.close)
    enabled = {"A11Y_AUTOPILOT_ALLOW_AUDIO": "1"}
    if sys.platform != "darwin":
        enabled.update(isolated_sink(directory, stack))
    mcp = McpClient(binary, env=enabled, stderr=sys.stderr)
    stack.callback(mcp.close)
    args = {"kind": "audio", "durationMs": 900, "saveTo": str(directory / "recorded.wav")}
    assert "A11Y_AUTOPILOT_ALLOW_AUDIO=1" in expect_error(disabled, args, "permission_denied")
    assert not Path(args["saveTo"]).exists()
    info, _ = call(mcp, "desktop_info", {})
    if info["capabilities"]["audio"] is not True:
        raise AssertionError(f"audio preflight (no permissions requested): {info['capabilities']['audio']}")
    source = directory / "tone.wav"
    tone(source)
    start_tone = directory / "start-tone"
    player = None
    if sys.platform == "darwin":
        start_tone.touch()
        until(lambda: (directory / "tone-ready").exists())
    else:
        player = child(stack, ["pw-play", "--target", "a11y_record_test", str(source)], env=enabled)
    try:
        result, _ = call(mcp, "desktop_record", args)
    finally:
        if player is None:
            start_tone.unlink(missing_ok=True)
        else:
            stop(player)
    path = Path(result["path"])
    with wave.open(str(path), "rb") as file:
        assert (file.getframerate(), file.getnchannels(), file.getsampwidth(), file.getnframes()) == (RATE, 2, 2, RATE * 9 // 10)
        samples = [sample[0] for sample in struct.iter_unpack("<hh", file.readframes(file.getnframes()))]
    assert path.stat().st_size == result["bytes"] == 172844, result
    assert result["durationMs"] == 900 and result["peak"] > 0.0001, result
    step = 6
    center = magnitude(samples[::step], FREQUENCY, RATE // step)
    side = max(magnitude(samples[::step], f, RATE // step) for f in (500, 680, 730, 1100))
    assert center > max(1, side * 4), (center, side, result)
    expect_error(mcp, args, "file_exists")
    request = mcp.send_request("tools/call", {"name": "desktop_record", "arguments": {**args, "durationMs": 30000, "saveTo": str(directory / "cancel.wav")}})
    until(lambda: list(directory.glob(".a11y-record-*")))
    mcp.notify("notifications/cancelled", {"requestId": request})
    until(lambda: not list(directory.glob(".a11y-record-*")), timeout=2)
    assert not (directory / "cancel.wav").exists()
    if sys.platform != "darwin":
        silence, _ = call(mcp, "desktop_record", {**args, "durationMs": 250, "saveTo": str(directory / "silence.wav")})
        assert silence["peak"] == 0, silence
    print(f"audio: {FREQUENCY} Hz magnitude={center:.2f}, side max={side:.2f}, peak={result['peak']:.6f}, {result['bytes']} bytes / 900 ms; opt-in, no overwrite and cancellation verified", flush=True)


def umbriel_session(program, directory, stack):
    runtime = directory / "desktop"
    runtime.mkdir(mode=0o700)
    os.environ.update(
        XDG_RUNTIME_DIR=str(runtime), XDG_CONFIG_HOME=str(runtime / "config"),
        XDG_DATA_HOME=str(runtime / "data"), XDG_STATE_HOME=str(runtime / "state"),
        XDG_CACHE_HOME=str(runtime / "cache"), XDG_SESSION_TYPE="wayland", XDG_CURRENT_DESKTOP="umbriel",
        WLR_BACKENDS="headless", WLR_HEADLESS_OUTPUTS="1", WLR_RENDERER_ALLOW_SOFTWARE="1",
        GDK_BACKEND="wayland", GTK_A11Y="atspi", ATSPI_DBUS_IMPLEMENTATION="dbus-daemon",
    )
    for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS", "UMBRIEL_SOCKET"):
        os.environ.pop(key, None)
    config = runtime / "settings.toml"
    config.write_text('[general]\nshow_cheatsheet = false\n', encoding="utf-8")
    log = stack.enter_context((directory / "umbriel.log").open("w"))
    child(stack, [program, "-c", str(config)], stdout=log, stderr=log)
    display = until(lambda: next((p.name for p in runtime.glob("wayland-*") if p.is_socket() and (runtime / f"umbriel-{p.name}.sock").is_socket()), None))
    os.environ["WAYLAND_DISPLAY"] = display


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=HERE.parent / "target/debug/a11y-autopilot")
    parser.add_argument("--mode", choices=["both", "frames", "audio"], default="both")
    parser.add_argument("--umbriel", type=Path)
    parser.add_argument("--work-dir", type=Path)
    parser.add_argument("--gtk-fixture", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.gtk_fixture:
        return gtk_fixture(args.gtk_fixture)
    binary = str(args.bin.resolve(strict=True))
    mac = sys.platform == "darwin"
    if not mac and not args.umbriel:
        assert Path(os.environ.get("XDG_RUNTIME_DIR", "")).name.startswith(("a11y-iso.", "a11y-x11.")), "run in the isolated KWin or X11 session"
    if args.umbriel:
        assert os.environ.get("DBUS_SESSION_BUS_ADDRESS"), "launch Umbriel with dbus-run-session"
    work = args.work_dir or (Path(os.environ["XDG_RUNTIME_DIR"]) if not mac and not args.umbriel else HERE.parent / "target")
    work.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix="record-probe-", dir=work) as directory:
        directory = Path(directory)
        with ExitStack() as stack:
            if args.umbriel:
                umbriel_session(str(args.umbriel.resolve(strict=True)), directory, stack)
            if mac:
                swift = directory / "fixture.swift"
                swift.write_text(MAC_FIXTURE, encoding="utf-8")
                fixture = directory / "fixture"
                subprocess.run(["swiftc", "-o", fixture, swift], check=True)
                front = lambda: subprocess.check_output([fixture, "--front"], text=True).strip()
                original_front = front()
                stack.callback(lambda: check_front(front, original_front))
                child(stack, [fixture, str(directory)])
            if args.mode != "audio":
                mcp = McpClient(binary, stderr=sys.stderr)
                stack.callback(mcp.close)
                info, _ = call(mcp, "desktop_info", {})
                assert info["capabilities"]["frames"] is True, info
                frames(mcp, binary, directory, stack)
            if args.mode != "frames":
                audio(binary, directory, stack)


def check_front(front, expected):
    current = front()
    assert current == expected, f"front app changed: {expected} → {current}"
    print(f"front app unchanged: {current}", flush=True)


if __name__ == "__main__":
    main()
