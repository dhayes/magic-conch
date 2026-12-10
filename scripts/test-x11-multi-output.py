#!/usr/bin/env python3
"""Run the semantic display-boundary test on a private two-output TigerVNC X server.

Build the desktop executable and export DESKTOP_MCP_TEST_BIN before running.
The optional command arguments replace cargo test (e.g. a built test binary).
"""
import os
from pathlib import Path
import secrets
import select
import socket
import struct
import subprocess
import sys
import tempfile


def configure_outputs(path):
    # TigerVNC creates independent RandR outputs when an RFB client sets a
    # multi-screen desktop layout. Only a mode-0600 Unix socket is enabled.
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(4)
        sock.connect(str(path))
        with sock.makefile("rb") as stream:
            def read(count):
                value = stream.read(count)
                if len(value) != count:
                    raise RuntimeError("TigerVNC closed the fixture connection")
                return value

            def read_layout():
                message, _, rectangles = struct.unpack(">BBH", read(4))
                if message != 0:
                    raise RuntimeError("Expected framebuffer update")
                for _ in range(rectangles):
                    _, _, width, height, encoding = struct.unpack(">HHHHi", read(12))
                    if encoding == -308:  # ExtendedDesktopSize pseudo-encoding
                        count = read(4)[0]
                        outputs = [struct.unpack(">IHHHHI", read(16)) for _ in range(count)]
                        return width, height, outputs
                    if encoding != 0:
                        raise RuntimeError("Unexpected framebuffer encoding")
                    read(width * height * 4)
                raise RuntimeError("TigerVNC did not supply a desktop layout")

            if read(12) != b"RFB 003.008\n":
                raise RuntimeError("Expected RFB 3.8")
            sock.sendall(b"RFB 003.008\n")
            if 1 not in read(read(1)[0]):
                raise RuntimeError("Unexpected private fixture authentication")
            sock.sendall(b"\x01")
            if read(4) != bytes(4):
                raise RuntimeError("Private fixture authentication failed")
            sock.sendall(b"\x01")
            header = read(24)
            width, height = struct.unpack(">HH", header[:4])
            read(struct.unpack(">I", header[-4:])[0])
            sock.sendall(struct.pack(">BBHi", 2, 0, 1, -308))
            sock.sendall(struct.pack(">BBHHHH", 3, 0, 0, 0, width, height))
            _, _, original = read_layout()
            first = original[0][0]
            screens = [(first, 0, 0, 800, 600, 0), (first ^ 1, 800, 0, 800, 600, 0)]
            sock.sendall(struct.pack(">BBHHBB", 251, 0, 1600, 600, 2, 0) +
                         b"".join(struct.pack(">IHHHHI", *screen) for screen in screens))
            sock.sendall(struct.pack(">BBHHHH", 3, 1, 0, 0, 800, 600))
            if read_layout() != (1600, 600, screens):
                raise RuntimeError("Two virtual outputs were not created")


def main():
    if not os.environ.get("DESKTOP_MCP_TEST_BIN"):
        raise SystemExit("Set DESKTOP_MCP_TEST_BIN to the built desktop executable.")
    command = sys.argv[1:] or [
        "cargo", "test", "--locked", "--features", "desktop",
        "semantic_inspection_respects_selected_output_over_stdio", "--", "--ignored",
    ]
    with tempfile.TemporaryDirectory(prefix="desktop-mcp-multi-output-") as directory:
        root = Path(directory)
        auth = root / "Xauthority"
        auth.touch(mode=0o600)
        cookie = secrets.token_hex(16)

        def authorize(display):
            subprocess.run(["xauth", "-f", str(auth), "source", "-"],
                           input=f"add {display} MIT-MAGIC-COOKIE-1 {cookie}\n",
                           text=True, check=True)

        authorize(":0")
        env = os.environ | {"XDG_RUNTIME_DIR":directory, "XAUTHORITY":str(auth),
                            "GSETTINGS_BACKEND":"memory", "GDK_BACKEND":"x11",
                            "DESKTOP_MCP_TEST_MULTI_OUTPUT":"1"}
        read_fd, write_fd = os.pipe()
        with os.fdopen(read_fd) as display_pipe:
            try:
                server = subprocess.Popen([
                    os.environ.get("XTIGERVNC", "Xtigervnc"), "-displayfd", str(write_fd),
                    "-nolisten", "tcp", "-noreset", "-localhost", "yes", "-rfbport", "-1",
                    "-rfbunixpath", str(root / "rfb"), "-rfbunixmode", "0600",
                    "-SecurityTypes", "None", "-geometry", "800x600", "-auth", str(auth),
                ], env=env, pass_fds=(write_fd,))
            finally:
                os.close(write_fd)
            try:
                if not select.select([display_pipe], [], [], 10)[0]:
                    raise RuntimeError("Virtual X server did not start")
                display = f":{int(display_pipe.readline())}"
                authorize(display)
                configure_outputs(root / "rfb")
                env.update(DISPLAY=display, DESKTOP_MCP_XVFB_DISPLAY=display)
                subprocess.run(["dbus-run-session", "--", *command], env=env, check=True)
            finally:
                server.terminate()
                try:
                    server.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()


if __name__ == "__main__":
    main()
