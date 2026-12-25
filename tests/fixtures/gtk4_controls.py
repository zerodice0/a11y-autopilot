#!/usr/bin/env python3
"""GTK4 combo, value controls and exported GMenu/GAction for isolated parity checks."""

import json
import sys
from pathlib import Path

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk

state_path = Path(sys.argv[1])
state = {"menu": 0}
app = Gtk.Application(application_id="io.github.zerodice0.ParityGtk4")


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Parity GTK4", default_width=420)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
    window.set_child(box)
    dropdown = Gtk.DropDown.new_from_strings(["Alpha", "Beta", "Gamma"])
    dropdown.update_property([Gtk.AccessibleProperty.LABEL], ["Native Dropdown"])
    box.append(dropdown)
    combo = Gtk.ComboBoxText()
    for label in ("Alpha", "Beta", "Gamma"):
        combo.append_text(label)
    combo.set_active(0)
    combo.update_property([Gtk.AccessibleProperty.LABEL], ["Classic Combo"])
    box.append(combo)
    spin = Gtk.SpinButton.new_with_range(0, 10, 1)
    spin.update_property([Gtk.AccessibleProperty.LABEL], ["Parity Spin"])
    box.append(spin)
    entry = Gtk.Entry()
    entry.update_property([Gtk.AccessibleProperty.LABEL], ["Parity Entry"])
    box.append(entry)
    password = Gtk.PasswordEntry()
    password.set_text("hunter2")
    password.update_property([Gtk.AccessibleProperty.LABEL], ["Password"])
    box.append(password)
    action = Gio.SimpleAction.new("count", None)
    action.connect("activate", lambda *_: state.update(menu=state["menu"] + 1))
    app.add_action(action)
    commands = Gio.Menu()
    commands.append("Count", "app.count")
    menu = Gio.Menu()
    menu.append_submenu("Tools", commands)
    app.set_menubar(menu)

    def record():
        state.update(dropdown=dropdown.get_selected(), combo=combo.get_active(),
                     spin=spin.get_value(), entry=entry.get_text(),
                     passwordLength=len(password.get_text()))
        stage = state_path.with_suffix(".next")
        stage.write_text(json.dumps(state))
        stage.replace(state_path)
        return GLib.SOURCE_CONTINUE

    GLib.timeout_add(40, record)
    window.present()
    if "--password-focus" in sys.argv:
        password.grab_focus()


app.connect("activate", activate)
app.run([])
