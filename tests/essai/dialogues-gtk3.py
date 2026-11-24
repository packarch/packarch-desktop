# SPDX-License-Identifier: MIT OR Apache-2.0
# Fenêtres du scénario dialogues-gtk3: un dialogue modal GTK 3 (annoncé par
# gtk_shell1) et une fenêtre qui ne reçoit son parent qu'une fois affichée.
import gi

gi.require_version("Gtk", "3.0")
from gi.repository import GLib, Gtk  # noqa: E402

tardif = Gtk.Window(title="tardif")
tardif.set_default_size(260, 120)
tardif.show_all()
parent = Gtk.Window(title="parent3")
parent.set_default_size(500, 300)
dialogue = Gtk.Window(title="dialogue3", transient_for=parent, modal=True)
dialogue.set_default_size(260, 120)
GLib.timeout_add(600, lambda: parent.show_all())
GLib.timeout_add(1200, lambda: tardif.set_transient_for(parent))
GLib.timeout_add(1800, lambda: dialogue.show_all())
Gtk.main()
