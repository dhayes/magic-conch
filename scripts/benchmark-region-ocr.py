#!/usr/bin/env python3
"""Read-only OCR experiment. Use full images and pixel-derived region proposals.

Requires the literal OCR benchmark, the Tesseract English CLI, Pillow, NumPy and SciPy.
This benchmark processes public fixtures and produces text-location hints. It never clicks.
"""

import argparse
import csv
import io
import json
import math
import os
import runpy
import subprocess
import tempfile
from collections import Counter
from pathlib import Path
from statistics import median
from time import perf_counter

import numpy as np
from PIL import Image, ImageOps
from scipy import ndimage

from ocr_candidate_boxes import bounded_file, visible_rgb


MAX_REGIONS = 256
MAX_PNG_BYTES = 64 * 1024 * 1024


def rectangles(image):
    # Connected low-gradient pixels recover many flat backgrounds behind labels.
    # Inspect the entire image. The query and scoring rectangles are not inputs.
    gray = np.asarray(image, dtype=np.int16)
    flat = np.ones(gray.shape, dtype=bool)
    flat[1:] &= np.abs(gray[1:] - gray[:-1]) <= 4
    flat[:, 1:] &= np.abs(gray[:, 1:] - gray[:, :-1]) <= 4
    labels, components = ndimage.label(flat)
    if components > 100_000:
        return None
    areas = np.bincount(labels.ravel())
    boxes = []
    for index, obj in enumerate(ndimage.find_objects(labels), 1):
        if obj is None:
            continue
        ys, xs = obj
        w, h = xs.stop - xs.start, ys.stop - ys.start
        if 19 <= w <= 500 and 10 <= h <= 78 and w >= h and areas[index] >= 0.55 * w * h:
            crop = image.crop((xs.start, ys.start, xs.stop, ys.stop))
            lo, hi = crop.getextrema()
            if hi - lo >= 28:
                boxes.append((xs.start, ys.start, xs.stop, ys.stop))
                if len(boxes) > MAX_REGIONS:
                    return None
    return boxes


def read_words(image):
    if isinstance(image, Path):
        source, payload = str(image), None
    elif isinstance(image, bytes):
        source, payload = "stdin", image
    else:
        data = io.BytesIO()
        image.save(data, format="PNG")
        source, payload = "stdin", data.getvalue()
    result = subprocess.run(
        ["tesseract", source, "stdout", "-l", "eng", "--psm", "11", "tsv"],
        input=payload,
        capture_output=True,
        check=True,
        timeout=60,
        env={**os.environ, "OMP_THREAD_LIMIT": "1"},
    )
    lines = {}
    for row in csv.DictReader(
        io.StringIO(result.stdout.decode()), delimiter="\t", quoting=csv.QUOTE_NONE
    ):
        if row["level"] == "5" and row["text"]:
            line = tuple(
                row[key] for key in ("page_num", "block_num", "par_num", "line_num")
            )
            x, y, w, h = (int(row[key]) for key in ("left", "top", "width", "height"))
            if w > 0 and h > 0:
                lines.setdefault(line, []).append((row["text"], (x, y, x + w, y + h)))
    return lines.values()


def find_spans(lines, query):
    words = query.split()
    for line in lines:
        for start in range(len(line) - len(words) + 1):
            span = line[start : start + len(words)]
            if [text for text, _ in span] == words:
                boxes = [box for _, box in span]
                yield (
                    min(b[0] for b in boxes),
                    min(b[1] for b in boxes),
                    max(b[2] for b in boxes),
                    max(b[3] for b in boxes),
                )


def region_spans(image, query):
    gray = image.convert("L")
    boxes = rectangles(gray)
    if boxes is None:
        return [], None
    candidates = []
    # Each row represents one proposed control interior; keep the reverse mapping.
    for offset in range(0, len(boxes), 48):
        strips = []
        for box in boxes[offset : offset + 48]:
            crop = gray.crop(box)
            if np.median(np.asarray(crop)) < 128:
                crop = ImageOps.invert(crop)
            crop = ImageOps.autocontrast(crop)
            height = 48
            width = max(1, round(height * crop.width / crop.height))
            strips.append((box, crop.resize((width, height), Image.Resampling.LANCZOS)))
        sheet = Image.new(
            "L", (max(strip.width for _, strip in strips) + 16, len(strips) * 64), 255
        )
        for i, (_, strip) in enumerate(strips):
            sheet.paste(strip, (8, i * 64 + 8))
        for left, top, right, bottom in find_spans(read_words(sheet), query):
            i = top // 64
            if i >= len(strips) or (bottom - 1) // 64 != i:
                continue
            box, strip = strips[i]
            dx, dy = 8, i * 64 + 8
            if (
                left < dx
                or right > dx + strip.width
                or top < dy
                or bottom > dy + strip.height
            ):
                continue
            sx, sy = (box[2] - box[0]) / strip.width, (box[3] - box[1]) / strip.height
            candidates.append(
                (
                    box[0] + (left - dx) * sx,
                    box[1] + (top - dy) * sy,
                    box[0] + (right - dx) * sx,
                    box[1] + (bottom - dy) * sy,
                )
            )
    return candidates, len(boxes)


def same_span(a, b):
    overlap = max(0, min(a[2], b[2]) - max(a[0], b[0])) * max(
        0, min(a[3], b[3]) - max(a[1], b[1])
    )
    w1, h1, w2, h2 = a[2] - a[0], a[3] - a[1], b[2] - b[0], b[3] - b[1]
    # OCR may include more whitespace in one pass. Require the centers to agree
    # in both axes as well as substantial overlap of the smaller ink region.
    return (
        overlap >= 0.75 * min(w1 * h1, w2 * h2)
        and abs((a[0] + a[2]) - (b[0] + b[2])) <= 0.5 * min(w1, w2)
        and abs((a[1] + a[3]) - (b[1] + b[3])) <= 0.5 * min(h1, h2)
    )


def union_spans(initial, additions):
    out = list(initial)
    for box in additions:
        if not any(same_span(box, other) for other in out):
            out.append(box)
    return out


def normalized_visible_png(path):
    """Read one bounded snapshot. Composite transparency onto the OCR viewer's white canvas."""
    png = bounded_file(path, MAX_PNG_BYTES)
    with Image.open(io.BytesIO(png), formats=["PNG"]) as source:
        if source.is_animated:
            raise ValueError("use a single-frame PNG")
        if max(source.size) > 8192 or source.width * source.height > 10_000_000:
            raise ValueError("use a PNG up to 8192 pixels per side and 10 megapixels")
        transparency = "A" in source.getbands() or "transparency" in source.info
        image = visible_rgb(source)
        if transparency:
            visible_png = io.BytesIO()
            image.save(visible_png, format="PNG")
            return image, visible_png.getvalue()
        return image, png


def locate_file(path, label):
    image, png = normalized_visible_png(path)
    full = list(find_spans(read_words(png), label))
    regions, count = region_spans(image, label)
    boxes = union_spans(full, regions)
    return {
        "coverage": "observed_text_only",
        "region_scan": "skipped_limit" if count is None else "processed",
        "proposals": count,
        "matches": [
            {
                "bounds_xyxy_exclusive": [
                    math.floor(x),
                    math.floor(y),
                    math.ceil(r),
                    math.ceil(b),
                ]
            }
            for x, y, r, b in boxes
        ],
    }


def layout_cases(repo, temporary):
    grounding = runpy.run_path(str(repo / "scripts/benchmark-grounding.py"))
    editor = grounding["editor_cases"](repo)
    for case in grounding["layout_cases"](editor):
        if case["name"] == "editor-two-windows-save":
            continue  # Already present in the literal fixture suite.
        path = temporary / (case["name"] + ".png")
        case["image"].save(path)
        expected = "target" if case["target"] else "refuse"
        yield case["name"], "Save", path, case["target"], expected


def benchmark(repo, samples, suite):
    baseline = runpy.run_path(str(repo / "scripts/benchmark-literal-ocr.py"))
    engine = subprocess.check_output(
        ["tesseract", "--version"], text=True
    ).splitlines()[0]
    print(
        json.dumps(
            {
                "engine": engine,
                "samples": samples,
                "fixture_source": "benchmark-literal-ocr.py"
                if suite == "literal"
                else "benchmark-grounding.py:layout_cases",
                "ocr_threads": 1,
            }
        ),
        flush=True,
    )
    counts = {
        key: {"target": Counter(), "refuse": Counter()}
        for key in ("baseline", "regions", "combined")
    }
    times = {key: [] for key in counts}
    with tempfile.TemporaryDirectory() as temp:
        cases = (
            baseline["cases"](Path(temp))
            if suite == "literal"
            else layout_cases(repo, Path(temp))
        )
        for name, query, path, gold, expected in cases:
            image, png = normalized_visible_png(path)
            trials = []
            for _ in range(samples):
                start = perf_counter()
                full = list(find_spans(read_words(png), query))
                mid = perf_counter()
                regions, count = region_spans(image, query)
                merged = union_spans(full, regions)
                end = perf_counter()
                data = {}
                measurements = [
                    ("baseline", full, mid - start),
                    ("regions", union_spans([], regions), end - mid),
                    ("combined", merged, end - start),
                ]
                for key, spans, seconds in measurements:
                    points = [
                        (math.floor((x + r - 1) / 2), math.floor((y + b - 1) / 2))
                        for x, y, r, b in spans
                    ]
                    outcome = baseline["score"](points, gold)
                    data[key] = {"matches": len(points), "outcome": outcome}
                    times[key].append(1000 * seconds)
                trials.append(data)
            if any(row != trials[0] for row in trials):
                raise RuntimeError(f"inconsistent candidates for {name}")
            for key, measurement in trials[0].items():
                counts[key][expected][measurement["outcome"]] += 1
            print(
                json.dumps(
                    {
                        "case": name,
                        "label": query,
                        "expected": expected,
                        "proposals": count,
                        **trials[0],
                    }
                ),
                flush=True,
            )
    print(
        json.dumps(
            {
                "counts": counts,
                "median_ms": {key: round(median(v), 1) for key, v in times.items()},
                "p95_ms": {
                    key: round(sorted(v)[math.ceil(len(v) * 0.95) - 1], 1)
                    for key, v in times.items()
                },
            }
        )
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repo",
        type=Path,
        default=Path(__file__).resolve().parents[1],
        help="checkout containing the literal OCR benchmark and public fixtures",
    )
    parser.add_argument(
        "--suite",
        choices=["literal", "layouts"],
        default="literal",
        help="public evaluation cases",
    )
    parser.add_argument(
        "--samples", type=int, default=1, help="repetitions per benchmark case"
    )
    parser.add_argument(
        "--image", type=Path, help="analyze one local PNG without reading fixtures"
    )
    parser.add_argument(
        "--label", help="literal, case-sensitive words to locate in --image"
    )
    args = parser.parse_args()
    if (args.image is None) != (args.label is None):
        parser.error("--image and --label must be used together")
    if args.image is not None:
        if (
            not args.label.strip()
            or len(args.label) > 240
            or not args.label.isprintable()
        ):
            parser.error("use 1–240 printable characters for --label")
        try:
            print(json.dumps(locate_file(args.image, args.label)))
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            parser.exit(1, f"OCR failed: {error}\n")
    else:
        if args.samples < 1:
            parser.error("--samples must be positive")
        benchmark(args.repo, args.samples, args.suite)


if __name__ == "__main__":
    main()
