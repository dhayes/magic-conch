#!/usr/bin/env python3
"""Exercise the installed desktop entry and stdio adapter on a private X11 session."""
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request


def wait_until(predicate, reason, timeout=15):
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() >= deadline:
            raise RuntimeError(reason)
        time.sleep(0.1)


def installed_status():
    with subprocess.Popen(
        ["/usr/bin/linux-desktop-mcp", "--desktop-mcp"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
    ) as client:
        def send(message):
            client.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
            client.stdin.flush()

        try:
            send({"id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "package-smoke", "version": "1"},
            }})
            assert "result" in json.loads(client.stdout.readline())
            send({"method": "notifications/initialized"})
            send({"id": 2, "method": "tools/call", "params": {"name": "desktop_status", "arguments": {}}})
            reply = json.loads(client.stdout.readline())
            result = reply["result"]
            assert reply["id"] == 2 and not result.get("isError"), reply
            status = result["structuredContent"]
            assert status["status"] == "disconnected" and status["capture_available"] is False, status
            # This field comes from the panel. An adapter-only fallback must fail this test.
            assert "control_state" in status, status
            client.stdin.close()
            assert client.wait(timeout=5) == 0
        finally:
            if client.poll() is None:
                client.kill()


def window_visible():
    return "Linux Desktop MCP" in subprocess.check_output(["wmctrl", "-l"], text=True)


def verify_runtime():
    """Start the installed private service through the app's supervisor."""
    runtime = "/usr/lib/linux-desktop-mcp/ollama/bin/ollama"
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    with tempfile.TemporaryDirectory() as data:
        env = dict(os.environ, HOME=data, OLLAMA_MODELS=f"{data}/models",
                   OLLAMA_NO_CLOUD="1", OLLAMA_HOST=f"127.0.0.1:{port}")
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with subprocess.Popen(
            ["/usr/bin/linux-desktop-mcp", "--supervise-ollama", runtime],
            env=env, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
        ) as service:
            def available():
                assert service.poll() is None, "private runtime exited during startup"
                try:
                    with opener.open(f"http://127.0.0.1:{port}/api/tags", timeout=1) as response:
                        return json.load(response).get("models") == []
                except OSError:
                    return False

            try:
                wait_until(available, "installed runtime HTTP endpoint did not start", timeout=30)
            finally:
                service.stdin.close()
                try:
                    assert service.wait(timeout=10) == 0
                except subprocess.TimeoutExpired:
                    service.kill()
                    service.wait(timeout=5)
                    raise


def verify_panel():
    socket = Path(os.environ["XDG_RUNTIME_DIR"], "linux-desktop-mcp", "desktop.sock")
    upgrade_signal = os.environ.get("PACKAGING_UPGRADE_SIGNAL")
    desktop_file = "/usr/share/applications/io.github.dhayes.LinuxDesktopMcp.desktop"
    for launch in range(2):
        subprocess.run(["gio", "launch", desktop_file], check=True)
        wait_until(lambda: socket.is_socket() and window_visible(), "installed panel did not open")
        installed_status()
        if launch == 0 and upgrade_signal:
            signal = Path(upgrade_signal)
            signal.with_suffix(".ready").touch()
            wait_until(signal.exists, "upgrade did not finish", timeout=90)
            assert window_visible()
            installed_status()
        subprocess.run(["wmctrl", "-c", "Linux Desktop MCP"], check=True)
        wait_until(lambda: not socket.exists() and not window_visible(), "installed panel did not close")


if __name__ == "__main__":
    if sys.argv[1:] == ["--ollama"]:
        verify_runtime()
    else:
        verify_panel()
