"""Common fixture and evaluation protocol for the two candidate-box OCR experiments."""

from collections import Counter
import hashlib
import json
import math
import os
from pathlib import Path
import runpy
import stat
from statistics import median

from PIL import Image


ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "fixtures" / "screenshots"
ANNOTATIONS = FIXTURES / "cases.json"
FULL_FRAME_RESULTS = ROOT / "docs" / "literal-ocr-results.ndjson"


def bounded_file(path, limit):
    def open_nonblocking(name, flags):
        return os.open(name, flags | getattr(os, "O_NONBLOCK", 0))

    with open(path, "rb", opener=open_nonblocking) as stream:
        metadata = os.fstat(stream.fileno())
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_size > limit:
            raise ValueError(
                f"{path.name} must be a regular file of at most {limit} bytes"
            )
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError(f"{path.name} exceeds {limit} bytes")
    return data


def visible_rgb(source):
    """Render a freshly opened PNG on white, including palette transparency."""
    if "transparency" in source.info and source.mode != "P":
        # Reduced-depth grayscale and RGB conversions can lose the original color key.
        stream = source.fp
        position = stream.tell()
        stream.seek(0)
        header = stream.read(25)
        stream.seek(position)
        if header[12:16] != b"IHDR" or header[24:25] != b"\x08":
            raise ValueError(
                "use an 8-bit PNG for grayscale or RGB color-key transparency"
            )
    if "A" in source.getbands() or "transparency" in source.info:
        rgba = source.convert("RGBA")
        background = Image.new("RGB", source.size, "white")
        background.paste(rgba, mask=rgba.getchannel("A"))
        return background
    return source.convert("RGB")


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def fixtures():
    annotations = json.loads(ANNOTATIONS.read_text())
    labels = runpy.run_path(str(ROOT / "scripts" / "benchmark-literal-ocr.py"))[
        "LABELS"
    ]
    selected = [
        (case, labels[case["name"]]) for case in annotations if case["name"] in labels
    ]
    excluded = [case["name"] for case in annotations if case["name"] not in labels]
    if len(selected) != len(labels):
        raise ValueError("the label list and screenshot annotations do not agree")
    return selected, excluded


def ordered_boxes(boxes, size):
    """The recognizers receive every rectangle, ordered by position. Coordinates are inclusive."""
    width, height = size

    def spatial_order(item):
        key, (left, top, right, bottom) = item
        return top, left, bottom, right, key

    for key, (left, top, right, bottom) in sorted(boxes.items(), key=spatial_order):
        if not (0 <= left <= right < width and 0 <= top <= bottom < height):
            raise ValueError(f"invalid annotated rectangle {key}")
        yield key, (left, top, right + 1, bottom + 1)


def outcome(hits, gold):
    """Use ground truth only after recognition. Multiple hits always remain ambiguous."""
    if not hits:
        return "not_found"
    if len(hits) > 1:
        return "ambiguous"
    if gold is None:
        return "candidate_on_refusal"
    if hits[0] == str(gold):
        return "correct"
    return "wrong_location"


def case_result(case, query, hits, times):
    gold = case["target"]
    return {
        "case": case["name"],
        "image": case["image"],
        "label": query,
        "candidates": len(case["boxes"]),
        "expected": "target" if gold is not None else "refuse",
        "reason": case.get("expected_reason"),
        "matched_ids": hits,
        "outcome": outcome(hits, gold),
        "eligible_for_input": False,
        "state_evidence": "unavailable",
        "times_ms": [round(t, 2) for t in times],
        "median_ms": round(median(times), 2),
    }


def counts(rows, column="outcome"):
    result = {}
    for row in rows:
        result.setdefault(row["expected"], Counter())[row[column]] += 1
    return result


def summary(rows, times):
    times = sorted(times)
    return {
        "summary": counts(rows),
        "one_box": counts([row for row in rows if row["candidates"] == 1]),
        "multiple_boxes": counts([row for row in rows if row["candidates"] > 1]),
        "boxes_total": sum(row["candidates"] for row in rows),
        "case_runs": len(times),
        "median_ms": round(median(times), 2),
        "p95_ms": round(times[math.ceil(0.95 * len(times)) - 1], 2),
        "action_eligible_cases": 0,
    }


def emit(record):
    print(json.dumps(record), flush=True)
