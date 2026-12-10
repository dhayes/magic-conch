"""Run the native model client against a loopback-only Ollama fixture."""

from concurrent.futures import ThreadPoolExecutor
import http.server
import json
import subprocess
import sys
import threading
import tempfile


class OllamaFixture(http.server.BaseHTTPRequestHandler):
    model = "qwen3-vl:4b-instruct"
    inventory_calls = 0
    pull_calls = 0
    preload_calls = 0

    def do_GET(self):
        assert self.path == "/api/tags"
        type(self).inventory_calls += 1
        if self.inventory_calls == 3:
            self.send_response(307)
            self.send_header("Location", "/must-not-follow")
            self.end_headers()
            return
        models = [{"model": "namespace/vision:latest"}]
        if self.inventory_calls > 1:
            models.append({"name": self.model})
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps({"models": models}).encode())

    def do_POST(self):
        request = self.rfile.read(int(self.headers["Content-Length"]))
        if self.path == "/api/chat":
            body = json.loads(request)
            name = body["model"]
            assert body == {"model": name, "messages": [], "stream": False}
            type(self).preload_calls += 1
            self.send_response(503 if name == "missing:latest" else 200)
            self.end_headers()
            self.wfile.write(json.dumps({"model": name, "done": name != "incomplete:latest"}).encode())
            return
        assert self.path == "/api/pull"
        model = self.model if self.pull_calls == 0 else "qwen3-vl:8b-instruct"
        assert json.loads(request) == {"model": model, "stream": True}
        type(self).pull_calls += 1
        self.send_response(200)
        self.send_header("Content-Type", "application/x-ndjson")
        self.end_headers()
        progress = {"status": "pulling layer", "digest": "sha256:test", "total": 100, "completed": 60}
        self.wfile.write(json.dumps(progress).encode() + b"\n")
        self.wfile.flush()
        if self.pull_calls == 1:
            self.wfile.write(b'{"status":"success"}\n')
        else:
            # The second response only ends when the test client disconnects.
            self.connection.settimeout(5)
            try:
                self.connection.recv(1)
            except TimeoutError:
                pass


with http.server.ThreadingHTTPServer(("127.0.0.1", 0), OllamaFixture) as server:
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        subprocess.run([sys.argv[1], str(server.server_port)], check=True, timeout=10)
        assert OllamaFixture.inventory_calls == 5
        assert OllamaFixture.pull_calls == 2
        assert OllamaFixture.preload_calls == 3
    finally:
        server.shutdown()
        thread.join()


class ContendedStore(http.server.BaseHTTPRequestHandler):
    condition = threading.Condition()
    reads = 0
    pulls = 0
    installed = False

    def do_GET(self):
        assert self.path == "/api/tags"
        with self.condition:
            type(self).reads += 1
            initial = self.reads <= 2
            # Both panels must actually observe a missing model before either
            # enters its setup lock. Later inventory reads see completed pulls.
            self.condition.notify_all()
            if initial:
                assert self.condition.wait_for(lambda: self.reads >= 2, timeout=5)
            visible = self.installed and not initial
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps({"models": [{"name": "race:latest"}] if visible else []}).encode())

    def do_POST(self):
        assert self.path == "/api/pull"
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert request == {"model": "race:latest", "stream": True}
        with self.condition:
            type(self).pulls += 1
            type(self).installed = True
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"status":"success"}\n')


with tempfile.TemporaryDirectory() as state:
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), ContendedStore) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            command = [sys.argv[1], "--race", str(server.server_port), state]
            with ThreadPoolExecutor(max_workers=2) as pool:
                clients = [pool.submit(subprocess.run, command, check=True, timeout=10) for _ in range(2)]
                for client in clients:
                    client.result()
            assert ContendedStore.pulls == 1
        finally:
            server.shutdown()
            thread.join()
