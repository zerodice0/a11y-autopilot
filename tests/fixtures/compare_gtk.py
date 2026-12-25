"""Extend the GTK checkbox fixture with independent benchmark receipts."""

import json
import os
import sys
import time
from pathlib import Path

mode, state, *files = sys.argv[1:]
state = Path(state)
sys.argv = [sys.argv[0], *(['--large', '600'] if mode == 'big' else ['--parity'])]
from gtk_checkboxes import Fixture, Gdk, GLib, Gtk


class CompareFixture(Fixture):
    def __init__(self):
        super().__init__()
        self.set_title({'big': 'AX Compare Big Fixture', 'canvas': 'AX Compare Canvas Fixture',
                        'opened': 'AX Compare Launch Fixture'}.get(mode, 'AX Checkbox Fixture'))
        self.generation = ''
        self.previous = None
        self.calc_input = ''
        self.calc_results = []
        self.calc_presses = 0
        self.shortcut_count = 0
        self.key_started = None
        self.key_held_ms = 0
        self.wait_label = Gtk.Entry(text='pending', editable=False)
        self.wait_label.get_accessible().set_name('Wait Result')
        self.slider = Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 1, 10, 1)
        self.slider.set_value(4)
        self.slider.get_accessible().set_name('Fixture Slider')
        self.pad = None
        if mode != 'big':
            grid = self.get_child()
            self.pad = grid.get_child_at(0, 18)
            if mode == 'canvas':
                grid.remove(self.pad)
                self.remove(grid)
                self.add(self.pad)
            elif mode == 'small':
                calculator = Gtk.Grid(column_spacing=3, row_spacing=3, margin=6, valign=Gtk.Align.START)
                for i, name in enumerate('1234567890×='):
                    btn = Gtk.Button(label=name)
                    btn.connect('clicked', self.calculate, name)
                    calculator.attach(btn, i % 3, i // 3, 1, 1)
                calculator.attach(self.slider, 0, 4, 3, 1)
                calculator.attach(self.wait_label, 0, 5, 3, 1)
                grid.attach(calculator, 2, 0, 1, 10)
        self.connect('key-press-event', self.key_event)
        self.connect('key-release-event', self.key_event)
        GLib.timeout_add(10, self.report)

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
        for box in self.boxes:
            box.set_active(False)
        self.notes.set_text('')
        if mode != 'canvas':
            self.notes.grab_focus()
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
        self.wait_label.set_text('pending')
        if command.get('clipboard') == 'yes':
            Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).set_text('fixture reset', -1)
        if command.get('wait') == 'yes':
            def ready():
                if token == self.generation:
                    self.wait_label.set_text('ready')
                return GLib.SOURCE_REMOVE
            GLib.timeout_add(350, ready)

    def report(self):
        try:
            command = json.loads(state.with_suffix('.command').read_text())
        except FileNotFoundError:
            command = None
        if command and command['generation'] != self.generation:
            self.reset(command)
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
        current = dict(pid=os.getpid(), generation=self.generation, checked=[
            i for i, widget in enumerate(self.boxes, 1) if widget.get_active()],
            active=self.is_active(), pointer=pointer, pad=pad, checkbox=checkbox, notes=self.notes.get_text(),
            choice=self.combo.get_active_text() if hasattr(self, 'combo') else None,
            slider=self.slider.get_value(), calcResults=self.calc_results, calcPresses=self.calc_presses,
            shortcutCount=self.shortcut_count, keyHeldMs=self.key_held_ms, waitValue=self.wait_label.get_text(),
            inputEvents=getattr(self, 'input_events', []), menuAction=getattr(self, 'menu_action', ''),
            openedItems=[str(Path(item).resolve()) for item in files])
        text = json.dumps(current, sort_keys=True)
        if text != self.previous:
            temporary = state.with_suffix('.part')
            temporary.write_text(text)
            temporary.replace(state)
            self.previous = text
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
            codepoint = Gdk.keyval_to_unicode(e.keyval)
            if codepoint:
                self.counts['text'] += chr(codepoint)
                if mode == 'mpx-password-transition' and self.counts['text'] == 'abcdefghijklmnop':
                    self.password.set_visibility(False)
                    self.password.grab_focus()
        return False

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


app = MpxCanvas() if mode in ('mpx', 'mpx-password', 'mpx-password-transition') else CompareFixture()
app.show_all()
Gtk.main()
