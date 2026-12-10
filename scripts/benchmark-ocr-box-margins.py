#!/usr/bin/env python3
"""Measure sensitivity to a fixed two-pixel error on all supplied box edges."""

import argparse
from collections import Counter
import json
from pathlib import Path
import runpy

from PIL import Image

import ocr_candidate_boxes as bench


def resized_regions(regions, size, margin):
    width, height = size
    for key, (x0, y0, x1, y1) in regions:
        box = (
            max(0, x0 - margin),
            max(0, y0 - margin),
            min(width, x1 + margin),
            min(height, y1 + margin),
        )
        if box[0] >= box[2] or box[1] >= box[3]:
            raise ValueError(f"{key} vanished under the perturbation")
        yield key, box


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--weights", type=Path, required=True)
    args = parser.parse_args()
    ocr = runpy.run_path(str(Path(__file__).with_name("benchmark-ax-box-ppocr.py")))
    predict, setup = ocr["load_recognizer"](args.weights)
    margins = (-2, 0, 2)
    counts = {m: {"target": Counter(), "refuse": Counter()} for m in margins}
    print(
        json.dumps(
            {"type": "run", "margins": margins, "revision": setup["upstream_commit"]}
        )
    )
    for case, query in bench.fixtures()[0]:
        with Image.open(bench.FIXTURES / case["image"]) as source:
            image = bench.visible_rgb(source)
        regions = list(bench.ordered_boxes(case["boxes"], image.size))
        matches = {}
        for margin in margins:
            changed = resized_regions(regions, image.size, margin)
            hits, _ = ocr["recognize"](image, changed, query, predict)
            matches[margin] = sorted(hits)
        kind = "refuse" if case["target"] is None else "target"
        for margin, hits in matches.items():
            counts[margin][kind][bench.outcome(hits, case["target"])] += 1
        print(
            json.dumps(
                {"case": case["name"], "expected": case["target"], "hits": matches}
            )
        )
    print(json.dumps({"type": "summary", "counts": counts}))


if __name__ == "__main__":
    main()
