#!/usr/bin/env python3
"""Measure a11y-autopilot against OMP's real JS Eval/computer prelude.

Install the matching SDK in an isolated working directory (Bun >= 1.4.4):
    mkdir -p target/compare-sdk && (cd target/compare-sdk && bun add --exact @oh-my-pi/pi-coding-agent@19.8.14)
Linux (requires system Python with GTK3 GI, and the existing isolation dependencies):
    A11Y_X11_ROOT=/path/to/x11root scripts/isolated_x11.sh /usr/bin/python3 scripts/compare_computer.py --platform x11 --bin ~/.cargo/bin/a11y-autopilot
    Add A11Y_ISOLATED_OUTPUTS=2 to split the Xvfb framebuffer into two logical RandR monitors.
    A11Y_ISOLATED_PORTALS=1 A11Y_ISOLATED_OUTPUTS=2 scripts/isolated_session.sh /usr/bin/python3 scripts/compare_computer.py --platform kwin --bin "$PWD/target/debug/a11y-autopilot"
GNOME and sway (put Bun >= 1.4.4 at target/compare-sdk/bun so the sandbox can execute it):
    set -o pipefail
    A11Y_WAYLAND_ROOT=/path/to/gnomeroot A11Y_ISOLATED_OUTPUTS=2 scripts/isolated_gnome.sh /usr/bin/python3 scripts/compare_computer.py --platform gnome --out-dir /session/results --bin "$PWD/target/debug/a11y-autopilot" --sdk-dir "$PWD/target/compare-sdk" --bun "$PWD/target/compare-sdk/bun" --json-stdout | sed -n 's/^COMPARE_REPORT //p' > target/compare-gnome.json
    A11Y_WAYLAND_ROOT=/path/to/gnomeroot A11Y_ISOLATED_OUTPUTS=2 scripts/isolated_wlroots.sh /usr/bin/python3 scripts/compare_computer.py --platform sway --out-dir /session/results --bin "$PWD/target/debug/a11y-autopilot" --sdk-dir "$PWD/target/compare-sdk" --bun "$PWD/target/compare-sdk/bun" --json-stdout | sed -n 's/^COMPARE_REPORT //p' > target/compare-sway.json
Use --trials 1 --case NAME for smoke checks. GNOME/sway default to the display cases.
macOS (run foreground-changing cases separately under your desktop lock):
    desk python3 scripts/compare_computer.py --platform mac --bin ~/.cargo/bin/a11y-autopilot --group background
    desk --front python3 scripts/compare_computer.py --platform mac --bin ~/.cargo/bin/a11y-autopilot --mac-front --case click
Mac foreground samples wait 6.5 s between attempts, outside measured latency.
Use --list to list cases and which need --mac-front. --case can repeat; --merge
updates a subset in place. To fit a short desktop lock, use --append --case NAME
--trials 1 in successive invocations; the paired order continues across batches.
--skip-computer-on-portal-timeout skips remaining computer samples for a case after
its first confirmed Wayland screen-share portal timeout. a11y samples still run.
--report-only merges compare-{mac,x11,kwin,gnome,sway}.json into compare.md in --out-dir
(default target). --model-wall adds one real provider-backed OMP CLI measurement,
independent of tool latency; supply a model name or 'default'.
"""

import argparse
import base64
import hashlib
import json
import os
import plistlib
import re
import select
import shutil
import signal
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

from mcp_client import McpClient, McpError

ROOT = Path(__file__).resolve().parent.parent
FIXTURES = ROOT / 'tests' / 'fixtures'
TITLE = {'small': 'AX Checkbox Fixture', 'big': 'AX Compare Big Fixture',
         'canvas': 'AX Compare Canvas Fixture', 'opened': 'AX Compare Launch Fixture',
         'display': 'AX Compare Display Fixture', 'gesture': 'AX Compare Gesture Fixture',
         'workflow': 'AX Compare Workflow Fixture'}
PLATFORMS = ('mac', 'x11', 'kwin', 'gnome', 'sway')
DISPLAY_INPUT = ('display_click', 'display_type', 'display_drag')
MAC_FOREGROUND_COOLDOWN = 6.5  # OMP treats another tool's recent synthetic input as user input for 5 s.
PORTAL_TIMEOUT = 'the screen-share portal did not answer'
GESTURES = ('gesture', 'gesture_calls')
WORKFLOW = ('branch_loop', 'batch', 'paste_rich')
PATH = ((.20, .35), (.40, .65), (.62, .30), (.80, .60))
GESTURE_PATH = ((.50, .50), (.67, .68), (.44, .27), (.78, .60))
MARKS = [{'kind': 'fill', 'x': 46 + i * 28, 'y': 66, 'width': 14, 'height': 14,
          'color': [242, 37, 197, 255]} for i in range(5)]
CASES = ('window', 'tree_small', 'tree_big', 'find', 'checks', 'calculate', 'text', 'korean',
         'popup', 'slider', 'menu', 'click', 'double', 'context', 'drag', 'scroll',
         'shortcut', 'hold', 'screenshot', 'zoom', 'clipboard', 'open_app', 'open_file',
         'wait', 'background', 'background_ax', 'canvas', 'canvas_background', *GESTURES,
         'chord_hold', 'branch_loop', 'batch', 'paste_rich', 'display_all', 'annotate',
         'focused', 'element_at', *DISPLAY_INPUT)
BACKGROUND_POINTER = frozenset(('background', 'background_ax', 'canvas_background'))
FRONT = frozenset(('korean', 'popup', 'menu', 'click', 'double', 'context', 'drag', 'scroll',
                   'shortcut', 'hold', 'open_app', 'open_file', 'canvas', *GESTURES,
                   'chord_hold', 'batch', 'paste_rich', 'focused', 'element_at', *DISPLAY_INPUT))
WINDOWLESS = frozenset(('clipboard', 'display_all', 'focused', 'element_at', *DISPLAY_INPUT))
READ_ONLY = frozenset(('window', 'tree_small', 'tree_big', 'find', 'screenshot', 'zoom', 'clipboard'))
EXPRESSIONS = tuple((137 + i * 31, 4 + i % 6) for i in range(10))
CHECKS = list(range(1, 11))
RESULTS = [a * b for a, b in EXPRESSIONS]


def atomic(path, data):
    temporary = path.with_name(path.name + '.part')
    temporary.write_text(json.dumps(data, indent=2, ensure_ascii=False) + '\n', encoding='utf-8')
    temporary.replace(path)


def get_json(path):
    try:
        return json.loads(path.read_text(encoding='utf-8'))
    except FileNotFoundError:
        return {}


def until(fn, seconds=2):
    deadline = time.monotonic() + seconds
    while True:
        value = fn()
        if value or time.monotonic() >= deadline:
            return value
        time.sleep(0.01)


def digest(value):
    return hashlib.sha256((value or '').encode()).hexdigest()


def image_pixels(raw):
    import gi
    gi.require_version('GdkPixbuf', '2.0')
    from gi.repository import GdkPixbuf
    loader = GdkPixbuf.PixbufLoader.new_with_type('png')
    loader.write(raw)
    loader.close()
    image = loader.get_pixbuf()
    return image.get_width(), image.get_height(), image.get_rowstride(), image.get_n_channels(), image.get_pixels()


def marker_rect(raw, *, held=False, expected=None):
    if sys.platform == 'darwin':
        from verify_overlay import image_rows
        (width, height), pixels = image_rows(raw)
        stride, channels = width * 4, 4
    else:
        width, height, stride, channels, pixels = image_pixels(raw)
    red, green, blue = (22, 189, 122) if held else (229, 27, 173)
    # On the shared Mac desktop, look only where AppKit placed our own pad.
    x0, y0, x1, y1 = 0, 0, width, height
    if expected is not None:
        x, y, w, h = expected
        x0, y0 = round(x * width), round(y * height)
        x1, y1 = round((x + w) * width), round((y + h) * height)
        if not (0 <= x0 < x1 <= width and 0 <= y0 < y1 <= height):
            raise ValueError('fixture marker is not fully on the selected display')
    # Sample every fourth pixel; keep away from edges when using the rectangle.
    left, top, right, bottom = width, height, 0, 0
    for y in range(y0, y1, 4):
        for x in range(x0, x1, 4):
            offset = y * stride + x * channels
            if (abs(pixels[offset] - red) <= 12 and abs(pixels[offset + 1] - green) <= 12
                    and abs(pixels[offset + 2] - blue) <= 12):
                left, top, right, bottom = min(left, x), min(top, y), max(right, x), max(bottom, y)
    if right - left < 40 or bottom - top < 30:
        raise ValueError('capture does not contain the held marker' if held else
                         'display capture does not contain the fixture marker')
    if expected is not None and (
            max(left - x0, x1 - right) > max(5, .04 * (x1 - x0))
            or max(top - y0, y1 - bottom) > max(5, .04 * (y1 - y0))):
        raise ValueError('captured fixture marker does not match the AppKit window position')
    return [left, top, right - left, bottom - top]


def observe_marks(spec, marks, *, moved=False, cleared=False):
    """Check the composited pixels, not the tested tool's scene or render receipt."""
    from verify_overlay import image_rows
    platform = spec['platform']
    x, y = map(round, spec['origin'])
    x0, y0, width, height = x + 42, y + 62, 136, 80
    if platform == 'mac':
        with tempfile.TemporaryDirectory(dir=spec['work']) as folder:
            path = Path(folder) / 'probe.png'
            subprocess.run(['/usr/sbin/screencapture', '-x', f'-R{x0},{y0},{width},{height}', str(path)],
                           check=True, timeout=3)
            subprocess.run(['/usr/bin/sips', '--matchTo', '/System/Library/ColorSync/Profiles/sRGB Profile.icc',
                            str(path)], check=True, stdout=subprocess.DEVNULL, timeout=2)
            (w, h), pixels = image_rows(path.read_bytes())
        raster = w, h, w * 4, 4, pixels
    elif platform == 'x11':
        import gi
        gi.require_version('Gdk', '3.0')
        from gi.repository import Gdk
        image = Gdk.pixbuf_get_from_window(Gdk.get_default_root_window(), x0, y0, width, height)
        if image is None:
            return False
        raster = image.get_width(), image.get_height(), image.get_rowstride(), image.get_n_channels(), image.get_pixels()
    elif platform == 'kwin':
        # A separate process does not own (and therefore does not hide) the overlay.
        observer = Desktop(spec['bin'], os.environ, subprocess.DEVNULL)
        try:
            displays = observer.data('desktop_info', {})['displays']
            display = next(d for d in displays if d['x'] <= x0 < d['x'] + d['width']
                           and d['y'] <= y0 < d['y'] + d['height'])
            image, _ = observer.image(observer.raw('desktop_screenshot', {
                'display': display['id'], 'maxWidth': 3840, 'maxHeight': 2400,
            }, timeout=3))
            raster = image_pixels(base64.b64decode(image['data']))
            w, h, stride, channels, pixels = raster
            width, height = display['width'], display['height']
            x0, y0 = display['x'], display['y']
        except StopIteration as error:
            raise ValueError('the annotated fixture is outside the compositor’s outputs') from error
        finally:
            observer.close()
    elif platform == 'sway' and shutil.which('grim'):
        result = subprocess.run(['grim', '-g', f'{x0},{y0} {width}x{height}', '-'], capture_output=True,
                                check=True, timeout=3)
        raster = image_pixels(result.stdout)
    else:
        raise ValueError(f'no independent compositor probe for annotations on {platform}')
    w, h, stride, channels, pixels = raster
    def marked(mark, dy):
        px = round((x + mark['x'] + mark['width'] / 2 - x0) * w / width)
        py = round((y + mark['y'] + mark['height'] / 2 + dy - y0) * h / height)
        i = py * stride + px * channels
        return len(rgb := pixels[i:i + 3]) == 3 and all(abs(a - b) <= 32 for a, b in zip(rgb, mark['color']))
    return all(marked(mark, 0) == (not moved and not cleared)
               and marked(mark, 56) == (moved and not cleared) for mark in marks)


def probe_annotation(spec, marks, **options):
    refusal = None
    captured = False

    def capture():
        nonlocal refusal, captured
        try:
            matches = observe_marks(spec, marks, **options)
        except RuntimeError as error:
            # A transient refusal of the independent screenshot is not evidence
            # that the overlay failed to repaint. Do not repeat the overlay action.
            if spec['platform'] != 'kwin' or 'screenshot portal refused the non-interactive request' not in str(error):
                raise
            refusal = error
            return False
        captured = True
        return matches

    matched = until(capture, 1 if spec['platform'] == 'kwin' else .35)
    if not captured and refusal is not None:
        raise refusal
    return bool(matched)


def portal_consent(platform, fn):
    if platform not in ('kwin', 'gnome'):
        return fn()
    from verify_wayland_input import portal_buttons
    done = threading.Event()
    waiter = threading.Thread(target=portal_buttons, args=('grant', done), daemon=True)
    waiter.start()
    try:
        return fn()
    finally:
        done.set()
        waiter.join(timeout=2)


def cancel_private_sway_picker():
    # The isolated compositor and its PID namespace are owned by this run.
    # wlr may leave its slurp layer surface up after the client times out.
    from gi.repository import Gio, GLib

    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    try:
        reply = bus.call_sync('org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
                              'GetConnectionUnixProcessID',
                              GLib.Variant('(s)', ('org.freedesktop.impl.portal.desktop.wlr',)),
                              GLib.VariantType.new('(u)'), Gio.DBusCallFlags.NONE, 1000, None)
    except GLib.Error as error:
        if Gio.DBusError.get_remote_error(error) == 'org.freedesktop.DBus.Error.NameHasNoOwner':
            return
        raise
    pid = reply.unpack()[0]
    try:
        children = Path(f'/proc/{pid}/task/{pid}/children').read_text().split()
    except FileNotFoundError:
        return
    for child in children:
        try:
            fd = os.pidfd_open(int(child))
        except ProcessLookupError:
            continue
        try:
            if Path(f'/proc/{child}/comm').read_text().strip() == 'slurp':
                signal.pidfd_send_signal(fd, signal.SIGTERM)
                if not select.select([fd], [], [], 2)[0]:
                    raise RuntimeError('the private sway screen-share picker did not close')
        except (FileNotFoundError, ProcessLookupError):
            pass
        finally:
            os.close(fd)


def png_header(raw):
    if len(raw) < 24 or raw[:16] != b'\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR':
        raise ValueError('tool returned no PNG IHDR')
    width, height = struct.unpack('>II', raw[16:24])
    if not width or not height:
        raise ValueError('PNG has an empty raster')
    return width, height


class Desktop:
    def __init__(self, binary, env, stderr):
        self.client = McpClient(str(binary), env=env, stderr=stderr)
        self.phases = {}
        self.env = env
        self.x11_probe = None
        try:
            self.client.initialize()
        except BaseException:
            self.close()
            raise

    def close(self):
        self.client.close()

    def raw(self, tool, arguments, phase=None, timeout=9):
        start = time.perf_counter()
        try:
            request = self.client.send_request('tools/call', {'name': tool, 'arguments': arguments})
            try:
                response = self.client.wait_response(request, timeout)
            except McpError as error:
                if str(error).startswith('timed out'):
                    self.client.notify('notifications/cancelled', {'requestId': request, 'reason': 'benchmark deadline'})
                    raise TimeoutError(str(error)) from error
                raise
            if 'error' in response:
                raise McpError(str(response['error']))
            result = response['result']
            if result.get('isError'):
                raise RuntimeError(' | '.join(c.get('text', '') for c in result['content']))
            return result['content']
        finally:
            if phase:
                self.phases[phase] = self.phases.get(phase, 0) + (time.perf_counter() - start) * 1000

    def data(self, tool, arguments, phase=None, timeout=9):
        return json.loads(self.raw(tool, arguments, phase, timeout)[0]['text'])

    def window(self, title, phase=None):
        rows = self.data('desktop_windows', {'title': title}, phase)['windows']
        matches = [row for row in rows if row['title'] == title]
        if len(matches) != 1:
            raise RuntimeError(f'Expected one window {title!r}, found {matches!r}')
        return matches[0]

    @staticmethod
    def image(content):
        image = next((row for row in content if row['type'] == 'image'), None)
        if image is None:
            raise ValueError('tool returned no image')
        frame = re.search(r'\bf\d+\b', ' '.join(row['text'] for row in content if row['type'] == 'text'))
        return image, frame.group() if frame else None

    def shot(self, window):
        image, frame = self.image(self.raw('desktop_screenshot', {'window': window}, 'capture'))
        return png_header(base64.b64decode(image['data'][:32])), frame

    def run_content(self, selector, *steps):
        content = self.raw('desktop_run', {**selector, 'items': [{'steps': steps}],
                                          'stopOnMismatch': True}, 'run', timeout=35 if 'display' in selector else 15)
        result = json.loads(content[0]['text'])
        self.phases['server_run'] = self.phases.get('server_run', 0) + result['ms']
        self.warnings.extend(result.get('warnings', ()))
        if result['done'] != 1:
            raise RuntimeError(json.dumps(result['failures'], ensure_ascii=False))
        return content

    def run(self, window, *steps):
        self.run_content({'window': window}, *steps)

    def attempt(self, spec):
        start = time.perf_counter()
        self.phases = {}
        self.warnings = []
        data = {}
        try:
            data['value'] = self.action(spec)
        except (McpError, OSError, RuntimeError, ValueError, TimeoutError, StopIteration,
                subprocess.SubprocessError) as error:
            data['error'] = str(error)
            if isinstance(error, TimeoutError):
                data['deadline_exceeded'] = True
            if spec['platform'] == 'x11' and 'Connection refused' in str(error) and self.x11_probe is None:
                try:
                    probe = subprocess.run(['xprop', '-root', '_NET_SUPPORTING_WM_CHECK'], env=self.env,
                                           capture_output=True, text=True, timeout=2)
                    self.x11_probe = {'exit': probe.returncode, 'stdout': probe.stdout, 'stderr': probe.stderr}
                except (OSError, subprocess.TimeoutExpired) as problem:
                    self.x11_probe = {'error': str(problem)}
                data['fresh_x11_connection'] = self.x11_probe
        return {**data, 'ms': (time.perf_counter() - start) * 1000 - self.phases.get('independent_probe', 0),
                'phases': self.phases, 'warnings': self.warnings}

    def action(self, spec):
        name = spec['name']
        if name == 'focused':
            found = self.data('desktop_find', {'focused': True}, 'lookup')
            return found.get('element')
        if name == 'element_at':
            x, y = spec['elementPoint']
            found = self.data('desktop_find', {'display': 'all', 'at': {'x': x, 'y': y}}, 'lookup')
            return found.get('element')
        if name == 'display_all' or name in DISPLAY_INPUT:
            selector = {'display': 'all' if name == 'display_all' else spec.get('display', 'active')}
            def capture():
                return self.image(self.raw('desktop_screenshot', {**selector, 'maxWidth': 3840,
                                      'maxHeight': 2400}, 'capture', timeout=35))
            if name == 'display_type':
                self.run_content(selector, {'op': 'type', 'text': spec['text'], 'takeover': True})
                return True
            image, frame = capture()
            if name == 'display_all':
                return png_header(base64.b64decode(image['data'][:32]))
            x, y, w, h = marker_rect(base64.b64decode(image['data']), expected=spec.get('displayMarker'))
            def point(fx, fy):
                return {'x': round(x + fx * w), 'y': round(y + fy * h), 'frame': frame}
            if name == 'display_click':
                self.run_content(selector, {'op': 'click', 'at': point(spec['clickX'], .4), 'takeover': True})
            else:
                self.run_content(selector, {'op': 'drag', 'path': [point(*p) for p in spec['path']], 'takeover': True})
            return True
        if name == 'clipboard':
            if spec.get('text'):
                self.data('desktop_clipboard', {'action': 'write', 'text': spec['text']}, 'write')
            return digest(self.data('desktop_clipboard', {'action': 'read'}, 'read')['text'])
        if name.startswith('open_'):
            args = {'app': spec['app'], 'waitMs': 2500}
            if name == 'open_file':
                args['item'] = spec['file']
            return any(w['title'] == spec['title'] for w in self.data('desktop_open', args, 'open')['windows'])
        if name == 'window':
            return self.window(spec['title'], 'window')['title']
        window = spec.get('a11y_window') or self.window(spec['title'], 'window')
        win = {'window': window['id']}
        if name.startswith('tree_'):
            tree = self.raw('desktop_observe', win, 'tree')[0]['text']
            if name == 'tree_big':
                return len(re.findall(r'(?:Extra Item \d+|Large row \d+)', tree))
            return 'Item 10' in tree and 'Notes' in tree
        if name == 'find':
            return '"Item 7"' in self.raw('desktop_find', {**win, 'name': 'Item 7', 'limit': 2}, 'find')[0]['text']
        target = lambda name: {'name': name}
        def step(op, title=None, **fields):
            return {'op': op, **({'target': target(title)} if title else {}), **fields}

        if name in ('checks', 'calculate'):
            role = 'checkbox' if name == 'checks' else 'button'
            self.run(window['id'], *(step('press', target={'name': title, 'role': role}) for title in spec['buttons']))
        elif name == 'branch_loop':
            checks = (step('if', when={'target': target(title), 'state': 'unchecked'},
                           then=[step('press', title)]) for title in spec['buttons'])
            self.run(window['id'], *checks,
                     step('repeat', until={'target': target('Wait Result'), 'equals': '4'},
                          maxTimes=4, steps=[step('press', 'Advance Counter')]))
        elif name == 'batch':
            self.run(window['id'], *(step('press', title) for title in spec['buttons']),
                     step('setValue', 'Notes', value=spec['text']),
                     step('press', spec['choiceControl'], menu=[spec['choice']], takeover=True),
                     step('setValue', 'Fixture Slider', value=8))
        elif name == 'chord_hold':
            self.run(window['id'], step('key', keys=['f6', 'f7'], holdMs=100, takeover=True))
        elif name == 'paste_rich':
            self.run(window['id'], step('paste', 'Rich Notes', format='html',
                                        content=spec['richHtml'], takeover=True))
        elif name == 'annotate':
            _, frame = self.shot(window['id'])
            def probe(**options):
                start = time.perf_counter()
                try:
                    return probe_annotation(spec, MARKS, **options)
                except (RuntimeError, ValueError, OSError, subprocess.SubprocessError) as error:
                    self.warnings.append(str(error))
                    return False
                finally:
                    self.phases['independent_probe'] = self.phases.get('independent_probe', 0) + (
                        time.perf_counter() - start) * 1000
            receipt = self.data('desktop_annotate', {**win, 'frame': frame, 'marks': MARKS,
                                'durationMs': 5000}, 'show')
            try:
                ids = receipt['ids']
                shown = probe()
                moved_receipt = self.data('desktop_annotate', {**win, 'op': 'move', 'ids': ids,
                                          'frame': frame, 'dx': 0, 'dy': 56}, 'move')
                moved = probe(moved=True)
            finally:
                self.data('desktop_annotate', {**win, 'clear': True}, 'clear')
            cleared = probe(cleared=True)
            return {'ids': ids, 'shown': shown, 'moved': moved, 'cleared': cleared,
                    'presented': receipt['presented'] and moved_receipt['presented']}
        elif name in ('text', 'slider'):
            self.run(window['id'], step('setValue', 'Notes' if name == 'text' else 'Fixture Slider',
                                        value=spec['text'] if name == 'text' else 8))
        elif name == 'korean':
            self.run(window['id'], step('type', 'Notes', text=spec['text'], takeover=True))
        elif name == 'shortcut':
            self.run(window['id'], step('key', key='ctrl+shift+f8', takeover=True))
        elif name == 'hold':
            self.run(window['id'], step('key', key='f9', holdMs=200, takeover=True))
        elif name == 'popup':
            self.run(window['id'], step('press', spec['choiceControl'], menu=[spec['choice']], takeover=True))
        elif name == 'menu':
            self.run(window['id'], step('menu', path=spec['menu']))
        elif name == 'wait':
            self.run(window['id'], step('wait', until={'target': target('Wait Result'), 'equals': 'ready'},
                                        timeoutMs=1500))
        elif name == 'zoom':
            full, frame = self.shot(window['id'])
            region = {'x': 25, 'y': 35, 'width': 120, 'height': 90, **({'frame': frame} if frame else {})}
            content = self.raw('desktop_screenshot', {**win, 'region': region}, 'zoom')
            image = next(row for row in content if row['type'] == 'image')
            return {'full': full, 'zoom': png_header(base64.b64decode(image['data'][:32]))}
        else:
            (width, height), frame = self.shot(window['id'])
            if name == 'screenshot':
                return [width, height]
            x, y, w, h = spec['pad']
            def point(fx, fy):
                return {'x': round((x + w * fx) * width / window['width']),
                        'y': round((y + h * fy) * height / window['height']),
                        **({'frame': frame} if frame else {})}
            opt = {'background': True} if name in BACKGROUND_POINTER else {'takeover': True}
            at = point(spec['clickX'], 0.40)
            if name == 'canvas_background':
                errors = []
                for op in (step('click', at=at, **opt),
                           step('drag', path=[point(*p) for p in PATH], **opt)):
                    try:
                        self.run(window['id'], op)
                    except RuntimeError as error:
                        errors.append(f'{op["op"]}: {error}')
                if errors:
                    raise RuntimeError(' | '.join(errors))
            elif name in GESTURES:
                origin, first, second, end = spec['path']
                down = step('down', 'Event Pad' if spec['platform'] == 'mac' else 'Input Surface')
                def move(start, end):
                    return step('move', dx=round((end[0] - start[0]) * w),
                                dy=round((end[1] - start[1]) * h), durationMs=85)
                first_leg, second_leg, third_leg = move(origin, first), move(first, second), move(second, end)
                if name == 'gesture':
                    content = self.run_content(win, step('gesture', takeover=True, steps=[
                        down, first_leg, step('screenshot', **{'as': 'held'}),
                        second_leg, third_leg, step('up')]))
                    image, _ = self.image(content)
                else:
                    gesture = self.data('desktop_gesture', {**win, 'action': 'start', 'steps': [down]},
                                        'start', timeout=15)['gesture']
                    try:
                        content = self.raw('desktop_gesture', {'action': 'advance', 'gesture': gesture,
                                           'steps': [first_leg], 'screenshot': True}, 'advance')
                        image, _ = self.image(content)
                        self.data('desktop_gesture', {'action': 'advance', 'gesture': gesture,
                                  'steps': [second_leg, third_leg]}, 'advance')
                    finally:
                        self.data('desktop_gesture', {'action': 'finish', 'gesture': gesture}, 'finish')
                raw = base64.b64decode(image['data'])
                marker_rect(raw, held=True)
                return {'size': png_header(raw), 'held': True}
            elif name == 'drag':
                self.run(window['id'], step('drag', path=[point(.3, .3), point(.5, .5), point(.7, .7)], **opt))
            elif name == 'scroll':
                self.run(window['id'], step('scroll', at=at, dy=240, **opt))
            else:
                extra = {'count': 2} if name == 'double' else {'button': 'right', 'menu': [spec['context']]} if name == 'context' else {}
                self.run(window['id'], step('click', at=at, **opt, **extra))
        return True


class SdkTransportError(RuntimeError):
    pass


class Computer:
    def __init__(self, sdk, bun, work, env, stderr):
        self.work, self.stderr = work, stderr
        self.command = [bun, str(Path(__file__).with_suffix('.js'))]
        self.runtime = Path(env['XDG_RUNTIME_DIR']) if sys.platform != 'darwin' else work
        self.env = dict(env, COMPARE_SDK=str(sdk), COMPARE_WORK=str(work), OMP_DAEMON_IDLE_GRACE_MS='250')
        for key in ('OMP_DAEMON_TCP', 'OMP_DAEMON_RESUME', 'OMP_PROFILE', 'PI_PROFILE'):
            self.env.pop(key, None)
        self.proc = self.private = None

    def start(self):
        self.private = tempfile.TemporaryDirectory(prefix='c', dir=self.runtime)
        agent = Path(self.private.name) / 'agent'
        agent.mkdir()
        self.sdk_env = dict(self.env, OMP_DAEMON_DIR=self.private.name, PI_CODING_AGENT_DIR=str(agent))
        self.proc = subprocess.Popen(self.command, cwd=self.work, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=self.stderr, env=self.sdk_env)
        self.buffer = b''
        self.request = 0
        if not self.receive(45).get('ready'):
            raise SdkTransportError('OMP SDK did not acknowledge startup')

    def receive(self, timeout):
        deadline = time.monotonic() + timeout
        while True:
            line, newline, suffix = self.buffer.partition(b'\n')
            if newline:
                self.buffer = suffix
                if line.startswith(b'COMPARE '):
                    return json.loads(line[8:])
                continue
            ready, _, _ = select.select([self.proc.stdout], [], [], max(0, deadline - time.monotonic()))
            if not ready:
                raise TimeoutError('OMP SDK Eval response timed out')
            chunk = os.read(self.proc.stdout.fileno(), 65536)
            if not chunk:
                raise SdkTransportError('OMP SDK exited; see compare logs')
            self.buffer += chunk

    def attempt(self, spec):
        try:
            if self.proc is None:
                self.start()
            return self.send(spec)
        except (OSError, SdkTransportError, json.JSONDecodeError) as error:
            self.close()
            return {'error': str(error), 'sdk_reset': True, 'deadline_exceeded': isinstance(error, TimeoutError)}

    def send(self, spec):
        timeout = (80 if spec['name'] == 'calculate' else 35 if spec['name'] in DISPLAY_INPUT
                   or spec['name'] == 'display_all' else 18 if spec['name'] in
                   (*GESTURES, 'batch', 'paste_rich', 'branch_loop', 'annotate') else 8)
        self.request += 1
        packet = json.dumps({**spec, 'timeout': timeout, 'request': self.request}).encode() + b'\n'
        start = time.perf_counter()
        self.proc.stdin.write(packet)
        self.proc.stdin.flush()
        deadline = time.monotonic() + timeout + 4
        while (result := self.receive(max(0, deadline - time.monotonic()))).get('request') != self.request:
            if time.monotonic() >= deadline:
                raise TimeoutError('OMP SDK Eval did not return the current request')
        probe_ms = result.get('phases', {}).get('independent_probe', 0)
        result['sdk_ms'] = (time.perf_counter() - start) * 1000 - probe_ms
        elapsed = result.pop('cell_ms', None)
        result['ms'] = elapsed - probe_ms if elapsed is not None else None
        if result.get('eval_ms') is not None:
            result['eval_ms'] -= probe_ms
        result['idle_wait_ms'] = None  # Native takeover does not expose its idle wait separately.
        return result

    def close(self):
        proc, self.proc = self.proc, None
        try:
            if proc is not None:
                try:
                    proc.stdin.close()
                except BrokenPipeError:
                    pass
                try:
                    failed = proc.wait(timeout=8) != 0
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    failed = True
                finally:
                    proc.stdout.close()
                if failed:
                    try:
                        subprocess.run([*self.command, '--shutdown-daemon'], env=self.sdk_env, cwd=self.work,
                                       stdout=self.stderr, stderr=self.stderr, timeout=8)
                    except (OSError, subprocess.TimeoutExpired) as error:
                        print(f'OMP private daemon shutdown: {error}', file=self.stderr, flush=True)
        finally:
            if self.private is not None:
                self.private.cleanup()
                self.private = None


class Fixture:
    def __init__(self, work, args):
        self.work, self.args = work, args
        self.env = dict(os.environ)
        self.children = {}
        self.mac = args.platform == 'mac'
        self.app_name = 'Compare Launch Fixture'
        self.file = work / 'compare-test.txt'
        self.file.write_text('a11y computer benchmark fixture\n', encoding='utf-8')
        if self.mac:
            self.binary = args.out_dir / 'compare-fixture-mac'
            source = FIXTURES / 'CheckboxApp.swift'
            if not self.binary.exists() or self.binary.stat().st_mtime < source.stat().st_mtime:
                subprocess.run(['swiftc', '-O', str(source), '-o', str(self.binary)], check=True, timeout=45)
            bundle = work / 'Compare Launch Fixture.app'
            exe_dir = bundle / 'Contents' / 'MacOS'
            exe_dir.mkdir(parents=True)
            shutil.copy2(self.binary, exe_dir / 'Fixture')
            with (exe_dir.parent / 'Info.plist').open('wb') as f:
                plistlib.dump({'CFBundleIdentifier': 'org.autopilot.compare.' + work.name.replace('-', ''),
                               'CFBundleName': 'Compare Launch Fixture', 'CFBundleExecutable': 'Fixture',
                               'CFBundlePackageType': 'APPL', 'CFBundleVersion': '1',
                               'CFBundleDocumentTypes': [{'CFBundleTypeExtensions': ['txt'], 'CFBundleTypeRole': 'Viewer'}],
                               'A11yCompareMode': 'opened', 'A11yFixtureStatePath': str(self.path('opened'))}, f)
            self.app_name = str(bundle)
        else:
            share = Path(self.env.get('XDG_DATA_HOME', str(work / 'share')))
            self.env['XDG_DATA_HOME'] = str(share)
            directory = share / 'applications'
            directory.mkdir(parents=True, exist_ok=True)
            self.desktop_entry = directory / 'a11y-compare-launch.desktop'
            command = [sys.executable, str(FIXTURES / 'compare_gtk.py'), 'opened', str(self.path('opened'))]
            quoted = ' '.join('"' + part.replace('\\', '\\\\').replace('"', '\\"') + '"' for part in command)
            self.desktop_entry.write_text(f'[Desktop Entry]\nType=Application\nName=Compare Launch Fixture\n'
                                          f'Exec={quoted} %f\nMimeType=text/plain;\n', encoding='utf-8')

    def path(self, mode):
        return self.work / f'{mode}.json'

    def start(self, mode, log):
        if mode in self.children:
            return
        env = {**self.env}
        path = str(self.path(mode))
        if self.mac:
            env['A11Y_COMPARE_MODE'] = mode
            command = [str(self.binary), path]
        else:
            command = [sys.executable, str(FIXTURES / 'compare_gtk.py'), mode, path]
            if mode == 'canvas':
                env['NO_AT_BRIDGE'] = '1'
        child = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        self.children[mode] = child
        if not until(lambda: get_json(self.path(mode)) or child.poll() is not None, 12) or child.poll() is not None:
            raise RuntimeError(f'{mode} fixture did not start: {child.poll()} (see fixture log)')

    def reset(self, mode, token, name, spec):
        path = self.path(mode)
        command = {'generation': token, 'case': name, 'wait': 'yes' if name == 'wait' else 'no',
                   'clipboard': 'yes' if name == 'clipboard' and not self.mac else 'no',
                   'start': str(spec.get('start', 0))}
        if name == 'paste_rich':
            command['clipboardSeed'] = spec['clipboardSeed']
        atomic(path.with_suffix('.command'), command)
        data = until(lambda: data if (data := get_json(path)).get('generation') == token else None)
        if not data:
            raise RuntimeError(f'fixture did not acknowledge reset {token}')
        return data

    def clipboard_receipt(self, mode, token):
        path = self.path(mode)
        command = get_json(path.with_suffix('.command'))
        atomic(path.with_suffix('.command'), {**command, 'inspectClipboard': token})
        return until(lambda: data if (data := get_json(path)).get('clipboardCheck') == token else None)

    def close_launched(self):
        path = self.path('opened')
        if pid := get_json(path).get('pid'):
            # Only this freshly created bundle/desktop entry knows this state path.
            # A launch must not race with the preceding sample's exiting app.
            try:
                if self.mac:
                    queue = select.kqueue()
                    try:
                        watch = select.kevent(pid, filter=select.KQ_FILTER_PROC,
                                             flags=select.KQ_EV_ADD, fflags=select.KQ_NOTE_EXIT)
                        queue.control([watch], 0)
                        os.kill(pid, signal.SIGTERM)
                        exited = queue.control(None, 1, 3)
                    finally:
                        queue.close()
                else:
                    fd = os.pidfd_open(pid)
                    try:
                        signal.pidfd_send_signal(fd, signal.SIGTERM)
                        exited = select.select([fd], [], [], 3)[0]
                    finally:
                        os.close(fd)
                if not exited:
                    raise RuntimeError(f'comparison fixture {pid} did not exit before relaunch')
            except ProcessLookupError:
                pass
            path.unlink(missing_ok=True)

    def close(self):
        try:
            self.close_launched()
        finally:
            for child in self.children.values():
                if child.poll() is None:
                    child.terminate()
            for child in self.children.values():
                try:
                    child.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
            if not self.mac:
                self.desktop_entry.unlink(missing_ok=True)


def event_seen(name, state, mac, context):
    if mac:
        event = state['event']
        return {'click': event.startswith('click button=0 count=1 '),
                'background': event.startswith('click button=0 count=1 '),
                'canvas': event.startswith('click button=0 count=1 '),
                'double': event.startswith('click button=0 count=2 '),
                'context': event == context,
                'drag': event.startswith('drag ') and state.get('release') == 'mouse-up 0',
                'scroll': event.startswith('scroll ')}[name]
    events = state['inputEvents']
    if name == 'context':
        return state['menuAction'] == context
    if name == 'drag':
        phase = 0
        for event in events:
            if phase == 0 and event['kind'] == 'press' and event['button'] == 1:
                phase = 1
            elif phase == 1 and event['kind'] == 'drag':
                phase = 2
            elif phase == 2 and event['kind'] == 'release' and event['button'] == 1:
                return True
        return False
    if name == 'scroll':
        return any(e['kind'] == 'scroll' for e in events)
    return any(e['kind'] == 'press' and e['button'] == 1 and e['count'] == (2 if name == 'double' else 1) for e in events)


def pointer_path(events, spec, plain_click=False, display=False):
    buttons = [(i, e) for i, e in enumerate(events) if e['kind'] != 'drag']
    expected = ['press', 'release'] if not plain_click else ['press', 'release', 'press', 'release']
    if [e['kind'] for _, e in buttons] != expected or any(
            e['button'] != 1 or e['kind'] == 'press' and e.get('count', 1) != 1 for _, e in buttons):
        return False
    if display:
        w, h = 320, 180
    else:
        _, _, w, h = spec['pad']
    def near(event, point):
        return abs(event['x'] - w * point[0]) <= max(6, .04 * w) and abs(event['y'] - h * point[1]) <= max(6, .07 * h)
    if plain_click and (not all(near(e, (spec['clickX'], .40)) for _, e in buttons[:2])
                        or buttons[1][0] != buttons[0][0] + 1):
        return False
    (first, down), (last, up) = buttons[-2:]
    path = spec['path']
    if not near(down, path[0]) or not near(up, path[-1]):
        return False
    positions = iter(events[first + 1:last])
    return all(any(event['kind'] == 'drag' and near(event, point) for event in positions) for point in path[1:])


def final_state(spec, data):
    name, mac = spec['name'], spec['platform'] == 'mac'
    if name == 'canvas_background':
        return pointer_path(data.get('inputEvents', []), spec, plain_click=True) and True not in data.get('activeChanges', [])
    if name in (*GESTURES, 'display_drag'):
        return pointer_path(data.get('inputEvents', []), spec, display=name == 'display_drag')
    if name == 'display_click':
        events = data.get('inputEvents', [])
        return [e['kind'] for e in events] == ['press', 'release'] and all(
            e['button'] == 1 and abs(e['x'] - 320 * spec['clickX']) < 12 and abs(e['y'] - 72) < 12 for e in events)
    if name == 'display_type':
        return data.get('notes') == spec['text'] and not data.get('inputEvents')
    if name == 'chord_hold':
        events = data.get('chordEvents', [])
        if len(events) != 4 or [e[0] for e in events] != [True, True, False, False]:
            return False
        return {e[1] for e in events[:2]} == {e[1] for e in events[2:]} == {'f6', 'f7'} and (
            75 <= (events[2][2] - events[1][2]) % (2**32) <= 180 and
            (events[1][2] - events[0][2]) % (2**32) <= 45)
    if name == 'branch_loop':
        return data.get('checked') == CHECKS and data.get('loopCount') == 4 and sorted(
            data.get('transitions', [])) == [[i, True] for i in CHECKS[::2]]
    if name == 'batch':
        return data.get('checked') == CHECKS and sorted(data.get('transitions', [])) == [
            [i, True] for i in CHECKS] and data.get('notes') == spec['text'] and (
            data.get('choice'), data.get('slider')) == (spec['choice'], 8)
    if name == 'paste_rich':
        pastes = data.get('richPastes')
        return data.get('richText') == 'Compare bold' and data.get('richBold') is True and (
            pastes == 1 if mac else isinstance(pastes, list) and len(pastes) == 1 and spec['richHtml'] in pastes[0])
    if name == 'checks':
        return data.get('checked') == CHECKS
    if name == 'background_ax':
        return data.get('checked') == [1]
    if name == 'calculate':
        return data.get('calcPresses') == 60 and data.get('calcResults') == RESULTS
    if name in ('text', 'korean'):
        return data.get('notes') == spec['text']
    if name == 'popup':
        return data.get('choice') == spec['choice']
    if name == 'slider':
        return data.get('slider') == 8
    if name == 'menu':
        return data.get('event' if mac else 'menuAction') == spec['menu'][-1]
    if name == 'shortcut':
        return data.get('shortcutCount') == 1
    if name == 'hold':
        return 150 <= data.get('keyHeldMs', 0) <= 600
    if name == 'wait':
        return data.get('waitValue') == 'ready'
    if name == 'open_app':
        return bool(data.get('pid'))
    if name == 'open_file':
        expected = Path(spec['file']).as_uri() if mac else spec['file']
        return expected in data.get('openedItems', [])
    return event_seen(name, data, mac, spec['context'])


def model_wall(args):
    overlay = args.out_dir / 'compare-omp.yml'
    overlay.write_text('computer:\n  enabled: true\n  takeover: refuse\n', encoding='utf-8')
    prompt = ('Make exactly one Eval call in JavaScript. Execute this code verbatim and then reply done: '
              'const s=performance.now(); const xs=await computer.run(async ({desktop})=>'
              '(await desktop.windows({title:"AX Checkbox Fixture"})).length,{read_only:true}); '
              'print("COMPARE_MODEL_CELL " + JSON.stringify({ms:performance.now()-s,windows:xs}));')
    invocation = [args.omp, '-p', '--mode=json', '--thinking=off', '--no-session', '--no-extensions',
                  '--no-skills', '--no-rules', '--no-context-files', '--no-title', '--no-lsp',
                  '--tools=eval', '--config', str(overlay), '--max-time=45s']
    if args.model_wall != 'default':
        invocation.extend(['--model', args.model_wall])
    start = time.perf_counter()
    try:
        proc = subprocess.run([*invocation, prompt], stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=50)
        trace = args.out_dir / f'compare-{args.platform}-model.jsonl'
        trace.write_text(proc.stdout, encoding='utf-8')
        rows = []
        for line in proc.stdout.splitlines():
            try:
                rows.append(json.loads(line))
            except json.JSONDecodeError:
                continue
        evals = [row for row in rows if row.get('type') == 'tool_execution_end' and row.get('toolName') == 'eval']
        marker = re.search(r'COMPARE_MODEL_CELL (\{[^\n{}]+\})', json.dumps(evals, ensure_ascii=False).replace('\\"', '"'))
        return {'wall_ms': (time.perf_counter() - start) * 1000, 'exit': proc.returncode,
                'eval_calls': len(evals), 'cell': json.loads(marker.group(1)) if marker else None,
                **({'stderr': proc.stderr[-1000:]} if proc.returncode else {})}
    except subprocess.TimeoutExpired:
        return {'wall_ms': (time.perf_counter() - start) * 1000, 'error': 'provider-backed CLI timed out'}


def median(samples, key):
    values = [r[key] for r in samples if r.get(key) is not None]
    return round(statistics.median(values), 3) if values else None


def summary(attempts):
    successes = [r for r in attempts if r['ok']]
    skipped = sum(bool(r.get('skipped')) for r in attempts)
    phases = {k for r in successes for k in r.get('phases', {})}
    return {'ok': len(successes), 'total': len(attempts) - skipped, 'skipped': skipped,
            'median_ms': median(successes, 'ms'),
            'worst_ms': max((r['ms'] for r in successes if r.get('ms') is not None), default=None),
            'failed_median_ms': median([r for r in attempts if not r['ok']], 'ms'),
            'median_eval_ms': median(successes, 'eval_ms'), 'median_sdk_ms': median(successes, 'sdk_ms'),
            'phases_ms': {k: round(statistics.median(r['phases'][k] for r in successes if k in r['phases']), 3)
                          for k in sorted(phases)}}


def resolve_value(name, result):
    value = result.get('value')
    image_cases = ('screenshot', 'display_all')
    if name not in (*image_cases, 'zoom') and not isinstance(value, dict):
        return value
    def clean(image):
        if not isinstance(image, dict):
            return image
        path = Path(image['path'])
        try:
            with path.open('rb') as file:
                size = png_header(file.read(24))
            if size != (image['width'], image['height']):
                raise ValueError('Eval PNG and capture metadata disagree')
            return list(size)
        finally:
            path.unlink(missing_ok=True)
    if name == 'zoom' and isinstance(value, dict):
        return {key: clean(image) for key, image in value.items()}
    return clean(value) if name in image_cases else value


def state_receipt(data):
    return {key: value for key, value in data.items() if key not in ('generation', 'passwordLength', 'editor',
                                                                    'reopens', 'resetPresses', 'pointer', 'pad',
                                                                    'checkbox', 'front', 'clipboardAfter')}


def require_isolated(platform):
    runtime = Path(os.environ.get('XDG_RUNTIME_DIR', '/not-an-isolated-session'))
    bus = os.environ.get('DBUS_SESSION_BUS_ADDRESS')
    if platform == 'x11':
        display_path = runtime / 'display'
        valid = (runtime.name.startswith('a11y-x11.') and display_path.is_file()
                 and os.environ.get('XAUTHORITY') == str(runtime / 'Xauthority')
                 and os.environ.get('DISPLAY') == ':' + display_path.read_text().strip())
    elif platform == 'kwin':
        socket = os.environ.get('WAYLAND_DISPLAY')
        valid = (runtime.name.startswith('a11y-iso.') and socket == 'wlb'
                 and (runtime / socket).is_socket())
    else:
        socket = os.environ.get('WAYLAND_DISPLAY')
        desktop = 'GNOME' if platform == 'gnome' else 'sway'
        valid = (runtime == Path('/session/runtime') and os.environ.get('A11Y_WAYLAND_PROBE_CHILD') == '1'
                 and os.environ.get('XDG_CURRENT_DESKTOP') == desktop and socket and (runtime / socket).is_socket())
    if not valid or not bus:
        raise SystemExit('Linux benchmark refuses to run outside the matching isolated desktop')


def kwin_pad_offset(runtime, title, pid):
    # GTK reports the widget in client coordinates, but a KWin window capture
    # includes server decorations. Read the live insets outside the timed cell.
    import dbus.service
    from dbus.mainloop.glib import DBusGMainLoop
    from gi.repository import GLib
    from verify_wayland_input import kwin_script

    bus = dbus.SessionBus(private=True, mainloop=DBusGMainLoop())
    loop = GLib.MainLoop()

    class Reply(dbus.service.Object):
        result = None

        @dbus.service.method('io.github.a11y.Compare', in_signature='s', out_signature='')
        def Geometry(self, result):
            self.result = json.loads(result)
            loop.quit()

    reply = Reply(bus, '/io/github/a11y/Compare')
    deadline = GLib.timeout_add(2000, loop.quit)
    try:
        kwin_script(runtime, bus, f'''
const window = workspace.stackingOrder.find(w => !w.deleted && w.pid === {pid}
    && w.caption === {json.dumps(title)});
const offset = window && [window.clientGeometry.x - window.frameGeometry.x,
                          window.clientGeometry.y - window.frameGeometry.y];
callDBus("{bus.get_unique_name()}", "/io/github/a11y/Compare", "io.github.a11y.Compare",
         "Geometry", JSON.stringify(offset || null));
''', loop.run)
        if reply.result is None:
            raise RuntimeError(f'KWin did not report the fixture client geometry for {title!r}')
        return reply.result
    finally:
        if GLib.MainContext.default().find_source_by_id(deadline):
            GLib.source_remove(deadline)
        reply.remove_from_connection()
        bus.close()


def x11_display_rects(env):
    # GDK can report the Xvfb mode (1280x1024) rather than its root drawable (1280x800).
    # Read the actual drawable, and for the opt-in pair read back RandR's monitors.
    root = subprocess.check_output(['xwininfo', '-root'], text=True, env=env, timeout=3)
    width, height = (int(re.search(rf'^\s*{key}:\s*(\d+)$', root, re.M)[1]) for key in ('Width', 'Height'))
    if env.get('A11Y_ISOLATED_OUTPUTS') != '2':
        return [[0, 0, width, height]]
    left = width // 2
    output = subprocess.check_output(['xrandr', '--query'], text=True, env=env, timeout=3)
    connector = next(line.split()[0] for line in output.splitlines() if ' connected ' in line)
    for name, x, span, source in (('compare-left', 0, left, connector),
                                  ('compare-right', left, width - left, 'none')):
        subprocess.run(['xrandr', '--setmonitor', name, f'{span}/{span//4}x{height}/{height//4}+{x}+0', source],
                       env=env, timeout=3, check=True, stdout=subprocess.DEVNULL)
    active = subprocess.check_output(['xrandr', '--listactivemonitors'], text=True, env=env, timeout=3)
    rects = sorted([int(x), int(y), int(w), int(h)] for w, h, x, y in
                   re.findall(r'(\d+)/\d+x(\d+)/\d+([+-]\d+)([+-]\d+)', active))
    if rects != [[0, 0, left, height], [left, 0, width - left, height]]:
        raise RuntimeError(f'Xvfb did not expose the requested logical monitor pair: {active}')
    return rects


def sway_display_focused(pid):
    # A headless seat can focus a container before a virtual keyboard exists.
    # GTK's active property alone cannot verify this initial compositor focus.
    stack = [json.loads(subprocess.check_output(['swaymsg', '-t', 'get_tree'], text=True, timeout=3))]
    while stack:
        row = stack.pop()
        if row['focused']:
            return row.get('pid') == pid and row['name'] == TITLE['display']
        stack.extend(row['nodes'])
        stack.extend(row['floating_nodes'])
    return False


def prepare_sway_display(fixture, log):
    title = TITLE['display']
    outputs = json.loads(subprocess.check_output(['swaymsg', '-t', 'get_outputs'], text=True, timeout=3))
    secondary = next((row['name'] for row in outputs if row['active'] and row['name'] == 'HEADLESS-2'), None)
    commands = ([f'move container to output {secondary}'] if secondary else []) + ['fullscreen enable', 'focus']
    target = f'[title="^{title}$"]'
    command = ['swaymsg', f'{target} ' + ', '.join(commands)]
    if not until(lambda: subprocess.run(command, stdout=log, stderr=log, timeout=3).returncode == 0):
        raise RuntimeError('sway did not place the display fixture')
    pid = get_json(fixture.path('display'))['pid']
    if not until(lambda: sway_display_focused(pid)):
        raise RuntimeError('sway did not give the display fixture keyboard focus')


def valid_composite(size, displays):
    if not isinstance(size, (list, tuple)) or len(displays) < 2:
        return False
    left, top = min(r[0] for r in displays), min(r[1] for r in displays)
    width = max(x + w for x, y, w, h in displays) - left
    height = max(y + h for x, y, w, h in displays) - top
    if any(abs(w / h - width / height) < .01 for x, y, w, h in displays):
        # A single-output capture can have the same aspect ratio; require native union size in that case.
        return size[0] >= width and size[1] >= height
    return abs(size[0] / size[1] - width / height) < .012


def activate_fixture(fixture, mode, log):
    platform = fixture.args.platform
    title = TITLE[mode]
    if platform == 'x11':
        subprocess.run(['xdotool', 'search', '--name', '^' + title + '$', 'windowactivate', '--sync'],
                       env=fixture.env, stdout=log, stderr=log, timeout=3, check=True)
    elif platform == 'kwin':
        from verify_wayland_input import kwin_focus
        kwin_focus(Path(fixture.env['XDG_RUNTIME_DIR']), title)
    elif platform == 'sway':
        command = ['swaymsg', f'[title="^{title}$"] focus']
        # GTK's first state write can precede the compositor mapping its toplevel.
        if not until(lambda: subprocess.run(command, stdout=log, stderr=log, timeout=3).returncode == 0):
            raise RuntimeError(f'sway did not map {title!r}; see fixture log')
    elif platform == 'gnome':
        subprocess.run(['gdbus', 'call', '--session', '--dest', 'org.gnome.Shell', '--object-path',
                        '/org/gnome/Shell', '--method', 'org.freedesktop.DBus.Properties.Set',
                        'org.gnome.Shell', 'OverviewActive', '<false>'], check=True, stdout=log, timeout=3)


def benchmark(args):
    selected = ('display_all', *DISPLAY_INPUT) if args.platform in ('gnome', 'sway') else CASES
    cases = args.case or [name for name in selected if args.group == 'all' or
                          ((name in FRONT) == (args.group == 'front'))]
    if args.platform == 'mac' and not args.mac_front and FRONT.intersection(cases):
        raise SystemExit('macOS foreground cases require --mac-front and the foreground desktop lock')
    if args.platform != 'mac':
        require_isolated(args.platform)
    output = args.out_dir / f'compare-{args.platform}.json'
    now = time.perf_counter()
    update = args.merge or args.append
    report = get_json(output) if update else {}
    previous_cases = report.get('cases', {})
    with tempfile.TemporaryDirectory(prefix='compare-fixture-', dir=args.out_dir) as work, \
            (args.out_dir / f'compare-{args.platform}-tools.log').open('a' if update else 'w') as log:
        fixture = Fixture(Path(work), args)
        x11_rects = x11_display_rects(fixture.env) if (
            args.platform == 'x11' and any(name in ('display_all', *DISPLAY_INPUT) for name in cases)) else None
        a11y = computer = strict = compositor = None
        try:
            if args.platform in ('kwin', 'gnome'):
                # Both destinations are under the isolated session, never the user's real portal/profile.
                runtime = Path(os.environ['XDG_RUNTIME_DIR'])
                if any(not Path(fixture.env.get(key, '/')).is_relative_to(runtime)
                       for key in ('XDG_CONFIG_HOME', 'XDG_DATA_HOME')):
                    if args.platform == 'kwin':
                        raise RuntimeError('KWin measurement needs A11Y_ISOLATED_PORTALS=1')
                fixture.env['A11Y_AUTOPILOT_NATIVE_HOSTS_DIR'] = str(fixture.work / 'native-hosts')
                installed = subprocess.run([str(args.bin), 'install', '--allow-input'], env=fixture.env,
                                           stdout=log, stderr=log, timeout=15)
                if installed.returncode:
                    print('Private portal registration failed; its tool errors will be recorded', file=sys.stderr, flush=True)
            if args.platform == 'x11' and (xcompmgr := shutil.which('xcompmgr')):
                compositor = subprocess.Popen([xcompmgr, '-a'], env=fixture.env, stdout=log, stderr=log)
            fixture.start('small', log)
            if 'tree_big' in cases:
                fixture.start('big', log)
            if 'canvas' in cases or 'canvas_background' in cases or (BACKGROUND_POINTER.intersection(cases) and not fixture.mac):
                fixture.start('canvas', log)
            if set(DISPLAY_INPUT).intersection(cases):
                fixture.start('display', log)
                if args.platform == 'sway':
                    prepare_sway_display(fixture, log)
                else:
                    activate_fixture(fixture, 'display', log)
            if not fixture.mac and set(GESTURES).intersection(cases):
                fixture.start('gesture', log)
            if set(WORKFLOW).intersection(cases):
                fixture.start('workflow', log)
            with_front = (args.mac_front or not fixture.mac) and any(name not in BACKGROUND_POINTER for name in cases)
            env = dict(fixture.env, COMPARE_FRONT='1' if with_front else '')
            a11y = Desktop(args.bin, env, log)
            computer = Computer(args.sdk_dir, args.bun, fixture.work, env, log)
            if env['COMPARE_FRONT'] and BACKGROUND_POINTER.intersection(cases):
                strict = Computer(args.sdk_dir, args.bun, fixture.work, dict(env, COMPARE_FRONT=''), log)
            caps = computer.attempt({'name': 'capabilities'})
            info = a11y.data('desktop_info', {})
            # Do not retain unrelated focused application names from the real Mac desktop.
            info.pop('focusedWindow', None)
            with args.bin.open('rb') as binary:
                provenance = {'path': str(args.bin), 'sha256': hashlib.file_digest(binary, 'sha256').hexdigest()}
            sdk = get_json(args.sdk_dir / 'node_modules/@oh-my-pi/pi-coding-agent/package.json')['version']
            if report and (report.get('binary') != provenance or report.get('omp_sdk') != sdk):
                raise SystemExit('--merge and --append require the same binary and SDK version')
            report.update(platform=args.platform, binary=provenance, omp_sdk=sdk, idle_wait_included=True,
                          computer_capabilities=caps.get('value', caps), a11y_info=info, cases=previous_cases)
            if args.platform == 'gnome' and set(DISPLAY_INPUT).intersection(cases):
                # The first portal frame can show the permission dialog. Establish
                # the private screencast outside the timed pairs, as in the live probe.
                def portal_setup():
                    try:
                        return a11y.raw('desktop_screenshot', {'display': 'active', 'image': False},
                                        timeout=24)
                    except (RuntimeError, TimeoutError) as error:
                        print(f'Private GNOME portal setup: {error}', file=sys.stderr, flush=True)
                portal_consent(args.platform, portal_setup)
                activate_fixture(fixture, 'display', log)
            next_mac_attempt = 0
            for name in cases:
                background = name in BACKGROUND_POINTER
                wayland_paste = (name == 'paste_rich' and not fixture.mac
                                 and os.environ.get('XDG_SESSION_TYPE') == 'wayland')
                sdk = strict if background and strict is not None else computer
                mode = ('display' if name in DISPLAY_INPUT else
                        'gesture' if not fixture.mac and name in GESTURES else
                        'workflow' if name in WORKFLOW else
                        {'tree_big': 'big', 'canvas': 'canvas', 'canvas_background': 'canvas',
                         'open_app': 'opened', 'open_file': 'opened'}.get(name, 'small'))
                spec = {'name': name, 'platform': args.platform, 'title': TITLE[mode],
                        'choiceControl': 'Fixture Choice' if fixture.mac else 'Parity Combo',
                        'choice': 'Choice Two' if fixture.mac else 'Beta',
                        'menu': ['Fixture', 'Checked Item'] if fixture.mac else ['File', 'Menu Action'],
                        'context': 'Context Command' if fixture.mac else 'Context Action',
                        'work': str(fixture.work), 'bin': str(args.bin),
                        'probe': [sys.executable, str(Path(__file__).resolve())],
                        'fixtureState': str(fixture.path(mode)),
                        'marks': MARKS, 'path': GESTURE_PATH if name in GESTURES else PATH}
                if name.startswith('open_'):
                    spec.update(app=fixture.app_name, file=str(fixture.file))
                elif name not in WINDOWLESS or name == 'element_at':
                    spec['a11y_window'] = until(lambda: get_window(a11y, spec['title']), 2)
                if name in ('checks', 'branch_loop', 'batch'):
                    spec['buttons'] = [f'Item {i}' for i in CHECKS]
                if name == 'calculate':
                    spec['buttons'] = list(''.join(f'{a}×{b}=' for a, b in EXPRESSIONS))
                if name in ('text', 'korean', 'batch', 'display_type'):
                    spec['text'] = {'korean': '한글 입력', 'display_type': 'Display task 42'}.get(name, 'benchmark value')
                if name == 'paste_rich':
                    spec['richHtml'] = '<strong>Compare bold</strong>'
                if name == 'clipboard' and not fixture.mac:
                    spec['text'] = 'isolated clipboard 한글'
                pad_offset = (0, 0)
                if args.platform == 'kwin' and (background or name in (
                        'click', 'double', 'context', 'drag', 'scroll', 'canvas', 'element_at', *GESTURES)):
                    pid = get_json(fixture.path(mode))['pid']
                    pad_offset = kwin_pad_offset(Path(os.environ['XDG_RUNTIME_DIR']), spec['title'], pid)
                previous = previous_cases.get(name, {}) if args.append else {}
                samples = previous.get('samples', {'computer': [], 'a11y': []})
                order_log = previous.get('order', [])
                first_trial = len(order_log)
                computer_skip = None
                for trial in range(first_trial, first_trial + args.trials):
                    pair = ('computer', 'a11y') if trial % 2 == 0 else ('a11y', 'computer')
                    order_log.append(pair)
                    clipboard = []
                    for pick, engine in enumerate(pair):
                        if engine == 'computer' and computer_skip:
                            samples[engine].append({'ok': False, 'skipped': computer_skip})
                            continue
                        if fixture.mac and args.mac_front and (remaining := next_mac_attempt - time.monotonic()) > 0:
                            time.sleep(remaining)
                        # Distinct points on the same surface keep GTK's multi-click history
                        # from counting the previous trial as part of this one.
                        spec['clickX'] = .5 if name == 'background_ax' else .32 + .23 * pick
                        if name == 'display_drag' and not fixture.mac:
                            # Consecutive drags cannot be classified as a double click at the same start.
                            spec['path'] = ((.14 + .12 * pick, PATH[0][1]), *PATH[1:])
                        if mode == 'opened':
                            fixture.close_launched()
                        token = f'{name}-{trial}-{engine}'
                        spec['start'] = trial % 2
                        spec['clipboardSeed'] = f'comparison clipboard {token}'
                        reset = mode != 'opened' and (name not in READ_ONLY or name == 'clipboard' and not fixture.mac)
                        before = fixture.reset(mode, token, name, spec) if reset else get_json(fixture.path(mode))
                        if wayland_paste:
                            # Give GTK a current Wayland input serial to publish its own offer.
                            # Setup is outside both measurements; verify the actual selection.
                            window = spec.get('a11y_window') or a11y.window(spec['title'])
                            seeded = a11y.data('desktop_run', {'window': window['id'], 'items': [
                                {'steps': [{'op': 'key', 'key': 'f5', 'takeover': True}]},
                            ]})
                            if seeded['done'] != 1:
                                raise RuntimeError(f'Could not seed the GTK clipboard: {seeded["failures"]}')
                            if not until(lambda: a11y.data(
                                'desktop_clipboard', {'action': 'read'}
                            ).get('text') == spec['clipboardSeed']):
                                raise RuntimeError('GTK did not publish the clipboard for the rich paste benchmark')
                        needs_focus = (mode == 'display' or name in ('focused', 'element_at', 'annotate')
                                       or name == 'chord_hold' and args.platform == 'kwin'
                                       or args.platform == 'x11' and name in ('click', 'double', 'context', 'drag', 'scroll', 'canvas'))
                        sway_focus_failed = False
                        if args.platform == 'sway' and mode == 'display':
                            pid = before['pid']
                            if not sway_display_focused(pid):
                                activate_fixture(fixture, mode, log)
                                sway_focus_failed = not until(lambda: sway_display_focused(pid))
                                before = get_json(fixture.path(mode))
                        elif not fixture.mac and needs_focus and not before.get('active'):
                            activate_fixture(fixture, mode, log)
                            before = until(lambda: data if (data := get_json(fixture.path(mode))).get('active') else None) or before
                        if fixture.mac and (mode == 'display' or name in ('focused', 'element_at')):
                            fixture_pid = before['pid']
                            if before.get('front') != fixture_pid:
                                # Only the fixture process is activated, under the foreground lock.
                                subprocess.run(['/usr/bin/osascript', '-e',
                                                f'tell application "System Events" to set frontmost of first process whose unix id is {fixture_pid} to true'],
                                               stdout=log, stderr=log, check=True, timeout=4)
                            def fixture_focused():
                                data = get_json(fixture.path(mode))
                                return data if data.get('front') == fixture_pid and (
                                    name != 'display_type' or data.get('notesFocused')) else None
                            before = until(fixture_focused)
                            if not before:
                                raise RuntimeError(f'own macOS fixture did not get required focus for {name}')
                        if background and not fixture.mac and before.get('active'):
                            activate_fixture(fixture, 'small' if mode == 'canvas' else 'canvas', log)
                            before = until(lambda: data if not (data := get_json(fixture.path(mode))).get('active') else None) or before
                        rect = before.get('checkbox' if name == 'background_ax' else 'pad')
                        if rect:
                            x, y, w, h = rect
                            spec['pad'] = [x + pad_offset[0], y + pad_offset[1], w, h]
                        if mode == 'display':
                            if fixture.mac:
                                if not (display := before.get('displayId')):
                                    raise RuntimeError('own macOS display fixture has no display')
                                spec.update(display=display, displayMarker=before['displayMarker'])
                            elif args.platform == 'x11' and x11_rects and len(x11_rects) > 1:
                                spec['display'] = 'all'
                            else:
                                spec['display'] = next((d['id'] for d in info.get('displays', ())
                                                        if [d[k] for k in ('x', 'y', 'width', 'height')] ==
                                                        before.get('monitor')), 'active')
                        if name in ('element_at', 'annotate'):
                            row = get_window(a11y, spec['title']) or spec.get('a11y_window') or {}
                            spec['origin'] = [row.get('x', 0), row.get('y', 0)]
                            if name == 'element_at':
                                x, y, w, h = before['entry']
                                spec['elementPoint'] = [spec['origin'][0] + pad_offset[0] + x + w / 2,
                                                        spec['origin'][1] + pad_offset[1] + y + h / 2]
                        if fixture.mac and args.mac_front:
                            awake = get_json(fixture.path('small'))
                            mac_front, mac_pointer = awake.get('front'), awake.get('pointer')
                        if not fixture.mac and background:
                            focused_before = a11y.data('desktop_info', {}).get('focusedWindow')
                            if args.platform == 'kwin':
                                from verify_wayland_input import kwin_point
                                runtime = Path(os.environ['XDG_RUNTIME_DIR'])
                                pointer_before = kwin_point(runtime)
                        def execute():
                            if sway_focus_failed:
                                return {'error': 'sway display fixture did not get keyboard focus; nothing sent'}
                            try:
                                return (sdk if engine == 'computer' else a11y).attempt(spec)
                            except (TimeoutError, RuntimeError, OSError) as error:
                                return {'error': str(error)}
                        needs_portal = name in ('display_all', *DISPLAY_INPUT) or (
                            engine == 'computer' and name in ('canvas_background', *GESTURES, 'paste_rich',
                                                               'annotate', 'chord_hold'))
                        sample = portal_consent(args.platform, execute) if needs_portal else execute()
                        if engine == 'computer':
                            portal_timeout = PORTAL_TIMEOUT in sample.get('error', '')
                            if args.platform == 'sway' and (portal_timeout or sample.get('deadline_exceeded')):
                                cancel_private_sway_picker()
                            if portal_timeout and args.skip_computer_on_portal_timeout and args.platform in ('kwin', 'gnome', 'sway'):
                                computer_skip = 'screen-share portal timed out on an earlier sample of this case'
                        if fixture.mac and args.mac_front:
                            next_mac_attempt = time.monotonic() + MAC_FOREGROUND_COOLDOWN
                        try:
                            value = resolve_value(name, sample)
                        except (OSError, ValueError) as error:
                            sample['error'] = str(error)
                            value = None
                        if name == 'clipboard':
                            clipboard.append((sample, value))
                            ok = isinstance(value, str) and (not spec.get('text') or value == digest(spec['text']))
                            sample.pop('value', None)  # No real clipboard contents or fingerprint in reports.
                        elif name == 'tree_big':
                            ok = value == 600
                        elif name == 'window':
                            ok = value == spec['title']
                        elif name in ('tree_small', 'find'):
                            ok = value is True
                        elif name == 'screenshot':
                            ok = bool(isinstance(value, (tuple, list)) and value[0] >= 300 and value[1] >= 300)
                        elif name == 'zoom':
                            ok = isinstance(value, dict) and list(value['zoom']) == [120, 90]
                        elif name == 'display_all':
                            displays = x11_rects if x11_rects else before.get('displayRects', [])
                            sample['display_rects'] = displays
                            if x11_rects:
                                expected = (max(x + w for x, y, w, h in displays),
                                            max(y + h for x, y, w, h in displays))
                                ok = isinstance(value, (tuple, list)) and tuple(value) == expected
                                sample['display_coverage'] = ('single-xvfb-root' if len(displays) == 1
                                                              else 'logical-randr-pair')
                            else:
                                ok = valid_composite(value, displays)
                                if len(displays) < 2 and not sample.get('error'):
                                    sample['error'] = 'fixture observed fewer than two outputs; composite coverage not verified'
                        elif name in ('focused', 'element_at'):
                            expected = '"Notes"'
                            ok = (name != 'focused' or before.get('notesFocused')) and (
                                isinstance(value, str) and expected in value
                                or isinstance(value, dict) and 'Notes' in (value.get('title'), value.get('description')))
                        elif name == 'annotate':
                            ok = isinstance(value, dict) and value.get('presented') and len(set(value['ids'])) == 5 and all(
                                value.get(key) for key in ('shown', 'moved', 'cleared'))
                        else:
                            def checked():
                                data = get_json(fixture.path(mode))
                                return data if data and final_state(spec, data) else None
                            # Keep observing after delivery so late duplicate clicks or releases fail too.
                            if name in (*GESTURES, 'canvas_background', 'chord_hold', 'batch', 'branch_loop', 'paste_rich', *DISPLAY_INPUT):
                                if not sample.get('error'):
                                    until(checked, .6)
                                time.sleep(.08)
                                receipt = checked()
                            else:
                                receipt = until(checked, .6) if not sample.get('error') else checked()
                            after = receipt or get_json(fixture.path(mode))
                            if wayland_paste:
                                # Takeover may have restored focus to another app. A Wayland
                                # client without keyboard focus need not get the current offer.
                                # Read the seat selection, as we did before the timed attempt.
                                try:
                                    restored = a11y.data('desktop_clipboard', {'action': 'read'}).get('text')
                                except (OSError, RuntimeError) as error:
                                    sample['clipboard_probe_error'] = str(error)
                                    restored = None
                                sample['clipboard_restored'] = restored == spec['clipboardSeed']
                            elif name == 'paste_rich':
                                restored = fixture.clipboard_receipt(mode, token)
                                sample['clipboard_restored'] = bool(restored and restored.get('clipboardAfter') == spec['clipboardSeed'])
                            if name in GESTURES:
                                receipt = receipt and isinstance(value, dict) and value.get('held') and (
                                    len(size := value.get('size', ())) == 2 and all(size))
                            sample['receipt'] = state_receipt(after)
                            ok = bool(receipt) and (not name.startswith('open_') or value is True)
                            if name == 'paste_rich':
                                if ok and not sample['clipboard_restored'] and not sample.get('error'):
                                    if error := sample.get('clipboard_probe_error'):
                                        sample['error'] = f'fixture received HTML, but clipboard restoration could not be verified: {error}'
                                    else:
                                        sample['error'] = 'fixture received HTML, but its previous clipboard was not restored'
                                ok = ok and sample['clipboard_restored']
                            if background:
                                if fixture.mac:
                                    owner = before.get('front')
                                    front_preserved = owner is not None and owner == after.get('front')
                                    behind = owner is not None and owner != before['pid']
                                else:
                                    focused_after = a11y.data('desktop_info', {}).get('focusedWindow')
                                    front_preserved = bool(focused_before and focused_after and focused_before['id'] == focused_after['id'])
                                    behind = not before.get('active', True)
                                if args.platform == 'kwin':
                                    pointer_preserved = pointer_before == kwin_point(runtime)
                                else:
                                    pointer_preserved = before.get('pointer') is not None and before['pointer'] == after.get('pointer')
                                sample['focus'] = dict(behind=behind, front_preserved=front_preserved, pointer_preserved=pointer_preserved)
                                ok = ok and behind and front_preserved and pointer_preserved
                        if fixture.mac and args.mac_front:
                            awake = get_json(fixture.path('small'))
                            sample['desktop_after'] = {
                                'front_preserved': mac_front is not None and awake.get('front') == mac_front,
                                'pointer_preserved': mac_pointer is not None and awake.get('pointer') == mac_pointer,
                            }
                        if name in ('screenshot', 'zoom', 'display_all', *GESTURES):
                            sample['value'] = value
                        sample['ok'] = bool(ok and not sample.get('error'))
                        if not sample['ok'] and not sample.get('error'):
                            sample['error'] = (f'{name} returned no element at the fixture’s expected target'
                                               if name in ('focused', 'element_at') and value is None
                                               else 'independent fixture/return-value check did not match')
                        samples[engine].append(sample)
                        if engine == 'a11y' and sample.get('deadline_exceeded'):
                            # An app launch may keep the backend and its input lock
                            # occupied even after cancellation. Do not time that
                            # same blocked request again in the next trial.
                            a11y.close()
                            a11y = Desktop(args.bin, env, log)
                            if mode != 'opened' and name not in WINDOWLESS:
                                spec['a11y_window'] = get_window(a11y, spec['title'])
                    if name == 'clipboard' and not spec.get('text') and len(clipboard) == 2:
                        (left, a), (right, b) = clipboard
                        if left['ok'] and right['ok'] and a != b:
                            for sample in (left, right):
                                sample.update(ok=False, error='read-only clipboard results differed in this pair')
                summaries = {engine: summary(records) for engine, records in samples.items()}
                cp, ax = summaries['computer']['median_ms'], summaries['a11y']['median_ms']
                previous_cases[name] = {'order': order_log, 'samples': samples, 'summary': summaries,
                                        'speedup': round(cp / ax, 3) if cp is not None and ax else None}
                report['wall_ms'] = round((time.perf_counter() - now) * 1000, 3)
                atomic(output, report)
                def counts(engine):
                    row = summaries[engine]
                    suffix = f' ({row["skipped"]} skipped)' if row['skipped'] else ''
                    return f'{row["ok"]}/{row["total"]} {engine}{suffix}'
                print(f'{args.platform} {name}: {counts("computer")}, {counts("a11y")}, {cp} / {ax} ms',
                      file=sys.stderr, flush=True)
                for engine, records in samples.items():
                    if error := next((r['error'] for r in records if r.get('error')), None):
                        print(f'  {engine}: {error}', file=sys.stderr, flush=True)
            if args.model_wall:
                report['model_cli_once'] = model_wall(args)
                atomic(output, report)
        finally:
            if strict:
                strict.close()
            if computer:
                computer.close()
            if a11y:
                a11y.close()
            fixture.close()
            if compositor and compositor.poll() is None:
                compositor.terminate()
                compositor.wait(timeout=3)


def get_window(desktop, title):
    try:
        return desktop.window(title)
    except RuntimeError:
        return None


def write_report(out):
    lines = ['# OMP computer / a11y-autopilot 기준 측정', '',
             '성공한 표본의 중앙값과 최악값(최댓값)을 ms로 표시합니다. 실패 시간은 JSON에 별도로 남깁니다. 같은 시험 앱을 초기화한 뒤 도구의 순서를 번갈아 바꿨습니다.',
             'computer의 사용자 유휴 대기는 별도로 계측할 수 없어 표의 시간에 포함합니다. JSON에서 `idle_wait_ms: null`은 대기 시간 미계측을 뜻합니다.',
             'computer는 모델 없이 SDK의 실제 JS Eval 셀 안에서 `computer.run`을 측정했습니다. a11y는 상주 MCP 프로세스와의 왕복을 합산했습니다. 앱 초기화와 최종 상태 독립 확인은 제외합니다.',
             '단계 중앙값은 표본별로 각각 계산하므로 합이 전체 중앙값과 일치하지 않을 수 있습니다. `server_run`은 MCP `run` 시간에 이미 포함됩니다.',
             '`background`, `background_ax`, `canvas_background`는 takeover를 거절하고 앞 창과 포인터가 유지되는지 확인합니다.', '']
    for platform in PLATFORMS:
        path = out / f'compare-{platform}.json'
        if path.exists() and not path.stat().st_size:
            continue
        report = get_json(path)
        if not report:
            continue
        lines += [f'## {platform} (OMP SDK {report["omp_sdk"]})', '',
                  '| 작업 | computer 성공 / 중앙값 / 최악값 | a11y 성공 / 중앙값 / 최악값 | 배율 |', '|---|---:|---:|---:|']
        only = {'computer': [], 'a11y': []}
        breakdown = []
        for name in CASES:
            if name not in report['cases']:
                continue
            case = report['cases'][name]
            cp, ax = (case['summary'][key] for key in ('computer', 'a11y'))
            def entry(s):
                fmt = lambda n: f'{n:.2f}' if n is not None else '—'
                skipped = f' (건너뜀 {s["skipped"]})' if s.get('skipped') else ''
                return f'{s["ok"]}/{s["total"]}{skipped} / {fmt(s["median_ms"])} / {fmt(s.get("worst_ms"))}'
            ratio = case['speedup']
            lines.append(f'| {name} | {entry(cp)} | {entry(ax)} | {f"{ratio:.2f}×" if ratio is not None else "—"} |')
            for a, b, label in ((cp, ax, 'computer'), (ax, cp, 'a11y')):
                if a['ok'] and not b['ok']:
                    only[label].append(name)
            if ratio is not None and ratio < 100:
                phase_text = lambda s: ', '.join(f'{key} {value:.2f}' for key, value in s['phases_ms'].items())
                overhead = max(0, (cp['median_eval_ms'] or cp['median_ms']) - cp['median_ms'])
                sdk_overhead = max(0, (cp['median_sdk_ms'] or cp['median_ms']) - (cp['median_eval_ms'] or cp['median_ms']))
                breakdown.append(f'- `{name}`: computer {phase_text(cp)} (셀 외 Eval 약 {overhead:.2f}, SDK 왕복 약 {sdk_overhead:.2f}); a11y {phase_text(ax)}.')
        lines.extend(['', f'computer만 성공: {", ".join(only["computer"]) or "없음"}.',
                      f'a11y만 성공: {", ".join(only["a11y"]) or "없음"}.', ''])
        if breakdown:
            lines.extend(['**100배 미만인 작업의 단계별 시간(ms)**', '', *breakdown, ''])
        if 'model_cli_once' in report:
            lines.extend([f'모델을 포함한 CLI 1회: `{json.dumps(report["model_cli_once"], ensure_ascii=False)}`.', ''])
        if platform == 'mac':
            lines.extend(['Mac의 `clipboard` 항목은 읽기 전용입니다. `paste_rich`는 `--mac-front`가 필요합니다.', ''])
    (out / 'compare.md').write_text('\n'.join(lines) + '\n', encoding='utf-8')


def main():
    if len(sys.argv) in (3, 4) and sys.argv[1] == '--marker-png':
        expected = json.loads(sys.argv[3]) if len(sys.argv) == 4 else None
        print(json.dumps(marker_rect(Path(sys.argv[2]).read_bytes(), expected=expected)))
        return
    if len(sys.argv) == 3 and sys.argv[1] == '--annotation-probe':
        spec = json.loads(sys.argv[2])
        try:
            observed = probe_annotation(spec, MARKS, moved=spec['moved'], cleared=spec['cleared'])
            print(json.dumps({'observed': observed}))
        except (RuntimeError, ValueError, OSError, subprocess.SubprocessError) as error:
            print(json.dumps({'observed': False, 'error': str(error)}))
        return
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--platform', choices=PLATFORMS)
    p.add_argument('--bin', type=Path, default=Path.home() / '.cargo/bin/a11y-autopilot')
    p.add_argument('--sdk-dir', type=Path)
    p.add_argument('--bun', default='bun')
    p.add_argument('--omp', default='omp')
    p.add_argument('--out-dir', type=Path, default=ROOT / 'target')
    p.add_argument('--trials', type=int, default=5)
    p.add_argument('--case', action='append', choices=CASES)
    p.add_argument('--group', choices=['all', 'background', 'front'], default='all')
    p.add_argument('--mac-front', action='store_true')
    p.add_argument('--skip-computer-on-portal-timeout', action='store_true')
    update = p.add_mutually_exclusive_group()
    update.add_argument('--merge', action='store_true')
    update.add_argument('--append', action='store_true')
    p.add_argument('--model-wall', metavar='MODEL')
    p.add_argument('--report-only', action='store_true')
    p.add_argument('--json-stdout', action='store_true', help='emit this platform’s JSON on stdout after measurement')
    p.add_argument('--list', action='store_true')
    args = p.parse_args()
    if args.list:
        print('\n'.join(name + (' (--mac-front)' if name in FRONT else '') for name in CASES))
        return
    args.out_dir = args.out_dir.resolve()
    args.out_dir.mkdir(parents=True, exist_ok=True)
    if not args.report_only:
        if not args.platform or args.trials < 1:
            p.error('measurement requires --platform and at least one trial')
        args.bin = args.bin.expanduser().resolve(strict=True)
        args.sdk_dir = (args.sdk_dir or args.out_dir / 'compare-sdk').resolve(strict=True)
        args.bun = shutil.which(args.bun) or args.bun
        benchmark(args)
        if args.json_stdout:
            print('COMPARE_REPORT ' + json.dumps(get_json(args.out_dir / f'compare-{args.platform}.json'), ensure_ascii=False))
            return
    write_report(args.out_dir)


if __name__ == '__main__':
    main()
