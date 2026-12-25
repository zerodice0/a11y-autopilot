"""Extend the GTK checkbox fixture with independent benchmark receipts."""

import json
import os
import signal
import sys
import time
from pathlib import Path

mode, state, *files = sys.argv[1:]
state = Path(state)
sys.argv = [sys.argv[0], *(['--large', '600'] if mode == 'big' else ['--parity'])]
from gtk_checkboxes import Fixture, Gdk, GLib, Gtk


class RichEditor(Gtk.TextView):
    """Record the offered MIME type and apply the bold span in the test payload."""

    def __init__(self):
        super().__init__()
        self.get_accessible().set_name('Rich Notes')
        self.get_buffer().create_tag('bold', weight=700)
        self.pastes = []

    def do_paste_clipboard(self):
        clipboard = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)
        selection = clipboard.wait_for_contents(Gdk.Atom.intern('text/html', False))
        html = bytes(selection.get_data() or b'').decode('utf-8', errors='replace') if selection else ''
        self.pastes.append(html)
        if '<strong>Compare bold</strong>' in html:
            buffer = self.get_buffer()
            buffer.insert_with_tags_by_name(buffer.get_end_iter(), 'Compare bold', 'bold')
        else:
            super().do_paste_clipboard()


def monitors(window):
    display = window.get_display()
    return [[r.x, r.y, r.width, r.height] for i in range(display.get_n_monitors())
            if (r := display.get_monitor(i).get_geometry())]


class DisplayFixture(Gtk.Window):
    """Display input uses a marker located in the tool's actual delivered PNG."""

    def __init__(self):
        super().__init__(title='AX Compare Display Fixture' if mode == 'display' else 'AX Compare Gesture Fixture')
        self.set_default_size(640, 480)
        if mode == 'display' and os.environ.get('XDG_CURRENT_DESKTOP') == 'GNOME':
            self.fullscreen_on_monitor(self.get_screen(), 0)
        self.generation = ''
        self.previous = None
        self.input_events = []
        self.entry = Gtk.Entry()
        self.entry.get_accessible().set_name('Display Notes')
        fixed = Gtk.Fixed()
        fixed.put(self.entry, 130, 36)
        if mode == 'display':
            self.pad = Gtk.EventBox(width_request=320, height_request=180)
            self.pad.connect('realize', lambda widget: widget.get_window().set_event_compression(False))
        else:
            self.pad = Gtk.Button(width_request=320, height_request=180, focus_on_click=False)
        self.pad.get_accessible().set_name('Input Surface')
        self.pad.set_name('compare-marker')
        css = Gtk.CssProvider()
        idle = b'#e51bad' if mode == 'display' else b'#30506c'
        css.load_from_data(b'#compare-marker { background: ' + idle + b'; border: 0; border-radius: 0; '
                           b'box-shadow: none; transition: none; } #compare-marker.held { background: #16bd7a; }')
        self.pad.get_style_context().add_provider(css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
        fixed.put(self.pad, 130, 100)
        self.pad.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.BUTTON_RELEASE_MASK
                            | Gdk.EventMask.POINTER_MOTION_MASK)
        self.pad.connect('event', self.input_event)
        self.add(fixed)
        self.show_all()
        self.entry.grab_focus()
        self.connect('destroy', Gtk.main_quit)
        GLib.timeout_add(10, self.report)

    def input_event(self, area, event):
        if event.type == Gdk.EventType.BUTTON_PRESS:
            kind = 'press'
            if mode == 'gesture':
                area.get_style_context().add_class('held')
        elif event.type == Gdk.EventType.BUTTON_RELEASE:
            kind = 'release'
            area.get_style_context().remove_class('held')
        elif event.type == Gdk.EventType.MOTION_NOTIFY and event.state & Gdk.ModifierType.BUTTON1_MASK:
            kind = 'drag'
        elif event.type == Gdk.EventType.DOUBLE_BUTTON_PRESS:
            kind = 'double'
        else:
            return False
        _, x, y = event.get_coords()
        self.input_events.append(dict(kind=kind, x=x, y=y,
                                      button=1 if kind == 'drag' else event.get_button()[1]))
        return False

    def report(self):
        command = read_command()
        if command and command['generation'] != self.generation:
            self.generation = command['generation']
            self.input_events.clear()
            self.pad.get_style_context().remove_class('held')
            self.entry.set_text('')
            self.entry.grab_focus()
        def rect(widget):
            xy = widget.translate_coordinates(self, 0, 0)
            return [*xy, widget.get_allocated_width(), widget.get_allocated_height()] if xy else None
        win = self.get_window()
        monitor = self.get_display().get_monitor_at_window(win) if win else None
        output = monitor.get_geometry() if monitor else None
        publish(self, dict(pid=os.getpid(), generation=self.generation, active=self.is_active(),
                           notes=self.entry.get_text(), inputEvents=self.input_events,
                           entry=rect(self.entry), pad=rect(self.pad), displayRects=monitors(self),
                           monitor=[output.x, output.y, output.width, output.height] if output else None))
        return GLib.SOURCE_CONTINUE


def read_command():
    try:
        return json.loads(state.with_suffix('.command').read_text())
    except FileNotFoundError:
        return None


def publish(app, data):
    text = json.dumps(data, sort_keys=True)
    if text != app.previous:
        temporary = state.with_suffix('.part')
        temporary.write_text(text)
        temporary.replace(state)
        app.previous = text


class CompareFixture(Fixture):
    def __init__(self):
        super().__init__()
        self.set_title({'big': 'AX Compare Big Fixture', 'canvas': 'AX Compare Canvas Fixture',
                        'opened': 'AX Compare Launch Fixture',
                        'workflow': 'AX Compare Workflow Fixture'}.get(mode, 'AX Checkbox Fixture'))
        self.generation = ''
        self.previous = None
        self.calc_input = ''
        self.calc_results = []
        self.calc_presses = 0
        self.shortcut_count = 0
        self.key_started = None
        self.key_held_ms = 0
        self.chord_events = []
        self.transitions = []
        self.active_changes = []
        self.loop_count = 0
        self.clipboard_check = ''
        self.clipboard_after = None
        self.clipboard_seed = None
        self.rich = RichEditor()
        self.wait_label = Gtk.Entry(text='pending', editable=False)
        self.wait_label.get_accessible().set_name('Wait Result')
        self.branch_state = Gtk.Entry(editable=False)
        self.branch_state.get_accessible().set_name('Branch State')
        self.slider = Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 1, 10, 1)
        self.slider.set_value(4)
        self.slider.get_accessible().set_name('Fixture Slider')
        self.pad = None
        if mode != 'big':
            grid = self.get_child()
            if mode == 'small' and os.environ.get('XDG_SESSION_TYPE') == 'x11':
                # Keep the input pad and its entire window capture inside Xvfb's 800px root.
                grid.set_row_spacing(1)
                self.move(32, 24)
            self.pad = grid.get_child_at(0, 18)
            if mode == 'canvas':
                grid.remove(self.pad)
                self.remove(grid)
                self.add(self.pad)
            elif mode in ('small', 'workflow'):
                calculator = Gtk.Grid(column_spacing=3, row_spacing=3, margin=6, valign=Gtk.Align.START)
                for i, name in enumerate('1234567890×='):
                    btn = Gtk.Button(label=name)
                    btn.connect('clicked', self.calculate, name)
                    calculator.attach(btn, i % 3, i // 3, 1, 1)
                calculator.attach(self.slider, 0, 4, 3, 1)
                calculator.attach(self.wait_label, 0, 5, 3, 1)
                if mode == 'workflow':
                    advance = Gtk.Button(label='Advance Counter')
                    advance.connect('clicked', self.advance)
                    calculator.attach(advance, 0, 6, 3, 1)
                    scroller = Gtk.ScrolledWindow(min_content_height=45)
                    scroller.add(self.rich)
                    calculator.attach(scroller, 0, 7, 3, 1)
                    calculator.attach(self.branch_state, 0, 8, 3, 1)
                grid.attach(calculator, 2, 0, 1, 10)
        for i, box in enumerate(self.boxes, 1):
            box.connect('toggled', self.checkbox_changed, i)
        self.connect('notify::is-active', lambda *_: self.active_changes.append(self.is_active()))
        self.connect('key-press-event', self.key_event)
        self.connect('key-release-event', self.key_event)
        GLib.timeout_add(10, self.report)

    def checkbox_changed(self, widget, index):
        self.transitions.append([index, widget.get_active()])
        self.branch_state.set_text(','.join(str(i) for i, box in enumerate(self.boxes[:10], 1) if box.get_active()))

    def advance(self, _button):
        self.loop_count += 1
        self.wait_label.set_text(str(self.loop_count))

    def calculate(self, _button, name):
        self.calc_presses += 1
        if name != '=':
            self.calc_input += name
            return
        operands = self.calc_input.split('×')
        if len(operands) == 2 and all(s.isdecimal() for s in operands):
            self.calc_results.append(int(operands[0]) * int(operands[1]))
        self.calc_input = ''

    def key_event(self, _window, event):
        down = event.type == Gdk.EventType.KEY_PRESS
        if down and event.keyval == Gdk.KEY_F5 and self.clipboard_seed is not None:
            Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).set_text(self.clipboard_seed, -1)
            self.clipboard_seed = None
            return True
        if event.keyval in (Gdk.KEY_F6, Gdk.KEY_F7):
            self.chord_events.append([down, Gdk.keyval_name(event.keyval).lower(), event.time])
        if event.keyval == Gdk.KEY_F9:
            if down and self.key_started is None:
                self.key_started = time.monotonic()
            elif not down and self.key_started is not None:
                self.key_held_ms = round((time.monotonic() - self.key_started) * 1000)
                self.key_started = None
        shortcut = Gdk.ModifierType.CONTROL_MASK | Gdk.ModifierType.SHIFT_MASK
        if down and event.keyval == Gdk.KEY_F8 and event.state & shortcut == shortcut:
            self.shortcut_count += 1
        return False

    def reset(self, command):
        token = self.generation = command['generation']
        case = command.get('case')
        for i, box in enumerate(self.boxes, 1):
            box.set_active(case == 'branch_loop' and i % 2 == 0 and i <= 10)
        self.transitions.clear()
        self.active_changes.clear()
        self.chord_events.clear()
        self.notes.set_text('')
        self.rich.get_buffer().set_text('')
        self.rich.pastes.clear()
        self.clipboard_after = None
        self.clipboard_seed = None
        if mode != 'canvas':
            (self.rich if case == 'paste_rich' else self.notes).grab_focus()
        if hasattr(self, 'combo'):
            self.combo.set_active(0)
            self.context_menu.popdown()
            self.input_events.clear()
            self.menu_action = ''
        self.slider.set_value(4)
        self.calc_input = ''
        self.calc_results.clear()
        self.calc_presses = self.shortcut_count = self.key_held_ms = 0
        self.key_started = None
        self.loop_count = int(command.get('start', 0))
        self.wait_label.set_text(str(self.loop_count) if case == 'branch_loop' else 'pending')
        if command.get('clipboard') == 'yes':
            Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).set_text('fixture reset', -1)
        elif case == 'paste_rich':
            if os.environ.get('XDG_SESSION_TYPE') == 'wayland':
                # Request ownership in response to a fresh key event, not a timer.
                self.clipboard_seed = command['clipboardSeed']
            else:
                Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).set_text(command['clipboardSeed'], -1)
        if command.get('wait') == 'yes':
            def ready():
                if token == self.generation:
                    self.wait_label.set_text('ready')
                return GLib.SOURCE_REMOVE
            GLib.timeout_add(350, ready)

    def report(self):
        command = read_command()
        if command and command['generation'] != self.generation:
            self.reset(command)
        if command and (check := command.get('inspectClipboard')) and self.clipboard_check != check:
            self.clipboard_check = check
            self.clipboard_after = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).wait_for_text()
        pointer = None
        if os.environ['XDG_SESSION_TYPE'] == 'x11':
            _, x, y = self.get_display().get_default_seat().get_pointer().get_position()
            pointer = [x, y]
        def geometry(widget):
            if widget is not None and (xy := widget.translate_coordinates(self, 0, 0)):
                return [*xy, widget.get_allocated_width(), widget.get_allocated_height()]
            return None

        pad = geometry(self.pad)
        checkbox = geometry(self.boxes[0]) if mode == 'small' else None
        buffer = self.rich.get_buffer()
        start, end = buffer.get_bounds()
        current = dict(pid=os.getpid(), generation=self.generation, checked=[
            i for i, widget in enumerate(self.boxes, 1) if widget.get_active()],
            active=self.is_active(), pointer=pointer, pad=pad, checkbox=checkbox, notes=self.notes.get_text(),
            choice=self.combo.get_active_text() if hasattr(self, 'combo') else None,
            slider=self.slider.get_value(), calcResults=self.calc_results, calcPresses=self.calc_presses,
            shortcutCount=self.shortcut_count, keyHeldMs=self.key_held_ms, waitValue=self.wait_label.get_text(),
            inputEvents=getattr(self, 'input_events', []), menuAction=getattr(self, 'menu_action', ''),
            openedItems=[str(Path(item).resolve()) for item in files],
            activeChanges=self.active_changes, transitions=self.transitions, loopCount=self.loop_count,
            chordEvents=self.chord_events, entry=geometry(self.notes), notesFocused=self.notes.is_focus(),
            richPastes=self.rich.pastes, richText=buffer.get_text(start, end, True),
            richBold=bool(start.get_tags()), clipboardCheck=self.clipboard_check,
            clipboardAfter=self.clipboard_after, displayRects=monitors(self))
        publish(self, current)
        return GLib.SOURCE_CONTINUE


class MpxCanvas(Gtk.Window):
    """An input surface with no editable or actionable AX controls."""

    def __init__(self):
        super().__init__(title='AX Compare MPX Canvas')
        self.set_default_size(320, 240)
        self.counts = dict(press=0, release=0, double=0, right=0, middle=0,
                           modified=0, motion=0, drag=0, scroll=0, key=0, text='')
        self.held = set()
        self.key_events = []
        self.previous = None
        area = Gtk.DrawingArea(can_focus=True)
        area.add_events(Gdk.EventMask.ALL_EVENTS_MASK)
        area.connect('event', self.on_event)
        area.connect('draw', self.draw_surface)
        self.password = None
        if mode in ('mpx-password', 'mpx-password-transition'):
            layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
            layout.pack_start(area, True, True, 0)
            self.password = Gtk.Entry(visibility=mode == 'mpx-password-transition')
            self.password.get_accessible().set_name('Background Password')
            layout.pack_start(self.password, False, False, 0)
            self.add(layout)
        else:
            self.add(area)
        self.show_all()
        area.grab_focus()
        self.cursors = [Gdk.Cursor.new_from_name(self.get_display(), name)
                        for name in ('crosshair', 'text')]
        GLib.timeout_add(10, self.report)

    @staticmethod
    def draw_surface(_area, cr):
        cr.set_source_rgb(0.16, 0.21, 0.28)
        cr.paint()
        return False

    def on_event(self, _area, e):
        kind = e.type
        if kind in (Gdk.EventType.KEY_PRESS, Gdk.EventType.KEY_RELEASE):
            name = Gdk.keyval_name(e.keyval)
            if name in ('w', 'd'):
                self.key_events.append([kind == Gdk.EventType.KEY_PRESS, name, e.time])
        if kind == Gdk.EventType.BUTTON_PRESS:
            self.held.add(e.button.button)
            self.counts['press'] += 1
            e.get_window().set_cursor(self.cursors[self.counts['press'] % len(self.cursors)])
            if e.button.button == 3:
                self.counts['right'] += 1
            if e.button.button == 2:
                self.counts['middle'] += 1
            if e.state & Gdk.ModifierType.SHIFT_MASK:
                self.counts['modified'] += 1
        elif kind == Gdk.EventType.BUTTON_RELEASE:
            self.held.discard(e.button.button)
            self.counts['release'] += 1
        elif kind == Gdk.EventType.DOUBLE_BUTTON_PRESS:
            self.counts['double'] += 1
        elif kind == Gdk.EventType.MOTION_NOTIFY:
            self.counts['motion'] += 1
            if e.state & Gdk.ModifierType.BUTTON1_MASK:
                self.counts['drag'] += 1
        elif kind == Gdk.EventType.SCROLL:
            self.counts['scroll'] += 1
        elif kind == Gdk.EventType.KEY_PRESS:
            if e.keyval == Gdk.KEY_F9:
                self.counts['key'] += 1
            if e.keyval == Gdk.KEY_F8 and mode == 'mpx-dialog':
                self.ask()
            codepoint = Gdk.keyval_to_unicode(e.keyval)
            if codepoint:
                self.counts['text'] += chr(codepoint)
                if self.counts['text'] == 'abcdefghijklmnop':
                    if mode == 'mpx-password-transition':
                        self.password.set_visibility(False)
                        self.password.grab_focus()
                    elif mode == 'mpx-ping-timeout':
                        os.kill(os.getpid(), signal.SIGSTOP)
        return False

    def ask(self):
        dialog = Gtk.Dialog(title='AX Name', transient_for=self, modal=True)
        entry = Gtk.Entry()
        dialog.get_content_area().add(entry)

        def submit(_entry):
            self.counts.setdefault('submitted', []).append(entry.get_text())
            dialog.destroy()
        entry.connect('activate', submit)
        dialog.show_all()

    def report(self):
        data = json.dumps(dict(self.counts, held=sorted(self.held), keyEvents=self.key_events,
                               passwordLength=self.password.get_text_length() if self.password else 0),
                          ensure_ascii=False, sort_keys=True)
        if data != self.previous:
            temporary = state.with_suffix('.part')
            temporary.write_text(data, encoding='utf-8')
            temporary.replace(state)
            self.previous = data
        return GLib.SOURCE_CONTINUE


app = {
    'mpx': MpxCanvas, 'mpx-password': MpxCanvas, 'mpx-password-transition': MpxCanvas,
    'mpx-ping-timeout': MpxCanvas, 'mpx-dialog': MpxCanvas,
    'display': DisplayFixture, 'gesture': DisplayFixture,
}.get(mode, CompareFixture)()
app.show_all()
Gtk.main()
