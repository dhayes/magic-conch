#!/usr/bin/python3
"""List X11 monitors or capture one monitor as a PNG on stdout."""

import argparse
import json
import os
import struct
import sys


def initialize_display():
    if os.environ.get("XDG_SESSION_TYPE", "").lower() == "wayland":
        raise RuntimeError("Run in an X11 login. For Wayland, use --capture-wayland.")

    # Work in native pixels regardless of the desktop's GTK scaling setting.
    os.environ["GDK_BACKEND"] = "x11"
    os.environ["GDK_SCALE"] = "1"
    try:
        import gi

        gi.require_version("Gdk", "3.0")
        gi.require_version("GdkX11", "3.0")
        from gi.repository import Gdk
    except (ImportError, ValueError) as error:
        raise RuntimeError("Install python3-gi and gir1.2-gtk-3.0.") from error

    initialized, _ = Gdk.init_check([])
    display = Gdk.Display.get_default()
    if not initialized or display is None:
        raise RuntimeError("Cannot open the X11 display. Run from your graphical login.")
    return Gdk, display


def monitor_layout(display):
    from gi.repository import GdkX11

    # GDK updates its monitor cache while processing X11 events.
    display.sync()
    for _ in range(1024):
        if not display.has_pending():
            break
        display.get_event()
    else:
        raise RuntimeError("The X11 event queue did not settle.")

    monitors = []
    for index in range(display.get_n_monitors()):
        monitor = display.get_monitor(index)
        if monitor is None:
            raise RuntimeError("The display layout changed. Select the display again.")
        area = monitor.get_geometry()
        monitors.append({
            "geometry": [area.x, area.y, area.width, area.height],
            "output": GdkX11.X11Monitor.get_output(monitor),
            "manufacturer": monitor.get_manufacturer(),
            "model": monitor.get_model(),
            "physical_size": [monitor.get_width_mm(), monitor.get_height_mm()],
        })
    if not monitors:
        raise RuntimeError("X11 reported no monitors.")
    return monitors


def overlaps(first, second):
    x, y, width, height = first
    other_x, other_y, other_width, other_height = second
    return (
        x < other_x + other_width
        and other_x < x + width
        and y < other_y + other_height
        and other_y < y + height
    )


def verify_geometry(layout, geometry):
    intersecting = [
        monitor["geometry"] for monitor in layout if overlaps(monitor["geometry"], geometry)
    ]
    if intersecting != [geometry]:
        raise RuntimeError("The selected monitor could not be uniquely matched to X11.")


def capture_root(display, geometry):
    x, y, width, height = geometry
    root = display.get_default_screen().get_root_window()
    if (
        width <= 0
        or height <= 0
        or x < 0
        or y < 0
        or width * height > 32 * 1024 * 1024
        or x + width > root.get_width()
        or y + height > root.get_height()
    ):
        raise RuntimeError("The monitor is too large or falls outside the X11 root window.")
    return root


def capture_geometry(gdk, display, geometry):
    root = capture_root(display, geometry)
    image = gdk.pixbuf_get_from_window(root, *geometry)
    if image is None:
        raise RuntimeError("Could not read the selected monitor.")
    return image


def verify_layout(layout, expected_layout, geometry):
    if layout != expected_layout:
        raise RuntimeError("The X11 display layout changed. Start sharing again.")
    verify_geometry(layout, geometry)


def encode_capture(image):
    # Leave room for PNG chunks and DEFLATE overhead below the MCP image limit.
    # Larger frames keep the original compression so an eligible capture cannot
    # become too large to deliver just because the speed setting changed.
    row_bytes = image.get_width() * image.get_n_channels() + 1
    if row_bytes * image.get_height() <= 11 * 1024 * 1024:
        return image.save_to_bufferv("png", ["compression"], ["3"])
    return image.save_to_bufferv("png", [], [])


def capture_png(gdk, display, geometry, layout, expected_layout):
    verify_layout(layout, expected_layout, geometry)
    trace = os.environ.get("LINUX_DESKTOP_MCP_TRACE") == "1"
    if trace:
        print("desktop-mcp trace begin X11 pixel readback", file=sys.stderr, flush=True)
    try:
        image = capture_geometry(gdk, display, geometry)
    finally:
        if trace:
            print("desktop-mcp trace end X11 pixel readback", file=sys.stderr, flush=True)
    if monitor_layout(display) != layout:
        raise RuntimeError("The X11 display layout changed during capture.")
    success, png = encode_capture(image)
    if not success:
        raise RuntimeError("Could not encode the captured image.")
    return png


def write_response(status, payload):
    output = sys.stdout.buffer
    output.write(struct.pack(">BI", status, len(payload)))
    output.write(payload)
    output.flush()


def serve(gdk, display, geometry, layout, expected_layout):
    verify_layout(layout, expected_layout, geometry)
    capture_root(display, geometry)
    write_response(0, json.dumps(layout).encode())

    while request := sys.stdin.buffer.read(1):
        if request not in (b"\x01", b"\x02"):
            raise RuntimeError("Invalid X11 capture request.")
        try:
            current = monitor_layout(display)
            if request == b"\x01":
                data = capture_png(gdk, display, geometry, current, layout)
            else:
                verify_layout(current, layout, geometry)
                capture_root(display, geometry)
                data = b""
        except Exception as error:
            write_response(1, str(error).encode())
        else:
            write_response(0, data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--list-monitors", action="store_true")
    mode.add_argument("--monitor", type=int, help="zero-based monitor index")
    mode.add_argument("--probe", nargs=4, type=int, metavar=("X", "Y", "WIDTH", "HEIGHT"),
                      help=argparse.SUPPRESS)
    mode.add_argument("--capture", nargs=4, type=int, metavar=("X", "Y", "WIDTH", "HEIGHT"),
                      help=argparse.SUPPRESS)
    mode.add_argument("--serve", nargs=4, type=int, metavar=("X", "Y", "WIDTH", "HEIGHT"),
                      help=argparse.SUPPRESS)
    parser.add_argument("--expected-layout", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.monitor is not None and args.monitor < 0:
        parser.error("--monitor must be zero or greater")
    if args.serve is None and (args.capture is None) != (args.expected_layout is None):
        parser.error("--capture and --expected-layout must be used together")
    if (args.monitor is not None or args.capture is not None) and sys.stdout.isatty():
        parser.error("redirect stdout to a PNG file")

    try:
        gdk, display = initialize_display()
        layout = monitor_layout(display)
        expected_layout = layout if args.expected_layout is None else json.loads(args.expected_layout)
        if args.serve is not None:
            serve(gdk, display, args.serve, layout, expected_layout)
            return 0

        if args.list_monitors:
            for index, monitor in enumerate(layout):
                x, y, width, height = monitor["geometry"]
                print(f"{index}: {width}x{height} at ({x}, {y})")
            return 0

        if args.probe is not None:
            verify_geometry(layout, args.probe)
            capture_root(display, args.probe)
            print(json.dumps(layout))
            return 0

        if args.capture is not None:
            geometry = args.capture
        else:
            if args.monitor >= len(layout):
                raise RuntimeError("That monitor is unavailable. Run --list-monitors again.")
            geometry = layout[args.monitor]["geometry"]
        sys.stdout.buffer.write(capture_png(gdk, display, geometry, layout, expected_layout))
        sys.stdout.buffer.flush()
    except Exception as error:
        if args.serve is not None:
            write_response(1, str(error).encode())
        else:
            print(f"capture-x11: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
