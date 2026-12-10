#!/usr/bin/env python3
"""Benchmark focused screenshots on a dedicated local Ollama instance.

The model suite measures cold loads and warm, previously unseen images at each
input size. The prefix suite measures cache reuse when the frame and question
change independently, including a one-token question-independent primer.
Only checked-in fixture pixels are sent. Output is JSON Lines.
"""

import argparse
from base64 import b64encode
from hashlib import sha256
from io import BytesIO
import json
from pathlib import Path
import re
import statistics
import time
from urllib.error import HTTPError, URLError
from urllib.request import ProxyHandler, Request, build_opener

from PIL import Image


ROOT = Path(__file__).resolve().parents[1]
BASELINE = "qwen3-vl:2b-instruct"
MODELS = [BASELINE, "qwen3.5:0.8b", "gemma4:e2b-it-q4_K_M"]
PROMPT = (ROOT / "src/prompts/screen-question.txt").read_text().rstrip()
SCHEMA = {
    "type": "object",
    "properties": {
        "status": {"enum": ["answered", "unknown", "ambiguous"]},
        "answer": {"type": "string", "minLength": 1, "maxLength": 240},
    },
    "required": ["status"],
    "additionalProperties": False,
}
CASES = {
    "editor": ("fixtures/test-editor.png", (
        ("What is the exact label on the blue button?", ("Save",)),
        ("What is the exact title in the title bar?", ("Test Editor",)),
    )),
    "export": ("fixtures/screenshots/gimp-export-dialog.png", (
        ("What is the exact filename in the export dialog?", ("Wilber.png",)),
        ("What is the exact label on the button in the top-right corner?", ("Export",)),
    )),
    "levels": ("fixtures/screenshots/gimp-levels-dialog.png", (
        ("What is the exact number in the middle Input Levels field?", ("1.00",)),
        ("What object is pictured in the tiny preview at the upper right? Use one noun.",
         ("flower", "a flower")),
    )),
    "crop": ("fixtures/screenshots/gimp-crop-options.png", (
        ("What is the exact label of the checked option?", ("ambiguous",)),
        ("What is the exact document filename?", ("unknown",)),
    )),
    "cyberduck": ("fixtures/screenshots/macos-cyberduck.png", (
        ("Is Disconnect enabled or disabled? Answer with one word.", ("disabled", "Disabled")),
        ("What is the exact label below the magnifying glass in the toolbar?", ("Search",)),
    )),
    "player": ("fixtures/screenshots/vlc-classic-player.png", (
        ("What object is pictured in the middle of the playback area? Use a short noun phrase.",
         ("traffic cone", "cone", "orange traffic cone", "orange and white traffic cone")),
        ("What is the exact volume percentage in the lower-right corner?", ("100%",)),
    )),
}
TIMINGS = {
    "total_duration": "runtime_ms",
    "load_duration": "load_ms",
    "prompt_eval_duration": "prompt_ms",
    "eval_duration": "generation_ms",
}
AMDGPU_METRICS = ("mem_info_gtt_used", "mem_info_vram_used")


class Ollama:
    def __init__(self, port, timeout, runner_log, mmap):
        self.base_url = f"http://127.0.0.1:{port}"
        self.timeout = timeout
        self.opener = build_opener(ProxyHandler({}))
        self.runner_log = runner_log
        self.mmap = mmap

    def request(self, route, body=None):
        payload = None if body is None else json.dumps(body).encode()
        request = Request(self.base_url + route, payload, {"Content-Type": "application/json"})
        try:
            with self.opener.open(request, timeout=self.timeout) as result:
                return json.load(result)
        except HTTPError as exc:
            with exc:
                detail = exc.read(1024).decode(errors="replace")
            raise RuntimeError(f"{route}: HTTP {exc.code} {detail}") from exc
        except (URLError, OSError, ValueError) as exc:
            raise RuntimeError(f"{route}: {exc}") from exc

    def resident(self, model):
        return next((item for item in self.request("/api/ps")["models"]
                     if model in (item.get("model"), item.get("name"))), None)

    def unload(self, model):
        if self.resident(model):
            self.request("/api/generate", {"model": model, "keep_alive": 0, "stream": False})
            if self.resident(model):
                raise RuntimeError(f"{model} is still resident after an unload request")

    def infer(self, model, image, question, primer=False):
        settings = {"temperature": 0, "num_predict": 1 if primer else 128, "num_ctx": 4096}
        if self.mmap:
            settings["use_mmap"] = True
        body = {
            "model": model, "stream": False, "think": False, "keep_alive": "5m",
            "options": settings,
            "messages": [
                {"role": "system", "content": PROMPT},
                {"role": "user", "content": question, "images": [image]},
            ],
        }
        if not primer:
            body["format"] = SCHEMA
        gpu_before = gpu_memory()
        start = time.perf_counter()
        offset = self.runner_log.stat().st_size if self.runner_log else None
        result = self.request("/api/chat", body)
        wall_ms = round((time.perf_counter() - start) * 1000, 3)
        gpu_after = gpu_memory()
        allocation = self.resident(model) or {}
        visual_tokens = None
        decoded_tokens = None
        if offset is not None:
            with self.runner_log.open("rb") as log:
                log.seek(offset)
                segment = log.read()
            counts = re.findall(rb"tokens: text = (\d+), total = (\d+)", segment)
            chunks = re.findall(rb"decoding image batch \d+/\d+, n_tokens_batch = (\d+)", segment)
            if counts:
                text_tokens, prompt_tokens = map(int, counts[-1])
                visual_tokens = prompt_tokens - text_tokens
                decoded_tokens = 0
            if chunks:
                decoded_tokens = sum(map(int, chunks))
        metrics = {
            "done_reason": result.get("done_reason"),
            "wall_ms": wall_ms,
            "prompt_tokens": result.get("prompt_eval_count"),
            "cached_prompt_tokens": result.get("prompt_eval_cached_count"),
            "image_tokens": visual_tokens,
            "decoded_image_tokens": decoded_tokens,
            "generation_tokens": result.get("eval_count"),
            "model_bytes": allocation.get("size"),
            "model_gpu_bytes": allocation.get("size_vram"),
            "amdgpu_before": gpu_before,
            "amdgpu_after": gpu_after,
        }
        for source, target in TIMINGS.items():
            value = result.get(source)
            metrics[target] = round(value / 1_000_000, 3) if isinstance(value, int) else None
        return result["message"]["content"], metrics


def gpu_memory():
    memory = {}
    for card in Path("/sys/class/drm").glob("card[0-9]*"):
        device = card / "device"
        try:
            memory[card.name] = {key: int((device / key).read_text()) for key in AMDGPU_METRICS}
        except (OSError, ValueError):
            pass
    return memory


def load_image(filename, edge):
    with Image.open(ROOT / filename) as source:
        image = source.convert("RGB")
    image.thumbnail((edge, edge), Image.Resampling.LANCZOS)
    return image


def encode_image(image):
    stream = BytesIO()
    image.save(stream, format="PNG")
    payload = stream.getvalue()
    return b64encode(payload).decode("ascii"), sha256(image.tobytes()).hexdigest()


def invert_pixel(image, xy):
    image.putpixel(xy, tuple(255 - channel for channel in image.getpixel(xy)))


def grade(reply, expected):
    try:
        result = json.loads(reply)
    except ValueError:
        return False, None
    if not isinstance(result, dict):
        return False, None
    status = result.get("status")
    answer = result.get("answer")
    if expected in (("unknown",), ("ambiguous",)):
        return result == {"status": expected[0]}, status
    valid = result.keys() == {"status", "answer"} and status == "answered" and isinstance(answer, str)
    return valid and answer.strip() in expected, status


def emit(row):
    print(json.dumps(row), flush=True)


def run_request(api, model, image, question, expected, metadata, primer=False):
    encoded, digest = encode_image(image)
    common = {
        "type": "sample", "model": model, "pixel_size": image.size, "pixel_sha256": digest, **metadata,
    }
    try:
        reply, metrics = api.infer(model, encoded, question, primer)
    except RuntimeError as exc:
        return {**common, "error": str(exc), "matched": False}
    if expected and metrics["done_reason"] == "length":
        matched, status = False, "incomplete"
    else:
        matched, status = grade(reply, expected) if expected else (None, None)
    return {**common, **metrics, "answer_status": status, "matched": matched}


def run_models(api, model, cases, edges):
    for index, edge in enumerate(edges):
        ordered = cases[index % len(cases):] + cases[:index % len(cases)]
        api.unload(model)
        images = {case: load_image(CASES[case][0], edge) for case in cases}
        for position, case in enumerate(ordered):
            for question_index, (question, expected) in enumerate(CASES[case][1]):
                image = images[case].copy()
                # A new native pixel keeps each measured visual prefix unseen.
                invert_pixel(image, (index * 2 + question_index, image.height - 1))
                residency = "cold" if position == 0 and question_index == 0 else "warm"
                row = run_request(api, model, image, question, expected, {
                    "suite": "models", "fixture": case, "edge": edge,
                    "question_index": question_index, "residency": residency,
                })
                emit(row)
                yield row
                if "error" in row:
                    return


def run_prefix(api, model, cases, edge):
    scenarios = [
        ("unchanged", "same"), ("unchanged", "different"),
        ("changed", "same"), ("changed", "different"),
        ("unchanged", "primer"), ("changed", "primer"),
    ]
    api.unload(model)
    for case_index, case in enumerate(cases):
        filename, questions = CASES[case]
        original = load_image(filename, edge)
        ordered = scenarios if case_index % 2 == 0 else list(reversed(scenarios))
        for index, (frame, variant) in enumerate(ordered):
            seed = original.copy()
            invert_pixel(seed, (index, seed.height - 1))
            primer = variant == "primer"
            question, expected = questions[0]
            common = {"suite": "prefix", "fixture": case, "frame": frame, "question": variant, "edge": edge}
            row = run_request(api, model, seed, "" if primer else question, None if primer else expected,
                              {**common, "phase": "seed"}, primer)
            emit(row)
            yield row
            if "error" in row:
                return
            if frame == "changed":
                invert_pixel(seed, (index, seed.height - 2))
            question, expected = questions[0 if variant == "same" else 1]
            row = run_request(api, model, seed, question, expected, {**common, "phase": "query"})
            emit(row)
            yield row
            if "error" in row:
                return


def summarize(rows):
    groups = {}
    for row in rows:
        if row.get("phase") == "seed":
            continue
        key = (row["model"], row.get("frame"), row.get("question"), row.get("residency"), row["edge"])
        groups.setdefault(key, []).append(row)
    for (model, frame, question, residency, edge), samples in groups.items():
        valid = [row for row in samples if "error" not in row]
        emit({
            "type": "summary", "model": model, "frame": frame, "question": question, "edge": edge,
            "residency": residency, "samples": len(samples), "completed": len(valid),
            "matched": sum(row["matched"] for row in valid),
            "median_prompt_ms": statistics.median(row["prompt_ms"] for row in valid) if valid else None,
            "median_wall_ms": statistics.median(row["wall_ms"] for row in valid) if valid else None,
        })


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", choices=("models", "prefix"))
    parser.add_argument("--port", required=True, type=int, help="dedicated local Ollama port")
    parser.add_argument("--models", nargs="+", help="installed Ollama model tags")
    parser.add_argument("--cases", nargs="+", choices=CASES, help="fixtures for this run")
    parser.add_argument("--edges", nargs="+", type=int, help="longest image edges in pixels")
    parser.add_argument("--runner-log", type=Path, help="Ollama debug log for decoded-image token counts")
    parser.add_argument("--mmap", action="store_true", help="explicitly memory-map runner weights")
    parser.add_argument("--timeout", type=int, default=120, help="request timeout in seconds")
    args = parser.parse_args()
    args.models = args.models or ([BASELINE] if args.suite == "prefix" else MODELS)
    args.cases = args.cases or (["editor", "export"] if args.suite == "prefix" else list(CASES))
    args.edges = args.edges or ([960] if args.suite == "prefix" else [960, 480])
    if (not 1 <= args.port <= 65535 or args.timeout < 1 or min(args.edges) < 64
        or (args.suite == "prefix" and len(args.edges) != 1)
        or len(set(args.edges)) != len(args.edges) or len(args.edges) > 16):
        parser.error("use a valid port, positive timeout, and 1–16 distinct edges ≥64 (one for prefix)")
    if args.runner_log and not args.runner_log.is_file():
        parser.error("runner log does not exist")
    api = Ollama(args.port, args.timeout, args.runner_log, args.mmap)
    try:
        version = api.request("/api/version")["version"]
        available = {row["name"]: row.get("digest") for row in api.request("/api/tags")["models"]}
        emit({"type": "setup", "suite": args.suite, "runtime": version, "cases": args.cases, "mmap": args.mmap,
              "edges": args.edges, "model_digests": {model: available.get(model) for model in args.models}})
        rows = []
        for model in args.models:
            if model not in available:
                rows.append({"error": "model unavailable"})
                emit({"type": "model_unavailable", "model": model})
                continue
            try:
                trial = (run_prefix(api, model, args.cases, args.edges[0]) if args.suite == "prefix"
                         else run_models(api, model, args.cases, args.edges))
                rows.extend(trial)
            finally:
                api.unload(model)
        summarize([row for row in rows if row.get("type") == "sample"])
    except RuntimeError as exc:
        emit({"type": "error", "error": str(exc)})
        return 1
    return int(any("error" in row for row in rows))


if __name__ == "__main__":
    raise SystemExit(main())
