#!/usr/bin/env python3
"""Measure describe_screen through the fixture MCP server.

Build with cargo build. Run this script for the simulated transport baseline,
or pass --ollama-port for a local runtime with the selected model installed.
The JSON lines contain timings and label checks without screenshots or replies.
"""

import argparse
import base64
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
from queue import Empty, Queue
import statistics
import struct
import subprocess
from threading import Thread
import time
from urllib.error import URLError
from urllib.request import ProxyHandler, Request, build_opener


ROOT = Path(__file__).resolve().parents[1]
CASES = {
    "editor": ("fixtures/test-editor.png", "What is the label on the blue button?", "Save"),
    "writer": ("fixtures/screenshots/windows-writer.png", "Which application is open?", "LibreOffice Writer"),
    "export": ("fixtures/screenshots/gimp-export-dialog.png", "What is the exact filename in the export dialog?", "Wilber.png"),
}
TIMINGS = {
    "total_duration": "ollama_total_ms",
    "load_duration": "model_load_ms",
    "prompt_eval_duration": "prompt_eval_ms",
    "eval_duration": "generation_ms",
}


def elapsed_ms(start):
    return round((time.perf_counter() - start) * 1000, 3)


def png_size(data):
    if len(data) < 24 or data[:8] != b"\x89PNG\r\n\x1a\n" or data[12:16] != b"IHDR":
        raise ValueError("Ollama request did not contain a PNG")
    return struct.unpack(">II", data[16:24])


def ollama_api(opener, port, path, timeout, body=None):
    request = Request(f"http://127.0.0.1:{port}{path}", data=body,
                      headers={"Content-Type": "application/json"})
    with opener.open(request, timeout=timeout) as response:
        return json.load(response)


def model_allocation(api, model):
    try:
        models = api("/api/ps")["models"]
    except (OSError, ValueError, KeyError):
        return {"model_resident": None}
    for row in models:
        if model in (row.get("model"), row.get("name")):
            return {
                "model_resident": True,
                "size_bytes": row.get("size"),
                "gpu_bytes": row.get("size_vram"),
            }
    return {"model_resident": False}


def relay_handler(model, expected, focused, measurements, api):
    class Relay(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            start = time.perf_counter()
            try:
                if self.path != "/api/chat":
                    raise ValueError("expected Ollama /api/chat")
                payload = self.rfile.read(int(self.headers["Content-Length"]))
                request = json.loads(payload)
                if request["model"] != model or request.get("stream") is not False:
                    raise ValueError("unexpected model or streaming option")
                images = [image for message in request["messages"]
                          for image in message.get("images", [])]
                if len(images) != 1:
                    raise ValueError("expected one model input image")
                png = base64.b64decode(images[0], validate=True)
                call = {"model_pixel_size": png_size(png), "model_image_bytes": len(png)}
                if api is None:
                    content = {"status": "answered", "answer": expected} if focused else {
                        "summary": f"The fixture shows {expected}.",
                        "visible_text": [expected], "controls": [], "uncertainties": [],
                    }
                    result = {"message": {"content": json.dumps(content)}}
                else:
                    result = api(self.path, payload)
                for source, target in TIMINGS.items():
                    value = result.get(source)
                    call[target] = round(value / 1_000_000, 3) if isinstance(value, int) else None
                call["prompt_tokens"] = result.get("prompt_eval_count")
                call["cached_prompt_tokens"] = result.get("prompt_eval_cached_count")
                call["generation_tokens"] = result.get("eval_count")
                status = 200
            except (KeyError, OSError, ValueError) as exc:
                call = {"relay_error": type(exc).__name__}
                result = {"error": "Benchmark relay could not serve the request"}
                status = 502
            body = json.dumps(result).encode()
            call["relay_ms"] = elapsed_ms(start)
            measurements.append(call)
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    return Relay


def describe(binary, fixture, arguments, env, timeout):
    messages = Queue()
    with subprocess.Popen(
        [binary, "--fixture-image", fixture],
        env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8",
    ) as proc:
        def read_stdout():
            for line in proc.stdout:
                messages.put(line)
            messages.put(None)

        reader = Thread(target=read_stdout, daemon=True)
        reader.start()

        def send(message):
            proc.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
            proc.stdin.flush()

        def receive(request_id):
            try:
                line = messages.get(timeout=timeout)
            except Empty as exc:
                raise RuntimeError(f"MCP request {request_id} timed out") from exc
            if line is None:
                raise RuntimeError(f"MCP server exited during request {request_id}")
            reply = json.loads(line)
            if reply.get("id") != request_id or "result" not in reply:
                raise RuntimeError(f"MCP request {request_id} returned an unexpected response")
            return reply["result"]

        try:
            send({"id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "description-benchmark", "version": "1"},
            }})
            receive(1)
            send({"method": "notifications/initialized"})
            start = time.perf_counter()
            send({"id": 2, "method": "tools/call",
                  "params": {"name": "describe_screen", "arguments": arguments}})
            result = receive(2)
            elapsed = elapsed_ms(start)
            proc.stdin.close()
            if proc.wait(timeout=5) != 0:
                raise RuntimeError("MCP server exited unsuccessfully")
            return result, elapsed
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            reader.join()


def run_case(args, name, sample, api, runtime):
    filename, question, expected = CASES[name]
    fixture = ROOT / filename
    before = model_allocation(api, args.model) if api else None
    measurements = []
    handler = relay_handler(args.model, expected, args.focused, measurements, api)
    with HTTPServer(("127.0.0.1", 0), handler) as relay:
        thread = Thread(target=relay.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        try:
            env = {
                **os.environ,
                "DESKTOP_MCP_OLLAMA_MODEL": args.model,
                "LINUX_DESKTOP_MCP_OLLAMA_PORT": str(relay.server_port),
                "LINUX_DESKTOP_MCP_OLLAMA_TIMEOUT_MS": str(int(args.timeout * 1000)),
            }
            arguments = {"question": question} if args.focused else {}
            result, elapsed = describe(args.binary, fixture, arguments, env, args.timeout + 5)
        finally:
            relay.shutdown()
            thread.join()

    observation = result.get("structuredContent") or {}
    valid = not result.get("isError") and bool(observation.get("frame_id"))
    answer_status = None
    if args.focused:
        answer_status = observation.get("status")
        valid = valid and answer_status in {"answered", "unknown", "ambiguous"}
        matched = answer_status == "answered" and observation.get("answer") == expected
    else:
        terms = [observation.get("summary", ""), *observation.get("visible_text", []),
                 *(item["label"] for item in observation.get("controls", []))]
        matched = any(expected.casefold() in term.casefold() for term in terms)
    call = measurements[0] if measurements else {}
    return {
        "type": "sample", "fixture": name, "sample": sample, "model": args.model,
        "runtime": runtime, "mode": "focused" if args.focused else "overview",
        "model_allocation_before": before,
        "model_allocation_after": model_allocation(api, args.model) if api else None,
        "fixture_pixel_size": png_size(fixture.read_bytes()),
        "mcp_ms": elapsed, "vision_calls": len(measurements), **call,
        "status": "ok" if valid and len(measurements) == 1 and "relay_error" not in call else "error",
        "expected_text_found": valid and matched,
        "answer_status": answer_status,
        "app_timing_ms": observation.get("timing_ms"),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    default_binary = "target/debug/linux-desktop-mcp" + (".exe" if os.name == "nt" else "")
    parser.add_argument("--binary", type=Path, default=ROOT / default_binary)
    parser.add_argument("--cases", nargs="+", choices=CASES, default=list(CASES))
    parser.add_argument("--samples", type=int, default=1, help="runs per fixture")
    parser.add_argument("--focused", action="store_true", help="send a question for each fixture")
    parser.add_argument("--model", default="qwen3-vl:2b-instruct")
    parser.add_argument("--ollama-port", type=int, help="relay to this localhost port")
    parser.add_argument("--timeout", type=int, default=120, help="Ollama timeout in seconds")
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    if args.samples < 1 or args.timeout < 1 or not args.binary.is_file():
        parser.error("specify a built binary, positive sample count and positive timeout")
    if args.ollama_port is not None and not 1 <= args.ollama_port <= 65535:
        parser.error("Ollama port must be in the range 1–65535")

    api = None
    runtime = "simulated"
    if args.ollama_port is not None:
        opener = build_opener(ProxyHandler({}))

        def api(path, payload=None):
            timeout = args.timeout if payload is not None else min(args.timeout, 5)
            return ollama_api(opener, args.ollama_port, path, timeout, payload)

        try:
            runtime = api("/api/version")["version"]
        except (URLError, ValueError, KeyError):
            parser.error("could not read the local Ollama version at the supplied port")

    rows = []
    for sample in range(1, args.samples + 1):
        for name in args.cases:
            row = run_case(args, name, sample, api, runtime)
            rows.append(row)
            print(json.dumps(row), flush=True)
    successful = [row for row in rows if row["status"] == "ok"]
    print(json.dumps({
        "type": "summary", "runtime": runtime, "model": args.model,
        "mode": "focused" if args.focused else "overview",
        "samples": len(rows), "successful": len(successful),
        "expected_text_found": sum(row["expected_text_found"] for row in successful),
        "median_mcp_ms": statistics.median(row["mcp_ms"] for row in successful)
        if successful else None,
    }))
    return 0 if len(successful) == len(rows) else 1


if __name__ == "__main__":
    raise SystemExit(main())
