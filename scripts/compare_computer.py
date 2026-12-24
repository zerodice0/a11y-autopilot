#!/usr/bin/env python3
"""Measure a11y-autopilot against OMP's real JS Eval/computer prelude.

Install the matching SDK in an isolated working directory (Bun >= 1.4.4):
    mkdir -p target/compare-sdk && (cd target/compare-sdk && bun add --exact @oh-my-pi/pi-coding-agent@19.8.11)
Linux (requires system Python with GTK3 GI, and the existing isolation dependencies):
    A11Y_X11_ROOT=/path/to/x11root scripts/isolated_x11.sh /usr/bin/python3 scripts/compare_computer.py --platform x11 --bin ~/.cargo/bin/a11y-autopilot
    A11Y_ISOLATED_PORTALS=1 scripts/isolated_session.sh /usr/bin/python3 scripts/compare_computer.py --platform kwin --bin ~/.cargo/bin/a11y-autopilot
macOS (run foreground-changing cases separately under your desktop lock):
    desk python3 scripts/compare_computer.py --platform mac --bin ~/.cargo/bin/a11y-autopilot --group background
    desk --front python3 scripts/compare_computer.py --platform mac --bin ~/.cargo/bin/a11y-autopilot --mac-front --case click
Use --list to list cases and which need --mac-front. --case can repeat; --merge
updates a subset in place. To fit a short desktop lock, use --append --case NAME
--trials 1 in successive invocations; the paired order continues across batches.
--report-only merges compare-{mac,x11,kwin}.json into compare.md in --out-dir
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
import time
from pathlib import Path

from mcp_client import McpClient, McpError

ROOT = Path(__file__).resolve().parent.parent
FIXTURES = ROOT / 'tests' / 'fixtures'
TITLE = {'small': 'AX Checkbox Fixture', 'big': 'AX Compare Big Fixture',
         'canvas': 'AX Compare Canvas Fixture', 'opened': 'AX Compare Launch Fixture'}
CASES = ('window', 'tree_small', 'tree_big', 'find', 'checks', 'calculate', 'text', 'korean',
         'popup', 'slider', 'menu', 'click', 'double', 'context', 'drag', 'scroll',
         'shortcut', 'hold', 'screenshot', 'zoom', 'clipboard', 'open_app', 'open_file',
         'wait', 'background', 'background_ax', 'canvas')
BACKGROUND_POINTER = frozenset(('background', 'background_ax'))
FRONT = frozenset(('korean', 'popup', 'menu', 'click', 'double', 'context', 'drag', 'scroll',
                   'shortcut', 'hold', 'open_app', 'open_file', 'canvas'))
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

    def shot(self, window):
        content = self.raw('desktop_screenshot', {'window': window}, 'capture')
        image = next(row for row in content if row['type'] == 'image')
        frame = re.search(r'\bf\d+\b', ' '.join(row['text'] for row in content if row['type'] == 'text'))
        return png_header(base64.b64decode(image['data'][:32])), frame.group() if frame else None

    def run(self, window, *steps):
        result = self.data('desktop_run', {'window': window, 'items': [{'steps': steps}],
                                          'stopOnMismatch': True}, 'run')
        self.phases['server_run'] = result['ms']
        if result.get('warnings'):
            self.warnings.extend(result['warnings'])
        if result['done'] != 1:
            raise RuntimeError(json.dumps(result['failures'], ensure_ascii=False))
        return result

    def attempt(self, spec):
        start = time.perf_counter()
        self.phases = {}
        self.warnings = []
        data = {}
        try:
            data['value'] = self.action(spec)
        except (RuntimeError, ValueError, TimeoutError, StopIteration) as error:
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
        return {**data, 'ms': (time.perf_counter() - start) * 1000,
                'phases': self.phases, 'warnings': self.warnings}

    def action(self, spec):
        name = spec['name']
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
            if name == 'drag':
                self.run(window['id'], step('drag', path=[point(.3, .3), point(.5, .5), point(.7, .7)], **opt))
            elif name == 'scroll':
                self.run(window['id'], step('scroll', at=at, dy=240, **opt))
            else:
                extra = {'count': 2} if name == 'double' else {'button': 'right', 'menu': [spec['context']]} if name == 'context' else {}
                self.run(window['id'], step('click', at=at, **opt, **extra))
        return True


class Computer:
    def __init__(self, sdk, bun, work, env, stderr):
        self.proc = subprocess.Popen([bun, str(Path(__file__).with_suffix('.js'))], cwd=work,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr,
                                     env=dict(env, COMPARE_SDK=str(sdk), COMPARE_WORK=str(work)))
        self.buffer = b''
        try:
            self.receive(20)
        except BaseException:
            self.close()
            raise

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
                raise RuntimeError('OMP SDK exited; see compare logs')
            self.buffer += chunk

    def attempt(self, spec):
        timeout = 80 if spec['name'] == 'calculate' else 8
        packet = json.dumps({**spec, 'timeout': timeout}).encode() + b'\n'
        start = time.perf_counter()
        self.proc.stdin.write(packet)
        self.proc.stdin.flush()
        result = self.receive(timeout + 4)
        result['sdk_ms'] = (time.perf_counter() - start) * 1000
        result['ms'] = result.pop('cell_ms', None)
        return result

    def close(self):
        if self.proc.stdin:
            self.proc.stdin.close()
        try:
            self.proc.wait(timeout=4)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()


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

    def reset(self, mode, token, name):
        path = self.path(mode)
        atomic(path.with_suffix('.command'), {'generation': token, 'wait': 'yes' if name == 'wait' else 'no',
                                             'clipboard': 'yes' if name == 'clipboard' and not self.mac else 'no'})
        data = until(lambda: data if (data := get_json(path)).get('generation') == token else None)
        if not data:
            raise RuntimeError(f'fixture did not acknowledge reset {token}')
        return data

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


def final_state(spec, data):
    name, mac = spec['name'], spec['platform'] == 'mac'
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
    phases = {k for r in successes for k in r.get('phases', {})}
    return {'ok': len(successes), 'total': len(attempts), 'median_ms': median(successes, 'ms'),
            'failed_median_ms': median([r for r in attempts if not r['ok']], 'ms'),
            'median_eval_ms': median(successes, 'eval_ms'), 'median_sdk_ms': median(successes, 'sdk_ms'),
            'phases_ms': {k: round(statistics.median(r['phases'][k] for r in successes if k in r['phases']), 3)
                          for k in sorted(phases)}}


def resolve_value(name, result):
    value = result.get('value')
    if name not in ('screenshot', 'zoom') and not isinstance(value, dict):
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
    return clean(value) if name == 'screenshot' else value


def state_receipt(data):
    return {key: value for key, value in data.items() if key not in ('generation', 'passwordLength', 'editor',
                                                                    'reopens', 'resetPresses', 'pointer', 'pad',
                                                                    'checkbox', 'front')}


def require_isolated(platform):
    runtime = Path(os.environ.get('XDG_RUNTIME_DIR', '/not-an-isolated-session'))
    bus = os.environ.get('DBUS_SESSION_BUS_ADDRESS')
    if platform == 'x11':
        display_path = runtime / 'display'
        valid = (runtime.name.startswith('a11y-x11.') and display_path.is_file()
                 and os.environ.get('XAUTHORITY') == str(runtime / 'Xauthority')
                 and os.environ.get('DISPLAY') == ':' + display_path.read_text().strip())
    else:
        socket = os.environ.get('WAYLAND_DISPLAY')
        valid = (runtime.name.startswith('a11y-iso.') and socket == 'wlb'
                 and (runtime / socket).is_socket())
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


def benchmark(args):
    cases = args.case or [name for name in CASES if args.group == 'all' or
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
        a11y = computer = strict = compositor = None
        try:
            if args.platform == 'kwin':
                # Both destinations are under the isolated session, never the user's real portal/profile.
                runtime = Path(os.environ['XDG_RUNTIME_DIR'])
                if any(not Path(fixture.env.get(key, '/')).is_relative_to(runtime)
                       for key in ('XDG_CONFIG_HOME', 'XDG_DATA_HOME')):
                    raise RuntimeError('KWin measurement needs A11Y_ISOLATED_PORTALS=1')
                fixture.env['A11Y_AUTOPILOT_NATIVE_HOSTS_DIR'] = str(fixture.work / 'native-hosts')
                installed = subprocess.run([str(args.bin), 'install', '--allow-input'], env=fixture.env,
                                           stdout=log, stderr=log, timeout=15)
                if installed.returncode:
                    print('Private KWin portal registration failed; its tool errors will be recorded', flush=True)
            if args.platform == 'x11' and (xcompmgr := shutil.which('xcompmgr')):
                compositor = subprocess.Popen([xcompmgr, '-a'], env=fixture.env, stdout=log, stderr=log)
            fixture.start('small', log)
            if 'tree_big' in cases:
                fixture.start('big', log)
            if 'canvas' in cases or (BACKGROUND_POINTER.intersection(cases) and not fixture.mac):
                fixture.start('canvas', log)
            env = dict(fixture.env, COMPARE_FRONT='1' if args.mac_front or not fixture.mac else '')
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
            report.update(platform=args.platform, binary=provenance, omp_sdk=sdk,
                          computer_capabilities=caps.get('value', caps), a11y_info=info, cases=previous_cases)
            for name in cases:
                background = name in BACKGROUND_POINTER
                sdk = strict if background and strict is not None else computer
                mode = {'tree_big': 'big', 'canvas': 'canvas', 'open_app': 'opened', 'open_file': 'opened'}.get(name, 'small')
                spec = {'name': name, 'platform': args.platform, 'title': TITLE[mode],
                        'choiceControl': 'Fixture Choice' if fixture.mac else 'Parity Combo',
                        'choice': 'Choice Two' if fixture.mac else 'Beta',
                        'menu': ['Fixture', 'Checked Item'] if fixture.mac else ['File', 'Menu Action'],
                        'context': 'Context Command' if fixture.mac else 'Context Action'}
                if name.startswith('open_'):
                    spec.update(app=fixture.app_name, file=str(fixture.file))
                elif name != 'clipboard':
                    spec['a11y_window'] = until(lambda: get_window(a11y, spec['title']), 2)
                    # Keep both tools on the same fixture. Other operations use pre-bound handles.
                    prepared = sdk.attempt({**spec, 'name': 'window'})
                    if 'window' in prepared and name != 'window':
                        spec['window'] = prepared['window']
                if name == 'checks':
                    spec['buttons'] = [f'Item {i}' for i in CHECKS]
                if name == 'calculate':
                    spec['buttons'] = list(''.join(f'{a}×{b}=' for a, b in EXPRESSIONS))
                if name in ('text', 'korean'):
                    spec['text'] = 'benchmark value' if name == 'text' else '한글 입력'
                if name == 'clipboard' and not fixture.mac:
                    spec['text'] = 'isolated clipboard 한글'
                pad_offset = (0, 0)
                if args.platform == 'kwin' and (background or name in ('click', 'double', 'context', 'drag', 'scroll', 'canvas')):
                    pid = get_json(fixture.path(mode))['pid']
                    pad_offset = kwin_pad_offset(Path(os.environ['XDG_RUNTIME_DIR']), spec['title'], pid)
                previous = previous_cases.get(name, {}) if args.append else {}
                samples = previous.get('samples', {'computer': [], 'a11y': []})
                order_log = previous.get('order', [])
                first_trial = len(order_log)
                for trial in range(first_trial, first_trial + args.trials):
                    pair = ('computer', 'a11y') if trial % 2 == 0 else ('a11y', 'computer')
                    order_log.append(pair)
                    clipboard = []
                    for pick, engine in enumerate(pair):
                        # Distinct points on the same surface keep GTK's multi-click history
                        # from counting the previous trial as part of this one.
                        spec['clickX'] = .5 if name == 'background_ax' else .32 + .23 * pick
                        if mode == 'opened':
                            fixture.close_launched()
                        reset = mode != 'opened' and (name not in READ_ONLY or name == 'clipboard' and not fixture.mac)
                        before = fixture.reset(mode, f'{name}-{trial}-{engine}', name) if reset else get_json(fixture.path(mode))
                        if background and not fixture.mac and before.get('active'):
                            if args.platform == 'x11':
                                if xdotool := shutil.which('xdotool'):
                                    subprocess.run([xdotool, 'search', '--name', '^' + TITLE['canvas'] + '$',
                                                    'windowactivate', '--sync'], env=fixture.env,
                                                   stdout=log, stderr=log, timeout=3, check=True)
                            elif args.platform == 'kwin':
                                from verify_wayland_input import kwin_focus
                                kwin_focus(Path(os.environ['XDG_RUNTIME_DIR']), TITLE['canvas'])
                            before = until(lambda: data if not (data := get_json(fixture.path(mode))).get('active') else None) or before
                        rect = before.get('checkbox' if name == 'background_ax' else 'pad')
                        if rect:
                            x, y, w, h = rect
                            spec['pad'] = [x + pad_offset[0], y + pad_offset[1], w, h]
                        if fixture.mac and args.mac_front:
                            awake = get_json(fixture.path('small'))
                            mac_front, mac_pointer = awake.get('front'), awake.get('pointer')
                        if not fixture.mac and background:
                            focused_before = a11y.data('desktop_info', {}).get('focusedWindow')
                            if args.platform == 'kwin':
                                from verify_wayland_input import kwin_point
                                runtime = Path(os.environ['XDG_RUNTIME_DIR'])
                                pointer_before = kwin_point(runtime)
                        sample = (sdk if engine == 'computer' else a11y).attempt(spec)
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
                        else:
                            def checked():
                                data = get_json(fixture.path(mode))
                                return data if data and final_state(spec, data) else None
                            receipt = (until(checked, 0.6) if not sample.get('error') else checked())
                            after = receipt or get_json(fixture.path(mode))
                            sample['receipt'] = state_receipt(after)
                            ok = bool(receipt) and (not name.startswith('open_') or value is True)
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
                        if name in ('screenshot', 'zoom'):
                            sample['value'] = value
                        sample['ok'] = bool(ok and not sample.get('error'))
                        if not sample['ok'] and not sample.get('error'):
                            sample['error'] = 'independent fixture/return-value check did not match'
                        samples[engine].append(sample)
                        if engine == 'a11y' and sample.get('deadline_exceeded'):
                            # An app launch may keep the backend and its input lock
                            # occupied even after cancellation. Do not time that
                            # same blocked request again in the next trial.
                            a11y.close()
                            a11y = Desktop(args.bin, env, log)
                            if mode != 'opened' and name != 'clipboard':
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
                trials = len(order_log)
                print(f'{args.platform} {name}: {summaries["computer"]["ok"]}/{trials} computer, '
                      f'{summaries["a11y"]["ok"]}/{trials} a11y, {cp} / {ax} ms', flush=True)
                for engine, records in samples.items():
                    if error := next((r['error'] for r in records if not r['ok']), None):
                        print(f'  {engine}: {error}', flush=True)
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
             '성공한 표본의 중앙값을 ms로 표시합니다. 실패 시간은 JSON에 별도로 남깁니다. 같은 시험 앱을 초기화한 뒤 도구의 순서를 번갈아 바꿨습니다.',
             'computer는 모델 없이 SDK의 실제 JS Eval 셀 안에서 `computer.run`을 측정했습니다. a11y는 상주 MCP 프로세스와의 왕복을 합산했습니다. 앱 초기화와 최종 상태 독립 확인은 제외합니다.',
             '단계 중앙값은 표본별로 각각 계산하므로 합이 전체 중앙값과 일치하지 않을 수 있습니다. `server_run`은 MCP `run` 시간에 이미 포함됩니다.',
             '`background`는 자체 그린 입력면, `background_ax`는 접근성 체크박스입니다. 둘 다 takeover를 거절하고 앞 창과 포인터가 유지되는지 확인합니다. `canvas`만 자체 입력면의 takeover를 허용합니다.', '']
    for platform in ('mac', 'x11', 'kwin'):
        report = get_json(out / f'compare-{platform}.json')
        if not report:
            continue
        lines += [f'## {platform} (OMP SDK {report["omp_sdk"]})', '',
                  '| 작업 | computer 성공 / ms | a11y 성공 / ms | 배율 |', '|---|---:|---:|---:|']
        only = {'computer': [], 'a11y': []}
        breakdown = []
        for name in CASES:
            if name not in report['cases']:
                continue
            case = report['cases'][name]
            cp, ax = (case['summary'][key] for key in ('computer', 'a11y'))
            def entry(s):
                return f'{s["ok"]}/{s["total"]} / ' + (f'{s["median_ms"]:.2f}' if s['median_ms'] is not None else '—')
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
            lines.extend(['Mac 클립보드는 공유 클립보드를 바꾸지 않도록 읽기만 했습니다.', ''])
    (out / 'compare.md').write_text('\n'.join(lines) + '\n', encoding='utf-8')


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--platform', choices=['mac', 'x11', 'kwin'])
    p.add_argument('--bin', type=Path, default=Path.home() / '.cargo/bin/a11y-autopilot')
    p.add_argument('--sdk-dir', type=Path)
    p.add_argument('--bun', default='bun')
    p.add_argument('--omp', default='omp')
    p.add_argument('--out-dir', type=Path, default=ROOT / 'target')
    p.add_argument('--trials', type=int, default=5)
    p.add_argument('--case', action='append', choices=CASES)
    p.add_argument('--group', choices=['all', 'background', 'front'], default='all')
    p.add_argument('--mac-front', action='store_true')
    update = p.add_mutually_exclusive_group()
    update.add_argument('--merge', action='store_true')
    update.add_argument('--append', action='store_true')
    p.add_argument('--model-wall', metavar='MODEL')
    p.add_argument('--report-only', action='store_true')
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
    write_report(args.out_dir)


if __name__ == '__main__':
    main()
