#!/usr/bin/env python3
"""Check the source-built panel's window icon on a private X11 display and bus."""

import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time


def wait_for_window(panel):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        assert panel.poll() is None, "the panel exited before opening a window"
        windows = subprocess.check_output(["xwininfo", "-root", "-tree"], text=True)
        xid = re.search(r'^\s+(0x[0-9a-f]+) "Linux Desktop MCP":', windows, re.M)
        if xid:
            window = subprocess.check_output(["xwininfo", "-id", xid[1]], text=True)
            if "Map State: IsViewable" in window:
                return xid[1]
        time.sleep(0.1)
    raise AssertionError("the panel window did not appear")


def check_icon(xid, theme):
    prop = subprocess.check_output([
        "xprop", "-notype", "-f", "_NET_WM_ICON", "32c", "-id", xid, "_NET_WM_ICON",
    ], text=True).strip()
    prefix = "_NET_WM_ICON = "
    assert prop.startswith(prefix), f"{theme}: {prop}"
    values = [int(value) for value in prop[len(prefix):].split(",")]
    sizes = []
    offset = 0
    while offset < len(values):
        width, height = values[offset:offset + 2]
        offset += 2
        size = width * height
        pixels = values[offset:offset + size]
        assert width == height > 0 and len(pixels) == size, (width, height)
        def alpha(x, y):
            return pixels[y * width + x] >> 24

        assert all(
            alpha(x, y) == 0
            for x, y in ((width // 2, 0), (0, height // 2),
                         (width - 1, height // 2), (width // 2, height - 1))
        ), f"{theme}: window icon has no transparent margin"
        top = next(y for y in range(height) if alpha(width // 2, y))
        left = next(x for x in range(width) if alpha(x, height // 2))
        assert alpha(left, top) < 0xFF, f"{theme}: square window icon corner"
        assert pixels[height // 2 * width + width // 2] == 0xFFEDF2FF, f"{theme}: window icon background"
        assert {0xFFEDF2FF, 0xFF242424, 0xFF063DF5}.issubset(pixels), f"{theme}: unexpected artwork"
        sizes.append(f"{width}×{height}")
        offset += size
    print(f"{theme}: rounded window icon with a transparent margin at {', '.join(sizes)}")


def verify_panel(binary, theme):
    with tempfile.TemporaryDirectory(prefix="desktop-mcp-icon-") as temporary:
        root = Path(temporary)
        dirs = {key: root / name for key, name in {
            "XDG_RUNTIME_DIR": "run", "XDG_CONFIG_HOME": "config",
            "XDG_DATA_HOME": "data", "XDG_DATA_DIRS": "system-data",
            "XDG_CACHE_HOME": "cache",
        }.items()}
        for directory in dirs.values():
            directory.mkdir(mode=0o700)
        # Keep SVG type detection available while excluding system icon files.
        (dirs["XDG_DATA_DIRS"] / "mime").symlink_to("/usr/share/mime", target_is_directory=True)
        env = dict(os.environ, **dirs, GDK_BACKEND="x11", GTK_A11Y="none",
                   GSETTINGS_BACKEND="memory", GSK_RENDERER="cairo", GTK_THEME=theme,
                   GTK_USE_PORTAL="0", XDG_CURRENT_DESKTOP="Fixture", XDG_SESSION_TYPE="x11")
        with subprocess.Popen([binary, "--desktop-ui"], env=env) as panel:
            try:
                check_icon(wait_for_window(panel), theme)
            finally:
                if panel.poll() is None:
                    panel.terminate()
                    try:
                        panel.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        panel.kill()
                        raise


if __name__ == "__main__":
    display = os.environ.get("DISPLAY")
    if not display or display != os.environ.get("DESKTOP_MCP_XVFB_DISPLAY"):
        raise SystemExit("Run this check on a private Xvfb display with DESKTOP_MCP_XVFB_DISPLAY set.")
    for theme in ("Adwaita", "Adwaita:dark"):
        verify_panel(Path(sys.argv[1]).resolve(), theme)
