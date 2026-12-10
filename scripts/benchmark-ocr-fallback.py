#!/usr/bin/env python3
"""Measure eager and conditional OCR on the same saved public fixture frames."""

import argparse
from collections import Counter
import json
import math
from pathlib import Path
import runpy
from statistics import median
import subprocess
import tempfile
from time import perf_counter

HERE = Path(__file__).resolve().parent
REGION = runpy.run_path(str(HERE / "benchmark-region-ocr.py"))
LITERAL = runpy.run_path(str(HERE / "benchmark-literal-ocr.py"))
POLICIES = ("combined", "full_first", "regions_first")


def observe(path, label, policy):
    # Each timed request reads a fresh, visible snapshot using the public file path.
    image, png = REGION["normalized_visible_png"](path)
    order = ("regions", "full") if policy == "regions_first" else ("full", "regions")
    boxes = []
    calls = 0
    for stage in order:
        if stage == "full":
            spans = list(REGION["find_spans"](REGION["read_words"](png), label))
            calls += 1
        else:
            spans, proposals = REGION["region_spans"](image, label)
            calls += math.ceil((proposals or 0) / 48)
        # Match the combined observer's deduplication: retain all whole-frame spans.
        if stage == "full" and not boxes:
            boxes = spans
        else:
            boxes = REGION["union_spans"](boxes, spans)
        if boxes and policy != "combined":
            return boxes, calls, stage == order[1]
    return boxes, calls, True


def run(samples):
    engine = subprocess.check_output(
        ["tesseract", "--version"], text=True
    ).splitlines()[0]
    print(
        json.dumps(
            {
                "engine": engine,
                "language": "eng",
                "psm": 11,
                "ocr_threads": 1,
                "samples": samples,
                "policy_order": "rotate by case + repetition",
            }
        ),
        flush=True,
    )
    by_policy = {
        p: {
            "time": [],
            "fallback_cases": 0,
            "calls": 0,
            "cases_with_missing_occurrences": 0,
            "missed_occurrences": 0,
            "target": Counter(),
            "refuse": Counter(),
        }
        for p in POLICIES
    }
    with tempfile.TemporaryDirectory() as temp:
        for index, (case, label, path, gold, expected) in enumerate(
            LITERAL["cases"](Path(temp))
        ):
            seen = {}
            rows = {}
            for repeat in range(samples):
                offset = (index + repeat) % len(POLICIES)
                for policy in POLICIES[offset:] + POLICIES[:offset]:
                    start = perf_counter()
                    boxes, calls, both = observe(path, label, policy)
                    wall_ms = (perf_counter() - start) * 1000
                    if policy in seen and seen[policy] != boxes:
                        raise RuntimeError(
                            f"{case}: inconsistent observations for {policy}"
                        )
                    seen[policy] = boxes
                    points = [
                        (math.floor((x + r - 1) / 2), math.floor((y + b - 1) / 2))
                        for x, y, r, b in boxes
                    ]
                    entry = rows.setdefault(
                        policy,
                        {
                            "matches": len(boxes),
                            "outcome": LITERAL["score"](points, gold),
                            "both_stages": both,
                            "calls_per_trial": calls,
                            "wall_ms": [],
                        },
                    )
                    entry["wall_ms"].append(round(wall_ms, 1))
                    by_policy[policy]["time"].append(wall_ms)
                    by_policy[policy]["calls"] += calls
            for policy, entry in rows.items():
                missing = sum(
                    not any(REGION["same_span"](x, y) for y in seen[policy])
                    for x in seen["combined"]
                )
                entry["missing_vs_combined"] = missing
                summary = by_policy[policy]
                summary[expected][entry["outcome"]] += 1
                summary["fallback_cases"] += int(entry["both_stages"])
                summary["cases_with_missing_occurrences"] += int(missing > 0)
                summary["missed_occurrences"] += missing
            print(
                json.dumps(
                    {"case": case, "label": label, "expected": expected, **rows}
                ),
                flush=True,
            )
    for summary in by_policy.values():
        times = sorted(summary.pop("time"))
        summary["median_ms"] = round(median(times), 1)
        summary["p95_ms"] = round(times[math.ceil(0.95 * len(times)) - 1], 1)
    print(json.dumps({"summary": by_policy}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--samples",
        type=int,
        default=3,
        help="independent observations per policy and case",
    )
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be positive")
    run(args.samples)
