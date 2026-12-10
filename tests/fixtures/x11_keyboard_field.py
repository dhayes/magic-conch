"""GTK recipient for x11_keyboard_text_on_virtual_display on its private X server."""
import ctypes
import os
import subprocess
import sys

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import GdkX11, GLib, Gtk

layout, variant, mode = sys.argv[1:]
if os.environ.get("DESKTOP_MCP_XVFB_DISPLAY") != os.environ["DISPLAY"] or os.environ.get("DESKTOP_MCP_XVFB_LAYOUT_TEST") != "1":
    raise RuntimeError("A dedicated keyboard-test X server is required")
subprocess.run(["setxkbmap", "-layout", layout, "-variant", variant], check=True)
if mode == "repeat":
    subprocess.run(["xset", "r", "rate", "40", "30"], check=True)
x11 = ctypes.CDLL("libX11.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
display = x11.XOpenDisplay(None)
if not display:
    raise RuntimeError("Cannot open the private X server")
for function in (x11.XkbChangeEnabledControls, x11.XkbLockModifiers):
    function.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_uint, ctypes.c_uint]
# XkbUseCoreKbd, with the public RepeatKeys, SlowKeys and BounceKeys masks.
controls = {"slow": 2, "bounce": 4}.get(mode, 1)
if not x11.XkbChangeEnabledControls(display, 256, 7, controls):
    raise RuntimeError("Cannot set test keyboard filters")
if not x11.XkbLockModifiers(display, 256, 2, 2 if mode == "caps" else 0):
    raise RuntimeError("Cannot set test Caps Lock")
x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
x11.XSync(display, 0)

window = Gtk.Window()
entry = Gtk.Entry()
window.add(entry)
window.show_all()
entry.grab_focus()
def ready():
    window.get_display().sync()
    print(window.get_window().get_xid(), flush=True)
    return GLib.SOURCE_REMOVE

GLib.idle_add(ready)

def report():
    print(entry.get_text(), flush=True)
    Gtk.main_quit()
    return GLib.SOURCE_REMOVE

def finish(_stream, _condition):
    # XTEST acknowledgements precede this command. Drain higher-priority
    # GDK events before reporting the text actually committed by the widget.
    sys.stdin.readline()
    window.get_display().sync()
    GLib.idle_add(report)
    return GLib.SOURCE_REMOVE

GLib.io_add_watch(sys.stdin, GLib.IO_IN, finish)
Gtk.main()
