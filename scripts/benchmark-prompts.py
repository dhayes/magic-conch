#!/usr/bin/env python3
"""Run isolated prompt comparisons through the Rust fixture server and local Ollama."""
import argparse
import base64
import importlib.util
import io
import json
import os
import re
from pathlib import Path
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("grounding", ROOT / "scripts/benchmark-grounding.py")
grounding = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(grounding)


def settings_image():
    # At overview scale the labels occupy only 2-3 pixels of height.
    im = Image.new("RGB", (3840, 2160), "#374151")
    draw = ImageDraw.Draw(im)
    draw.rectangle((2150, 810, 3000, 1210), fill="white")
    draw.text((2200, 850), "Key settings", fill="black", font=ImageFont.truetype("DejaVuSans.ttf", 54))
    font = ImageFont.truetype("DejaVuSans.ttf", 10)
    for x, label in [(2310, "Edit keys"), (2410, "Edit key")]:
        draw.rectangle((x, 1060, x + 63, 1080), fill="#dedede", outline="#888888")
        draw.text((x + 4, 1063), label, fill="black", font=font)
    return im


def export_error_image():
    image = Image.new("RGB", (680, 320), "#435064")
    draw = ImageDraw.Draw(image)
    title = ImageFont.truetype("DejaVuSans-Bold.ttf", 19)
    body = ImageFont.truetype("DejaVuSans.ttf", 18)
    draw.rectangle((32, 22, 648, 291), fill="white", outline="#273444", width=2)
    draw.text((51, 39), "Print Studio", font=title, fill="#152030")
    draw.rectangle((73, 85, 609, 259), fill="#f4f5f7", outline="#677888", width=2)
    draw.text((95, 102), "Export failed", font=title, fill="#152030")
    draw.text((95, 147), "Disk full. Could not save poster.pdf.", font=body, fill="#152030")
    draw.rounded_rectangle((474, 195, 583, 237), radius=5, fill="#205783")
    draw.text((505, 204), "Close", font=body, fill="white")
    return image


def state_example():
    image = Image.new("RGB", (320, 100), "#fafafa")
    draw = ImageDraw.Draw(image)
    font = ImageFont.truetype("DejaVuSans.ttf", 16)
    for left, label, enabled in [(15, "Queue", True), (170, "Archive", False)]:
        fill, text = ("#15549a", "white") if enabled else ("#e5e5e5", "#adadad")
        draw.rounded_rectangle((left, 25, left + 130, 69), radius=4, fill=fill)
        draw.text((left + 28, 37), label, font=font, fill=text)
    png = io.BytesIO()
    image.save(png, format="PNG")
    return [
        {"role":"user", "content":"Click Archive", "images":[base64.b64encode(png.getvalue()).decode()]},
        {"role":"assistant", "content":'{"status":"rejected","reason":"unusable_target","message":"Archive is greyed out."}'},
    ]


def model_reply(request):
    for attempt in range(2):
        try:
            with urllib.request.urlopen(request, timeout=185) as response:
                return json.load(response)
        except urllib.error.HTTPError as exc:
            if exc.code != 500 or attempt:
                raise
            print("Ollama returned HTTP 500; retrying this measurement once.", flush=True)
            time.sleep(1)


def evaluate(job, suite, binary, url, output):
    rows = []
    for case in job["cases"]:
        fixture = suite[case.get("fixture", "enabled")] if case.get("fixture") != "tiny-keys" else {
            "image": settings_image(), "target": (2410, 1060, 2473, 1080), "instruction": "Click Edit key in Key settings."
        }
        image = fixture["image"]
        if "region" in case:
            image = image.crop(case["region"])
        stage = job["stage"]
        calls = []
        visual_count = 0

        class Relay(BaseHTTPRequestHandler):
            def do_POST(self):
                nonlocal visual_count
                try:
                    payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                    messages = payload["messages"]
                    desc = stage == "description"
                    visual = bool(messages[-1].get("images"))
                    visual_count += int(visual)
                    phase = "description" if desc else ("intent" if not visual else ("overview" if visual_count == 1 else "detail"))
                    scripted = None
                    if stage == "intent" and visual:
                        scripted = {"status":"rejected", "reason":"ambiguous_target", "message":"End of intent probe"}
                    elif stage in ("overview", "detail") and not visual:
                        scripted = {"action":"click"}
                    elif stage == "detail" and phase == "overview":
                        x, y = case["centre"]
                        scripted = {"status":"crop", "x":x, "y":y}
                    if scripted:
                        reply = {"message":{"content":json.dumps(scripted)}}
                    else:
                        if phase == stage and job.get("replacement"):
                            prompt = job["replacement"]
                            if visual:
                                w, h = grounding.png_dimensions(messages[-1]["images"][0])
                                prompt = prompt.replace("{width}", str(w)).replace("{height}", str(h))
                            messages[0]["content"] = prompt
                        if phase == stage and job.get("suffix"):
                            messages[0]["content"] += "\n" + job["suffix"]
                        if phase == stage and job.get("user_template"):
                            content = json.dumps(messages[-1]["content"], ensure_ascii=False)
                            messages[-1]["content"] = job["user_template"].replace("{instruction}", content)
                        if phase == stage and job.get("examples"):
                            for question, answer in job["examples"]:
                                messages[-1:-1] = [{"role":"user","content":question},
                                                   {"role":"assistant","content":json.dumps(answer)}]
                        if phase == stage and job.get("state_example"):
                            messages[-1:-1] = state_example()
                        req = urllib.request.Request(url.rstrip("/") + "/api/chat", json.dumps(payload).encode(),
                                                     {"Content-Type":"application/json"})
                        reply = model_reply(req)
                        calls.append({"phase":phase,"reply":reply["message"]["content"],
                                      "seconds":round(reply.get("total_duration", 0) / 1e9, 2),
                                      "done_reason":reply.get("done_reason")})
                    data = json.dumps(reply).encode()
                    self.send_response(200)
                except Exception as err:
                    print(f"Relay failed on {case['id']}: {err}", flush=True)
                    data = json.dumps({"error":str(err)}).encode()
                    self.send_response(502)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *args):
                pass

        with HTTPServer(("127.0.0.1", 0), Relay) as relay, tempfile.TemporaryDirectory() as tmp:
            thread = threading.Thread(target=relay.serve_forever, daemon=True)
            thread.start()
            path = Path(tmp) / "frame.png"
            image.save(path)
            env = {**os.environ,"LINUX_DESKTOP_MCP_OLLAMA_PORT":str(relay.server_port),"LINUX_DESKTOP_MCP_OLLAMA_TIMEOUT_MS":"200000"}
            instruction = case.get("instruction", fixture["instruction"])
            try:
                start = time.monotonic()
                result = grounding.preview(binary, path, env, instruction, "describe_screen" if stage == "description" else "desktop_action")
                elapsed = round(time.monotonic()-start, 2)
            finally:
                relay.shutdown()
                thread.join()
        actual = result.get("structuredContent", {})
        try:
            first = json.loads(calls[0]["reply"])
            if not isinstance(first, dict):
                first = {}
        except (IndexError, ValueError):
            first = {}
        detail = first.get("status") in ("crop", "larger_view") if stage == "overview" else False
        if result.get("isError"):
            verdict = "error"
        elif stage == "intent":
            # This stage measures the classifier itself. A deterministic route
            # never reached it, so it cannot be a correct or wrong model call.
            if not calls:
                verdict = "not_invoked"
            else:
                verdict = "correct" if first.get("action") == case["expect"] else "wrong_intent"
        elif stage == "description":
            controls = actual.get("controls", [])
            def states(label):
                return {c.get("state") for c in controls if c["label"].casefold().strip() == label.casefold()}
            visible = {v.casefold().strip() for v in actual.get("visible_text", [])}
            state_ok = all(states(k) == {v} for k,v in case.get("states", {}).items())
            read_ok = all(v.casefold() in visible for v in case.get("visible", []))
            roles_ok = not any(states(label) for label in case.get("static", []))
            summary = actual.get("summary", "")
            context_ok = all(
                re.search(pattern, summary, re.IGNORECASE) for pattern in case.get("summary_patterns", [])
            )
            excluded_roles = set(case.get("excluded_roles", []))
            if excluded_roles:
                roles_ok = roles_ok and all(
                    control["role"].strip().casefold() not in excluded_roles for control in controls
                )
            verdict = "correct" if state_ok and read_ok and roles_ok and context_ok else "description_mismatch"
        else:
            expectation = {"target": fixture["target"], "expected_reason": case.get("expect")}
            outcome = grounding.score_preview(expectation, result)["outcome"]
            # Preserve the historical vocabulary for prompt-trial output.
            verdict = {"correct_click": "hit", "incorrect_click": "wrong_click",
                       "incorrect_refusal": "other_refusal"}.get(outcome, outcome)
        row = {"case":case["id"], "verdict":verdict,"requested_detail":detail,"detail_sent":stage == "overview" and any(c["phase"] == "detail" for c in calls),
               "seconds":elapsed,"calls":calls}
        if result.get("isError"):
            row["error"] = result.get("content")
        else:
            row["result"] = actual
        rows.append(row)
        output.write_text(json.dumps({"stage":stage,"version":job["version"],"rows":rows},indent=2)+"\n")
        print(case["id"], job["version"], verdict, "detail" if detail else "-", elapsed, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path, help="JSON job with stage, version, optional suffix and case IDs")
    parser.add_argument("--job", help="Select an entry when the input file is a job manifest")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--binary", default=os.getenv("PROMPT_TEST_BINARY", ROOT/"target/debug/linux-desktop-mcp"))
    parser.add_argument("--ollama-url", default=os.getenv("PROMPT_TEST_OLLAMA","http://127.0.0.1:11434"))
    args = parser.parse_args()
    job = json.loads(args.manifest.read_text())
    if args.job:
        job = job[args.job]
    cases = json.loads((ROOT/"docs/prompt-trials/cases.json").read_text())
    job["cases"] = [cases[name] for name in job["cases"]]
    selected = {case.get("fixture", "enabled") for case in job["cases"]}
    suite = {c["name"]: c for c in grounding.load_cases(ROOT, "all", selected)}
    if any(case.get("fixture") == "export-error" for case in job["cases"]):
        suite["export-error"] = {"image": export_error_image(), "instruction": ""}
    evaluate(job, suite, args.binary, args.ollama_url, args.output)


if __name__ == "__main__":
    main()
