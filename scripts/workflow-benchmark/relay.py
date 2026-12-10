"""Timestamp public stdio calls; forward the original protocol bytes unchanged."""
import base64
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import threading
import time


def redact_text(arguments):
    fields = dict(arguments)
    typed = fields.pop("text", None)
    if isinstance(typed, str):
        fields["text_length"] = len(typed)
    return fields


def main():
    binary, directory = sys.argv[1:]
    out = Path(directory)
    pending = {}
    child = subprocess.Popen([binary, "--desktop-mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    def inputs():
        try:
            for line in sys.stdin.buffer:
                message = json.loads(line)
                if message.get("method") == "tools/call":
                    params = message["params"]
                    args = redact_text(params.get("arguments", {}))
                    if params["name"] == "desktop_steps" and isinstance(args.get("steps"), list):
                        args["steps"] = [redact_text(step) if isinstance(step, dict) else step
                                         for step in args["steps"]]
                    pending[message["id"]] = dict(id=message["id"], tool=params["name"], arguments=args,
                                                  start_ns=time.time_ns(), mono_start_ns=time.monotonic_ns())
                child.stdin.write(line)
                child.stdin.flush()
        finally:
            child.stdin.close()

    threading.Thread(target=inputs, daemon=True).start()
    try:
        with (out / "mcp.jsonl").open("a", buffering=1) as log:
            for line in child.stdout:
                end, mono_end = time.time_ns(), time.monotonic_ns()
                message = json.loads(line)
                row = pending.pop(message.get("id"), None)
                if row:
                    result = message.get("result", {})
                    fields = result.get("structuredContent", {})
                    images = []
                    for block in result.get("content", []):
                        if block.get("type") == "image":
                            raw = base64.b64decode(block["data"])
                            filename = hashlib.sha256(raw).hexdigest()[:20] + ".png"
                            (out / "screens" / filename).write_bytes(raw)
                            images.append(filename)
                        elif not fields and block.get("type") == "text":
                            try:
                                fields = json.loads(block["text"])
                            except ValueError:
                                fields = {"message": block["text"]}
                    row.update(end_ns=end, duration_ms=(mono_end-row.pop("mono_start_ns"))/1e6,
                               error=bool(result.get("isError") or "error" in message),
                               fields=fields, screenshots=images, response_bytes=len(line))
                    print(json.dumps(row), file=log)
                sys.stdout.buffer.write(line)
                sys.stdout.buffer.flush()
    finally:
        if child.poll() is None:
            child.terminate()
        child.wait()


if __name__ == "__main__":
    main()
