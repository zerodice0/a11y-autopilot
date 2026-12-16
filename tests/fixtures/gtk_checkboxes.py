#!/usr/bin/env python3
"""GTK3 test app for the live verification (see scripts/verify_live.py).

One window with 20 check buttons ("Item 1" ... "Item 20"), an entry labelled
"Notes", a password entry labelled "Password" and a "Reset" button.

The app writes its own state as JSON to the path given as first argument, so the
verification can compare what accessibility reported with what the app really
holds.

Needs python-gobject with GTK 3 (run it with the system python3).
"""

import json
import sys

import gi

gi.require_version("Gtk", "3.0")
from gi.repository import GLib, Gtk  # noqa: E402

STATE_PATH = sys.argv[1] if len(sys.argv) > 1 else None


class Fixture(Gtk.Window):
    def __init__(self):
        super().__init__(title="AX Checkbox Fixture")
        self.set_default_size(420, 470)
        self.reset_presses = 0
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

        self.connect("destroy", Gtk.main_quit)
        GLib.timeout_add(50, self.write_state)
        self.write_state()

    def on_reset(self, _button):
        self.reset_presses += 1
        for box in self.boxes:
            box.set_active(False)

    def write_state(self):
        if STATE_PATH:
            state = {
                "checked": [i + 1 for i, b in enumerate(self.boxes) if b.get_active()],
                "notes": self.notes.get_text(),
                "passwordLength": len(self.password.get_text()),
                "resetPresses": self.reset_presses,
            }
            text = json.dumps(state, sort_keys=True)
            if text != self.last_written:
                self.last_written = text
                with open(STATE_PATH + ".tmp", "w", encoding="utf-8") as f:
                    f.write(text)
                import os

                os.replace(STATE_PATH + ".tmp", STATE_PATH)
        return True


if __name__ == "__main__":
    win = Fixture()
    win.show_all()
    Gtk.main()
