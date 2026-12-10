#!/usr/bin/env python3
"""Compare a local PP-OCRv6 recognizer on pixel proposals with full-frame Tesseract.

Uses the 37 public literal-query cases. Bounds are source-image coordinates. A PP
match refers to the entire proposal, not to the location of a particular word.
This benchmark does not download weights, capture a screen, or dispatch input.
"""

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

from PIL import Image

SCRIPTS = Path(__file__).resolve().parent


def same_region(a, b):
    if a == b:
        return True
    intersection = max(0, min(a[2], b[2]) - max(a[0], b[0])) * max(
        0, min(a[3], b[3]) - max(a[1], b[1])
    )
    area_a = (a[2] - a[0]) * (a[3] - a[1])
    area_b = (b[2] - b[0]) * (b[3] - b[1])
    return intersection >= 0.9 * (area_a + area_b - intersection)


def distinct_hits(hits):
    # Collapse only near-identical boxes. Each member must agree with every
    # other member, so a chain of overlapping controls cannot fuse two labels.
    groups = []
    for box, occurrences in sorted(hits):
        for group in groups:
            if all(same_region(box, other) for other, _ in group):
                group.append((box, occurrences))
                break
        else:
            groups.append([(box, occurrences)])
    return [(g[0][0], max(count for _, count in g)) for g in groups]


def pixel_predictions(image, query, propose, predict):
    boxes = propose(image.convert("L"))
    if boxes is None:
        raise ValueError("region proposal limit exceeded; cannot claim full evaluation")
    return recognize_boxes(image, query, boxes, predict)


def recognize_boxes(image, query, boxes, predict):
    words = query.split()
    word_hits, line_hits = [], []
    for box in boxes:
        tokens = predict(image, box).split()
        count = sum(
            tokens[i : i + len(words)] == words
            for i in range(len(tokens) - len(words) + 1)
        )
        if count:
            word_hits.append((box, count))
        if tokens == words:
            line_hits.append((box, 1))
    return len(boxes), distinct_hits(word_hits), distinct_hits(line_hits)


def locate_image(path, query, match_mode, propose, predict, ppocr, fallback=None):
    image = ppocr["load_local_png"](path, [])
    result = {
        "coverage": "observed_text_only",
        "match_mode": match_mode,
        "source": "ppocr_pixel_regions",
        "fallback_used": False,
        "bounds_semantics": "whole_pixel_proposal_xyxy_exclusive",
        "eligible_for_input": False,
        "matches": [],
        "proposals": None,
    }
    if image.width * image.height > 10_000_000:
        return {
            **result,
            "status": "skipped_limit",
            "reason": "region scan exceeds 10 megapixels",
        }
    boxes = propose(image.convert("L"))
    if boxes is None:
        return {
            **result,
            "status": "skipped_limit",
            "reason": "proposal budget exceeded",
        }
    result["proposals"] = len(boxes)
    try:
        total_pixels = sum(ppocr["check_box"](image.size, box) for box in boxes)
    except ValueError as error:
        return {**result, "status": "skipped_limit", "reason": str(error)}
    if total_pixels > ppocr["MAX_TOTAL_REGION_PIXELS"]:
        return {
            **result,
            "status": "skipped_limit",
            "reason": "total crop pixel budget exceeded",
        }
    _, words, lines = recognize_boxes(image, query, boxes, predict)
    hits = lines if match_mode == "line" else words
    if not hits and fallback is not None:
        # Keep the same decoded visible frame even if the user's file changes.
        hits = [(box, 1) for box in fallback(image, query)]
        result.update(
            source="tesseract_full_frame",
            fallback_used=True,
            match_mode="words",
            bounds_semantics="recognized_word_span_xyxy_exclusive",
        )
    result["matches"] = [{"bounds": box, "occurrences": count} for box, count in hits]
    occurrences = sum(count for _, count in hits)
    if occurrences == 0:
        result["status"] = "no_match_observed"
    elif occurrences == 1:
        result["status"] = "one_hint"
    else:
        result["status"] = "ambiguous"
    return result


def scored(hits, gold, score):
    # Repeated recognized words inside one proposal have no individual bounds.
    if any(n > 1 for _, n in hits):
        outcome = "ambiguous"
    else:
        points = [((a + c - 1) // 2, (b + d - 1) // 2) for (a, b, c, d), _ in hits]
        outcome = score(points, gold)
    return {
        "outcome": outcome,
        "matches": [{"bounds": box, "occurrences": n} for box, n in hits],
    }


def measure_fallback(literal, locate, samples):
    counts = {"target": Counter(), "refuse": Counter()}
    timings = []
    fallback_count = 0
    with tempfile.TemporaryDirectory() as directory:
        for name, query, path, gold, expected in literal["cases"](Path(directory)):
            times = []
            previous = None
            for _ in range(samples):
                start = perf_counter()
                result = locate(path, query)
                times.append(round((perf_counter() - start) * 1000, 2))
                if previous is not None and previous != result:
                    raise ValueError(f"non-reproducible output for {name}")
                previous = result
            hits = [(hit["bounds"], hit["occurrences"]) for hit in result["matches"]]
            outcome = scored(hits, gold, literal["score"])["outcome"]
            if result["status"] == "skipped_limit":
                outcome = "skipped_limit"
            counts[expected][outcome] += 1
            fallback_count += result["fallback_used"]
            timings.append(median(times))
            print(
                json.dumps(
                    {
                        "case": name,
                        "query": query,
                        "expected": expected,
                        "result": result,
                        "outcome": outcome,
                        "pipeline_ms": times,
                    }
                ),
                flush=True,
            )
    timings.sort()
    print(
        json.dumps(
            {
                "type": "summary",
                "cases": len(timings),
                "fallback_cases_per_pass": fallback_count,
                "counts": counts,
                "case_median_latency_ms": {
                    "median": median(timings),
                    "p95": timings[math.ceil(0.95 * len(timings)) - 1],
                },
                "actions": 0,
            }
        )
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--weights", type=Path, required=True)
    parser.add_argument("--samples", type=int, default=3, choices=range(1, 6))
    parser.add_argument("--image", type=Path, help="inspect one local single-frame PNG")
    parser.add_argument(
        "--label", help="case-sensitive literal label to look for in --image"
    )
    parser.add_argument(
        "--match",
        choices=("line", "words"),
        default="line",
        help="for --image, match a whole line (default) or consecutive whole words",
    )
    parser.add_argument(
        "--fallback-tesseract",
        action="store_true",
        help="search the full visible image for whole words only after no PP-OCR match",
    )
    args = parser.parse_args()
    if (args.image is None) != (args.label is None):
        parser.error("--image and --label must be used together")
    if args.label is not None and (
        not args.label.split() or not args.label.isprintable() or len(args.label) > 240
    ):
        parser.error(
            "--label requires 1–240 printable characters and at least one word"
        )
    literal = runpy.run_path(str(SCRIPTS / "benchmark-literal-ocr.py"))
    regions = runpy.run_path(str(SCRIPTS / "benchmark-region-ocr.py"))
    ppocr = runpy.run_path(str(SCRIPTS / "benchmark-ax-box-ppocr.py"))
    try:
        predict, metadata = ppocr["load_recognizer"](args.weights)

        def tesseract_spans(image, query):
            return regions["find_spans"](regions["read_words"](image), query)

        def locate(path, query):
            fallback = tesseract_spans if args.fallback_tesseract else None
            return locate_image(
                path, query, args.match, regions["rectangles"], predict, ppocr, fallback
            )

        if args.image is not None:
            print(json.dumps(locate(args.image, args.label)))
            return
        if args.fallback_tesseract:
            print(
                json.dumps(
                    {
                        "type": "setup",
                        "pipeline": "ppocr_then_tesseract_on_miss",
                        "ppocr_match": args.match,
                        "samples": args.samples,
                        "model": metadata,
                        "canvas": "white",
                        "actions": 0,
                    }
                ),
                flush=True,
            )
            measure_fallback(literal, locate, args.samples)
            return
    except (
        OSError,
        ValueError,
        subprocess.SubprocessError,
        Image.DecompressionBombError,
    ) as error:
        parser.exit(1, f"OCR failed: {error}\n")
    print(
        json.dumps(
            {
                "type": "setup",
                "samples": args.samples,
                "model": metadata,
                "canvas": "white",
                "region_bounds": "xyxy_exclusive",
                "actions": 0,
            }
        ),
        flush=True,
    )
    results = []
    with tempfile.TemporaryDirectory() as directory:
        for name, query, path, gold, expected in literal["cases"](Path(directory)):
            pp_times, tess_times = [], []
            previous = None
            for _ in range(args.samples):
                start = perf_counter()
                image, visible_png = regions["normalized_visible_png"](path)
                preparation = perf_counter() - start
                count, words, lines = pixel_predictions(
                    image, query, regions["rectangles"], predict
                )
                pp_times.append((perf_counter() - start) * 1000)
                start = perf_counter()
                text_hits = [
                    (box, 1)
                    for box in regions["find_spans"](
                        regions["read_words"](visible_png), query
                    )
                ]
                tess_times.append((preparation + perf_counter() - start) * 1000)
                outputs = (count, words, lines, text_hits)
                if previous is not None and previous != outputs:
                    raise ValueError(f"non-reproducible output for {name}")
                previous = outputs
            row = {
                "case": name,
                "query": query,
                "expected": expected,
                "regions": count,
                "pp_words": scored(words, gold, literal["score"]),
                "pp_lines": scored(lines, gold, literal["score"]),
                "tesseract": scored(text_hits, gold, literal["score"]),
                "pp_ms": [round(t, 2) for t in pp_times],
                "tesseract_ms": [round(t, 2) for t in tess_times],
            }
            results.append(row)
            print(json.dumps(row), flush=True)
    counts = {
        engine: {
            kind: Counter(
                r[engine]["outcome"] for r in results if r["expected"] == kind
            )
            for kind in ("target", "refuse")
        }
        for engine in ("pp_words", "pp_lines", "tesseract")
    }
    times = {}
    for key in ("pp_ms", "tesseract_ms"):
        case_medians = sorted(median(r[key]) for r in results)
        times[key] = {
            "median": round(median(case_medians), 2),
            "p95": round(case_medians[math.ceil(0.95 * len(case_medians)) - 1], 2),
        }
    print(
        json.dumps(
            {
                "type": "summary",
                "cases": len(results),
                "regions_per_pass": sum(r["regions"] for r in results),
                "counts": counts,
                "case_median_latency_ms": times,
                "actions": 0,
            }
        )
    )


if __name__ == "__main__":
    main()
