#!/usr/bin/env python3
"""GTK3 test app for the live verification (see scripts/verify_live.py).

One window with 20 check buttons ("Item 1" ... "Item 20"), an entry labelled
"Notes", a password entry labelled "Password" and a "Reset" button.

The app writes its own state as JSON to the path given as first argument, so the
verification can compare what accessibility reported with what the app really
holds.

Optional arguments for scripts/benchmark_linux.py (the default window is
unchanged without them):

  --large N         adds a scrolled list of N check buttons below "Reset". They
                    have no label child and are named "Large row 0001" ...
                    so each one is a single accessibility node. The state
                    file gains "largeChecked" (1-based indices).
  --sigusr1-reset   SIGUSR1 unchecks every check button without touching the
                    Reset button counter. The state file gains "resetSeq", the
                    number of signals handled.
  --commands        adds a mutable playground controlled by JSON lines on
                    stdin, with a JSON reply after each command (verify_tracking.py).
  --no-listbox      leaves the ListBox out of the playground, so AT-SPI can
                    serve the whole tree in bulk.
  --parity          adds menus, multiline text, a combo box, an input surface
                    and a button for opening a separate dialog.

Needs python-gobject with GTK 3 (run it with the system python3).
"""

import argparse
import json
import os
import signal
import sys
import threading
from collections import Counter

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, GLib, Gtk, Pango  # noqa: E402

_parser = argparse.ArgumentParser(description="GTK3 checkbox fixture")
_parser.add_argument("state_path", nargs="?", default=None)
_parser.add_argument("--large", type=int, default=0, metavar="N")
_parser.add_argument("--sigusr1-reset", action="store_true")
_parser.add_argument("--commands", action="store_true")
_parser.add_argument("--no-listbox", action="store_true")
_parser.add_argument("--parity", action="store_true")
_parser.add_argument("--title", default="AX Checkbox Fixture")
ARGS = _parser.parse_args(sys.argv[1:])
STATE_PATH = ARGS.state_path


SECONDARY_TITLE = "AX Checkbox Fixture Secondary"


class Playground(Gtk.Box):
    """All widget mutations, snapshots and replies run on the GTK thread."""

    def __init__(self, window):
        super().__init__(orientation=Gtk.Orientation.VERTICAL, spacing=2)
        self.get_accessible().set_name("Playground")
        self.owner = window
        self.secondary = None
        self.presses = Counter()
        self.applying = False
        self.burst = []

        self.notebook = Gtk.Notebook()
        for i in range(3):
            self.notebook.append_page(Gtk.Label(label=f"Page contents {i}"), Gtk.Label(label=f"Tab {i}"))
        self.pack_start(self.notebook, False, False, 0)
        self.listbox = None
        if not ARGS.no_listbox:
            self.listbox = Gtk.ListBox(selection_mode=Gtk.SelectionMode.SINGLE)
            for i in range(3):
                self.listbox.add(Gtk.Label(label=f"List choice {i}"))
            self.pack_start(self.listbox, False, False, 0)

        for i in range(2):
            box = self.new_widget("box", f"Tracking box {i}")
            self.insert(self, box, len(self.get_children()))
            if i == 0:
                self.insert(box, self.new_widget("button", "Tracking duplicate 1"), 0)
        for kind, name in (
            ("button", "Tracking removed 0"),
            ("button", "Play button"),
            ("check", "Play check"),
            ("entry", "Play entry"),
        ):
            self.insert(self, self.new_widget(kind, name), len(self.get_children()))

    def start_commands(self):
        # Reading stdin can block, so only the reader (never GTK) waits for it.
        # Serialize requests so each reply sees just that command's mutations.
        def read_commands():
            for line in sys.stdin:
                replied = threading.Event()
                GLib.idle_add(self.apply_and_reply, line, replied)
                replied.wait()
            GLib.idle_add(Gtk.main_quit)

        threading.Thread(target=read_commands, daemon=True).start()

    def apply_and_reply(self, line, replied):
        reply = {}
        self.applying = True
        try:
            self.apply(json.loads(line))
        except (IndexError, KeyError, TypeError, ValueError) as e:
            reply["error"] = str(e)
        finally:
            self.applying = False

        def respond():
            reply.update(
                children=len(self.get_children()),
                playground=[self.describe(child) for child in self.get_children()],
                sensitive=self.get_sensitive(),
                active=self.owner.is_active(),
                secondaryOpen=self.secondary is not None,
                presses=dict(self.presses),
            )
            try:
                print(json.dumps(reply), flush=True)
            except BrokenPipeError:
                Gtk.main_quit()
            finally:
                replied.set()
            return GLib.SOURCE_REMOVE

        # Let normal GTK/ATK events run before reporting the resulting state.
        GLib.idle_add(respond, priority=GLib.PRIORITY_LOW)
        return GLib.SOURCE_REMOVE

    def describe(self, widget):
        if widget is self.notebook:
            return {"kind": "notebook", "page": widget.get_current_page()}
        if widget is self.listbox:
            row = widget.get_selected_row()
            return {"kind": "listbox", "row": row.get_index() if row is not None else None}
        data = {
            "kind": widget.play_kind,
            "name": widget.play_name,
            "visible": widget.get_visible(),
            "sensitive": widget.get_sensitive(),
        }
        if widget.play_kind == "box":
            data["children"] = [self.describe(child) for child in widget.get_children()]
        if widget.play_kind == "check":
            data["checked"] = widget.get_active()
        return data

    def record_press(self, widget, name=None):
        # Setting a check state directly can also emit GtkButton::clicked.
        if not self.applying:
            self.presses[widget.play_name if name is None else name] += 1

    def new_widget(self, kind, name):
        if kind == "button":
            widget = Gtk.Button()
        elif kind == "check":
            widget = Gtk.CheckButton()
        elif kind == "label":
            widget = Gtk.Label()
        elif kind == "entry":
            widget = Gtk.Entry()
        elif kind == "box":
            widget = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
        else:
            raise ValueError(f"unknown widget kind {kind!r}")
        widget.play_kind = kind
        self.rename(widget, name)
        if kind in ("button", "check"):
            widget.connect("clicked", self.record_press)
        return widget

    @staticmethod
    def rename(widget, name):
        if not isinstance(name, str):
            raise ValueError("name must be a string")
        kind = getattr(widget, "play_kind", None)
        if kind in ("button", "check"):
            widget.set_label(name)
        elif kind == "label":
            widget.set_text(name)
        elif kind in ("entry", "box"):
            widget.get_accessible().set_name(name)
        else:
            raise ValueError("this child cannot be renamed")
        widget.play_name = name

    @staticmethod
    def insert(box, widget, index, method="pack"):
        if method == "pack":
            box.pack_start(widget, False, False, 0)
        elif method == "container":
            box.add(widget)
        else:
            raise ValueError("add method must be pack or container")
        if index != len(box.get_children()) - 1:
            box.reorder_child(widget, index)

    @staticmethod
    def index(value, length):
        if type(value) is not int or not 0 <= value < length:
            raise IndexError(f"index {value!r} is outside [0, {length})")
        return value

    @staticmethod
    def boolean(value):
        if type(value) is not bool:
            raise ValueError("expected a boolean")
        return value

    def child(self, box, index):
        children = box.get_children()
        return children[self.index(index, len(children))]

    def container(self, index):
        if index is None:
            return self
        widget = self.child(self, index)
        if getattr(widget, "play_kind", None) != "box":
            raise ValueError("container index must name a nested box")
        return widget

    def open_window(self):
        if self.secondary is not None:
            raise ValueError("the second window is already open")
        self.secondary = Gtk.Window(title=SECONDARY_TITLE, default_width=280, default_height=160)
        self.secondary.add(self.new_widget("button", "Second window button"))
        self.secondary.connect("destroy", self.close_window)
        self.secondary.show_all()

    def close_window(self, _window):
        self.secondary = None

    def apply(self, command):
        if not isinstance(command, dict):
            raise ValueError("expected a JSON object")
        op = command["op"]
        if op == "status":
            return
        if op == "open_window":
            self.open_window()
            return
        if op == "close_window":
            if self.secondary is None:
                raise ValueError("the second window is not open")
            self.secondary.destroy()
            return
        if op == "page":
            self.notebook.set_current_page(self.index(command["index"], self.notebook.get_n_pages()))
            return
        if op == "select":
            if self.listbox is None:
                raise ValueError("the playground has no list box")
            row = self.listbox.get_row_at_index(self.index(command["index"], len(self.listbox.get_children())))
            self.listbox.select_row(row)
            return
        if op == "burst_add":
            if self.burst:
                raise ValueError("the burst is already present")
            for i in range(200):
                widget = self.new_widget("label", f"Burst label {i:03d}")
                self.pack_start(widget, False, False, 0)
                widget.show()
                self.burst.append(widget)
            return
        if op == "burst_remove":
            if not self.burst:
                raise ValueError("there is no burst to remove")
            for widget in self.burst:
                if widget.get_parent() is not None:
                    widget.destroy()
            self.burst.clear()
            return

        box = self.container(command.get("box"))
        if op == "container_sensitive":
            box.set_sensitive(self.boolean(command["enabled"]))
            return
        if op in ("add", "add_box"):
            index = self.index(command["index"], len(box.get_children()) + 1)
            method = command.get("method", "pack")
            if method not in ("pack", "container"):
                raise ValueError("add method must be pack or container")
            if op == "add":
                if command["kind"] not in ("button", "check", "label", "entry"):
                    raise ValueError("add needs a button, check, label or entry")
                widget = self.new_widget(command["kind"], command["name"])
            else:
                if box is not self:
                    raise ValueError("nested boxes belong directly to the playground")
                name = command["name"]
                widget = self.new_widget("box", name)
                for kind in ("button", "check", "label"):
                    self.insert(widget, self.new_widget(kind, f"{name} {kind}"), len(widget.get_children()))
            self.insert(box, widget, index, method)
            widget.show_all()
            return

        if op not in ("remove", "rename", "clear", "relabel_burst", "check", "sensitive", "visible", "reorder", "move", "text"):
            raise ValueError(f"unknown command {op!r}")
        widget = self.child(box, command["index"])
        if widget in (self.notebook, self.listbox):
            raise ValueError("use page or select on the notebook or list box")
        if op == "remove":
            widget.destroy()
        elif op == "rename":
            self.rename(widget, command["name"])
        elif op == "clear":
            self.rename(widget, "")
        elif op == "relabel_burst":
            name = command["name"]
            if not isinstance(name, str):
                raise ValueError("name must be a string")
            for i in range(300):
                self.rename(widget, f"{name} {i:03d}")
        elif op == "check":
            if widget.play_kind != "check":
                raise ValueError("check needs a checkbox")
            widget.set_active(self.boolean(command["checked"]))
        elif op == "sensitive":
            widget.set_sensitive(self.boolean(command["enabled"]))
        elif op == "visible":
            widget.set_visible(self.boolean(command["visible"]))
        elif op == "reorder":
            box.reorder_child(widget, self.index(command["to"], len(box.get_children())))
        elif op == "move":
            dest = self.container(command["to_box"])
            if dest is box or widget.play_kind == "box":
                raise ValueError("move needs two different boxes and a non-box child")
            index = self.index(command["to_index"], len(dest.get_children()) + 1)
            box.remove(widget)
            self.insert(dest, widget, index)
        elif op == "text":
            if widget.play_kind != "entry" or not isinstance(command["text"], str):
                raise ValueError("text needs an entry and a string")
            widget.set_text(command["text"])


class Fixture(Gtk.Window):
    def __init__(self):
        super().__init__(title=ARGS.title)
        self.set_default_size(420, 470)
        self.reset_presses = 0
        self.signal_resets = 0
        self.last_written = None

        grid = Gtk.Grid(column_spacing=16, row_spacing=4, margin=16)
        self.add(grid)

        self.boxes = []
        for i in range(20):
            box = Gtk.CheckButton(label=f"Item {i + 1}")
            grid.attach(box, i % 2, i // 2, 1, 1)
            self.boxes.append(box)

        self.notes = Gtk.Entry()
        self.notes.get_accessible().set_name("Notes")
        grid.attach(self.notes, 0, 10, 2, 1)

        self.password = Gtk.Entry(visibility=False)
        self.password.set_text("hunter2")
        self.password.get_accessible().set_name("Password")
        grid.attach(self.password, 0, 11, 2, 1)

        reset = Gtk.Button(label="Reset")
        reset.connect("clicked", self.on_reset)
        grid.attach(reset, 0, 12, 1, 1)

        self.large = []
        if ARGS.large > 0:
            scroller = Gtk.ScrolledWindow(hexpand=True, vexpand=True)
            scroller.set_min_content_height(200)
            column = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
            for i in range(1, ARGS.large + 1):
                box = Gtk.CheckButton()
                box.get_accessible().set_name(f"Large row {i:04d}")
                column.pack_start(box, False, False, 0)
                self.large.append(box)
            scroller.add(column)
            grid.attach(scroller, 0, 13, 2, 1)

        if ARGS.commands:
            self.playground = Playground(self)
            for i, box in enumerate(self.boxes, 1):
                box.connect("clicked", self.playground.record_press, f"Item {i}")
            for i, box in enumerate(self.large, 1):
                box.connect("clicked", self.playground.record_press, f"Large row {i:04d}")
            reset.connect("clicked", self.playground.record_press, "Reset")
            scroller = Gtk.ScrolledWindow(hexpand=True, vexpand=True)
            scroller.set_min_content_height(200)
            scroller.add(self.playground)
            grid.attach(scroller, 0, 14, 2, 1)

        if ARGS.parity:
            self.add_parity(grid)

        if ARGS.sigusr1_reset:
            try:
                from gi.repository import GLibUnix
            except ImportError:
                GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR1, self.on_signal_reset)
            else:
                GLibUnix.signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR1, self.on_signal_reset)

        self.connect("destroy", Gtk.main_quit)
        GLib.timeout_add(50, self.write_state)
        self.write_state()

    def add_parity(self, grid):
        self.input_events = []
        self.menu_action = ""
        grid.attach(self.parity_menubar(), 0, -1, 2, 1)

        self.multiline = Gtk.TextView()
        self.multiline.get_accessible().set_name("Multiline Notes")
        self.multiline.get_buffer().set_text("First café 😀 line\nSecond 한국어 line")
        text_scroll = Gtk.ScrolledWindow(min_content_height=70)
        text_scroll.add(self.multiline)
        grid.attach(text_scroll, 0, 15, 2, 1)

        self.combo = Gtk.ComboBoxText()
        self.combo.get_accessible().set_name("Parity Combo")
        for item in ("Alpha", "Beta", "Gamma"):
            self.combo.append_text(item)
        self.combo.set_active(0)
        grid.attach(self.combo, 0, 16, 1, 1)

        self.slider = Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 0, 10, 1)
        self.slider.set_round_digits(0)
        self.slider.get_accessible().set_name("Parity Slider")
        grid.attach(self.slider, 0, 20, 1, 1)

        progress = Gtk.ProgressBar(fraction=0.7)
        progress.get_accessible().set_name("Parity Progress")
        grid.attach(progress, 1, 20, 1, 1)

        dialog_button = Gtk.Button(label="Open Fixture Dialog")
        dialog_button.connect("clicked", self.open_parity_dialog)
        grid.attach(dialog_button, 1, 16, 1, 1)

        scroller = Gtk.ScrolledWindow(min_content_height=65)
        self.parity_scroll = scroller
        scroller.get_accessible().set_name("Parity Scroll")
        rows = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        for i in range(1, 21):
            rows.pack_start(Gtk.Label(label=f"Scroll row {i}"), False, False, 0)
        scroller.add(rows)
        grid.attach(scroller, 0, 17, 2, 1)

        area = Gtk.DrawingArea(height_request=90)
        area.get_accessible().set_name("Input Surface")
        area.add_events(
            Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.BUTTON_RELEASE_MASK
            | Gdk.EventMask.BUTTON_MOTION_MASK | Gdk.EventMask.SCROLL_MASK
            | Gdk.EventMask.SMOOTH_SCROLL_MASK
        )
        area.connect("draw", self.draw_input_surface)
        area.connect("button-press-event", self.input_button)
        area.connect("button-release-event", self.input_button)
        area.connect("motion-notify-event", self.input_motion)
        area.connect("scroll-event", self.input_scroll)
        grid.attach(area, 0, 18, 2, 1)

        self.input_log = Gtk.Label(label="No input yet", xalign=0, ellipsize=Pango.EllipsizeMode.END)
        self.input_log.get_accessible().set_name("Input Log")
        grid.attach(self.input_log, 0, 19, 2, 1)

        self.context_menu = Gtk.Menu()
        self.context_menu.append(self.parity_item("Context Action"))
        self.context_menu.append(self.parity_item("Context Disabled", enabled=False))
        self.context_menu.attach_to_widget(area, None)
        self.context_menu.show_all()

    def parity_item(self, label, enabled=True, check=False):
        cls = Gtk.CheckMenuItem if check else Gtk.MenuItem
        item = cls(label=label)
        item.set_sensitive(enabled)
        item.connect("activate", self.record_menu, label)
        return item

    def record_menu(self, _item, label):
        self.menu_action = label

    def parity_menubar(self):
        bar = Gtk.MenuBar()
        file_item = Gtk.MenuItem(label="File")
        file_menu = Gtk.Menu()
        action = self.parity_item("Menu Action")
        file_menu.append(action)
        self.parity_accels = Gtk.AccelGroup()
        self.add_accel_group(self.parity_accels)
        action.add_accelerator(
            "activate", self.parity_accels, Gdk.KEY_F8,
            Gdk.ModifierType(0), Gtk.AccelFlags.VISIBLE,
        )
        more = Gtk.MenuItem(label="More")
        submenu = Gtk.Menu()
        submenu.append(self.parity_item("Nested Action"))
        more.set_submenu(submenu)
        file_menu.append(more)
        file_menu.append(self.parity_item("Menu Checked", check=True))
        file_menu.append(self.parity_item("Menu Disabled", enabled=False))
        file_item.set_submenu(file_menu)
        bar.append(file_item)
        return bar

    def open_parity_dialog(self, _button):
        dialog = Gtk.Dialog(title="AX Fixture Dialog", transient_for=self, modal=True)
        dialog.add_button("Close Dialog", Gtk.ResponseType.CLOSE)
        dialog.get_content_area().add(Gtk.Label(label="Fixture dialog contents", margin=16))
        dialog.connect("response", lambda widget, _response: widget.destroy())
        dialog.show_all()

    def draw_input_surface(self, _area, cr):
        cr.set_source_rgb(0.16, 0.21, 0.28)
        cr.paint()
        return False

    def record_input(self, kind, event, **data):
        mask = (Gdk.ModifierType.SHIFT_MASK | Gdk.ModifierType.CONTROL_MASK
                | Gdk.ModifierType.MOD1_MASK | Gdk.ModifierType.SUPER_MASK
                | Gdk.ModifierType.META_MASK)
        self.input_events.append(dict(kind=kind, x=round(event.x), y=round(event.y),
                                      modifiers=int(event.state & mask), **data))
        del self.input_events[:-128]
        self.input_log.set_text(json.dumps(self.input_events, ensure_ascii=False))

    def input_button(self, _area, event):
        count = {
            Gdk.EventType.BUTTON_PRESS: 1,
            Gdk.EventType.DOUBLE_BUTTON_PRESS: 2,
            Gdk.EventType.TRIPLE_BUTTON_PRESS: 3,
        }.get(event.type, 0)
        self.record_input("press" if count else "release", event,
                          button=event.button, count=count)
        if count == 1 and event.button == 3:
            self.context_menu.popup_at_pointer(event)
        return True

    def input_motion(self, _area, event):
        self.record_input("drag", event)
        return True

    def input_scroll(self, _area, event):
        smooth, dx, dy = event.get_scroll_deltas()
        self.record_input("scroll", event, direction=event.direction.value_nick,
                          dx=dx if smooth else 0, dy=dy if smooth else 0)
        return True

    def on_reset(self, _button):
        self.reset_presses += 1
        for box in self.boxes + self.large:
            box.set_active(False)

    def on_signal_reset(self):
        self.signal_resets += 1
        for box in self.boxes + self.large:
            box.set_active(False)
        return GLib.SOURCE_CONTINUE

    def write_state(self):
        if STATE_PATH:
            state = {
                "checked": [i + 1 for i, b in enumerate(self.boxes) if b.get_active()],
                "notes": self.notes.get_text(),
                "passwordLength": len(self.password.get_text()),
                "resetPresses": self.reset_presses,
            }
            if ARGS.large > 0:
                state["largeChecked"] = [i + 1 for i, b in enumerate(self.large) if b.get_active()]
            if ARGS.sigusr1_reset:
                state["resetSeq"] = self.signal_resets
            if ARGS.parity:
                buffer = self.multiline.get_buffer()
                state.update(multiline=buffer.get_text(*buffer.get_bounds(), True),
                             combo=self.combo.get_active_text(), inputEvents=self.input_events,
                             comboPopup=self.combo.get_property("popup-shown"),
                             slider=self.slider.get_value(), menuAction=self.menu_action,
                             scrollOffset=self.parity_scroll.get_vadjustment().get_value())
            text = json.dumps(state, sort_keys=True)
            if text != self.last_written:
                self.last_written = text
                with open(STATE_PATH + ".tmp", "w", encoding="utf-8") as f:
                    f.write(text)
                os.replace(STATE_PATH + ".tmp", STATE_PATH)
        return True


if __name__ == "__main__":
    win = Fixture()
    win.show_all()
    if ARGS.commands:
        win.playground.start_commands()
    Gtk.main()
