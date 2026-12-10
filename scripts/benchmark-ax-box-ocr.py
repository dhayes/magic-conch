#!/usr/bin/env python3
"""Compare exact OCR labels using a contact sheet of all annotated candidates per screenshot."""

import argparse
import csv
import io
import json
import os
from statistics import median
import subprocess
from time import perf_counter

from PIL import Image, ImageOps

import ocr_candidate_boxes as bench


def contact_sheet(source, boxes):
    cells = []
    for key, box in bench.ordered_boxes(boxes, source.size):
        tile = source.crop(box).convert("L")
        border = [
            tile.getpixel((x, y))
            for x in range(tile.width)
            for y in (0, tile.height - 1)
        ]
        border += [
            tile.getpixel((x, y))
            for y in range(tile.height)
            for x in (0, tile.width - 1)
        ]
        if median(border) < 128:
            tile = ImageOps.invert(tile)
        tile = tile.resize((tile.width * 3, tile.height * 3), Image.Resampling.LANCZOS)
        cells.append((key, tile))

    margin = 24
    width = max(tile.width for _, tile in cells) + 2 * margin
    height = sum(tile.height + 2 * margin for _, tile in cells)
    sheet = Image.new("L", (width, height), "white")
    top = 0
    regions = []
    for key, tile in cells:
        top += margin
        sheet.paste(tile, (margin, top))
        regions.append((key, margin, top, margin + tile.width, top + tile.height))
        top += tile.height + margin
    return sheet, regions


def matched_controls(tsv, regions, query):
    lines = {}
    for word in csv.DictReader(
        io.StringIO(tsv), delimiter="\t", quoting=csv.QUOTE_NONE
    ):
        if word["level"] != "5" or not word["text"]:
            continue
        x, y = int(word["left"]), int(word["top"])
        right, bottom = x + int(word["width"]), y + int(word["height"])
        key = next(
            (
                key
                for key, x0, y0, x1, y1 in regions
                if x0 <= x and y0 <= y and right <= x1 and bottom <= y1
            ),
            None,
        )
        line = tuple(word[k] for k in ("page_num", "block_num", "par_num", "line_num"))
        # Words crossing the gutter stay as barriers between neighboring words.
        lines.setdefault(line, []).append((key, word["text"]))

    wanted = query.split()
    hits = set()
    for words in lines.values():
        for start in range(len(words) - len(wanted) + 1):
            span = words[start : start + len(wanted)]
            key = span[0][0]
            if key is not None and all(item[0] == key for item in span):
                if [item[1] for item in span] == wanted:
                    hits.add(key)
    return sorted(hits)


def recognize(source, boxes, query, env):
    sheet, regions = contact_sheet(source, boxes)
    image = io.BytesIO()
    sheet.save(image, format="PNG")
    tsv = subprocess.run(
        ["tesseract", "stdin", "stdout", "-l", "eng", "--psm", "6", "tsv"],
        input=image.getvalue(),
        capture_output=True,
        check=True,
        env=env,
        timeout=30,
    )
    return matched_controls(tsv.stdout.decode(), regions, query)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=3)
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be positive")
    selected, excluded = bench.fixtures()
    old_rows = [
        json.loads(line) for line in bench.FULL_FRAME_RESULTS.read_text().splitlines()
    ]
    baseline = {row["case"]: row for row in old_rows if "case" in row}
    env = {**os.environ, "OMP_THREAD_LIMIT": "1"}
    bench.emit(
        {
            "experiment": "annotation_candidate_bounds",
            "engine": subprocess.check_output(
                ["tesseract", "--version"], text=True
            ).splitlines()[0],
            "samples": args.samples,
            "language": "eng",
            "psm": 6,
            "scale": 3,
            "threads": 1,
            "literal_cases": len(selected),
            "excluded_without_literal_query": excluded,
            "annotations_sha256": bench.sha256(bench.ANNOTATIONS),
            "baseline_sha256": bench.sha256(bench.FULL_FRAME_RESULTS),
        }
    )
    rows = []
    all_times = []
    for case, query in selected:
        predictions = []
        times = []
        for _ in range(args.samples):
            start = perf_counter()
            with Image.open(bench.FIXTURES / case["image"]) as source:
                hits = recognize(bench.visible_rgb(source), case["boxes"], query, env)
            times.append((perf_counter() - start) * 1000)
            predictions.append(hits)
        if any(result != predictions[0] for result in predictions):
            raise ValueError(f"nondeterministic output for {case['name']}")
        row = bench.case_result(case, query, predictions[0], times)
        base = baseline[row["case"]]
        if base["label"] != query:
            raise ValueError("baseline changed its query")
        row["baseline"] = {
            field: base[field] for field in ("outcome", "matches", "median_ms")
        }
        all_times.extend(times)
        rows.append(row)
        bench.emit(row)
    result = bench.summary(rows, all_times)
    result["ocr_calls"] = len(all_times)
    result["full_frame_median_of_case_medians_ms"] = median(
        row["baseline"]["median_ms"] for row in rows
    )
    bench.emit(result)


if __name__ == "__main__":
    main()
