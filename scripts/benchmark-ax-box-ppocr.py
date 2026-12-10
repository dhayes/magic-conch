#!/usr/bin/env python3
"""Check an exact label in supplied PNG rectangles, or benchmark all annotated fixture boxes.

Use --image, --label and one or more --region ID=X,Y,WIDTH,HEIGHT for a local
read-only check. Region IDs default to their one-based argument positions.
Omit all three to run the fixture benchmark with the same recognizer.
"""

import argparse
import hashlib
import io
import json
from pathlib import Path
import re
import runpy
from time import perf_counter

from PIL import Image

import ocr_candidate_boxes as bench
from ocr_candidate_boxes import bounded_file


MANIFEST = bench.ROOT / "docs" / "ppocr-tiny-manifest.json"
MAX_FILE_BYTES = 32 * 1024 * 1024
MAX_IMAGE_EDGE = 8192
MAX_IMAGE_PIXELS = 16 * 1024 * 1024
MAX_REGIONS = 32
MAX_REGION_PIXELS = 1024 * 1024
MAX_TOTAL_REGION_PIXELS = 4 * 1024 * 1024
MODEL_HEIGHT = 48
MAX_MODEL_WIDTH = 2048
REGION_PATTERN = re.compile(
    r"(?:(?P<id>[A-Za-z0-9._-]{1,48})=)?(?P<coords>[0-9]{1,5}(?:,[0-9]{1,5}){3})"
)


def verified_blob(directory, entry):
    # Load and verify the same bytes passed to the runtime to avoid a second pathname lookup.
    data = bounded_file(directory / entry["name"], entry["bytes"])
    if (
        len(data) != entry["bytes"]
        or hashlib.sha256(data).hexdigest() != entry["sha256"]
    ):
        raise ValueError(f"{entry['name']} does not match the pinned official model")
    return data


def check_box(size, box):
    left, top, right, bottom = box
    width, height = right - left, bottom - top
    if not (0 <= left < right <= size[0] and 0 <= top < bottom <= size[1]):
        raise ValueError("each rectangle must be nonempty and inside the image")
    if width * height > MAX_REGION_PIXELS:
        raise ValueError("a rectangle exceeds the one-megapixel crop limit")
    if width * MODEL_HEIGHT > MAX_MODEL_WIDTH * height:
        raise ValueError("a rectangle is too wide for bounded text-line recognition")
    return width * height


def load_recognizer(model_dir):
    """Return predict(RGB image, exclusive box) and setup metadata. Loads fixed local files only."""
    import onnxruntime as ort
    import yaml

    manifest = json.loads(MANIFEST.read_text())
    entries = {item["name"]: item for item in manifest["files"]}
    model = verified_blob(model_dir, entries["inference.onnx"])
    config = yaml.safe_load(verified_blob(model_dir, entries["inference.yml"]))
    shape = next(
        op["RecResizeImg"]["image_shape"]
        for op in config["PreProcess"]["transform_ops"]
        if "RecResizeImg" in op
    )
    if config["Global"]["model_name"] != "PP-OCRv6_tiny_rec" or shape != [
        3,
        MODEL_HEIGHT,
        320,
    ]:
        raise ValueError("unexpected PP-OCRv6 tiny recognition configuration")
    if config["PostProcess"]["name"] != "CTCLabelDecode":
        raise ValueError("unexpected recognition decoder")
    characters = [*config["PostProcess"]["character_dict"], " "]
    stock = runpy.run_path(str(bench.ROOT / "scripts" / "benchmark-scoped-ocr.py"))
    options = ort.SessionOptions()
    options.intra_op_num_threads = 1
    options.inter_op_num_threads = 1
    start = perf_counter()
    session = ort.InferenceSession(model, options, providers=["CPUExecutionProvider"])
    load_ms = 1000 * (perf_counter() - start)
    input_name = session.get_inputs()[0].name

    def predict(image, box):
        check_box(image.size, box)
        tensor = stock["array_for_line"](image, box, MODEL_HEIGHT, 320)
        logits = session.run(None, {input_name: tensor})[0][0]
        return stock["decode_line"](logits, characters)

    return predict, {
        "upstream_commit": manifest["revision"],
        "model_sha256": entries["inference.onnx"]["sha256"],
        "onnxruntime": ort.__version__,
        "device": "CPUExecutionProvider",
        "threads": 1,
        "model_load_ms": round(load_ms, 2),
    }


def recognize(image, regions, query, predict):
    hits = []
    whole_line = []
    wanted = query.split()
    for key, box in regions:
        answer = predict(image, box)
        if answer == query:
            whole_line.append(key)
        words = answer.split()
        if any(
            words[i : i + len(wanted)] == wanted
            for i in range(len(words) - len(wanted) + 1)
        ):
            hits.append(key)
    return hits, whole_line


def parse_regions(values):
    if not 1 <= len(values) <= MAX_REGIONS:
        raise ValueError(f"supply between 1 and {MAX_REGIONS} rectangles")
    seen = set()
    regions = []
    for index, value in enumerate(values, 1):
        match = REGION_PATTERN.fullmatch(value)
        if not match:
            raise ValueError("use [ID=]X,Y,WIDTH,HEIGHT with nonnegative integers")
        key = match["id"] or str(index)
        if key in seen:
            raise ValueError("region IDs must be unique")
        seen.add(key)
        left, top, width, height = map(int, match["coords"].split(","))
        regions.append((key, (left, top, left + width, top + height)))
    return regions


def load_local_png(path, regions):
    data = bounded_file(path, MAX_FILE_BYTES)
    with Image.open(io.BytesIO(data), formats=["PNG"]) as source:
        if (
            max(source.size) > MAX_IMAGE_EDGE
            or source.width * source.height > MAX_IMAGE_PIXELS
        ):
            raise ValueError("the PNG exceeds the permitted image dimensions")
        if getattr(source, "is_animated", False):
            raise ValueError("supply a single-frame PNG")
        if (
            sum(check_box(source.size, box) for _, box in regions)
            > MAX_TOTAL_REGION_PIXELS
        ):
            raise ValueError("the requested rectangles exceed the total pixel limit")
        source.verify()
    with Image.open(io.BytesIO(data), formats=["PNG"]) as source:
        return bench.visible_rgb(source)


def local_result(image_path, region_args, label, model_dir):
    if not label or len(label) > 240 or not label.isprintable() or not label.strip():
        raise ValueError("supply a nonempty printable label of at most 240 characters")
    regions = parse_regions(region_args)
    image = load_local_png(image_path, regions)
    predict, _ = load_recognizer(model_dir)
    hits, _ = recognize(image, regions, label, predict)
    if not hits:
        status = "no_match"
    elif len(hits) == 1:
        status = "one"
    else:
        status = "multiple"
    return {"status": status, "matching_region_ids": hits}


def benchmark(model_dir, samples):
    if samples < 1:
        raise ValueError("--samples must be positive")
    selected, excluded = bench.fixtures()
    predict, setup = load_recognizer(model_dir)
    bench.emit(
        {
            "experiment": "annotation_candidate_bounds_ppocr",
            **setup,
            "samples": samples,
            "literal_cases": len(selected),
            "excluded_without_literal_query": excluded,
            "annotations_sha256": bench.sha256(bench.ANNOTATIONS),
        }
    )
    rows = []
    all_times = []
    for case, query in selected:
        predictions = []
        times = []
        for _ in range(samples):
            start = perf_counter()
            with Image.open(bench.FIXTURES / case["image"]) as source:
                image = bench.visible_rgb(source)
                regions = bench.ordered_boxes(case["boxes"], image.size)
                hits, whole = recognize(image, regions, query, predict)
            times.append(1000 * (perf_counter() - start))
            predictions.append((sorted(hits), sorted(whole)))
        if any(result != predictions[0] for result in predictions):
            raise ValueError(f"nondeterministic output for {case['name']}")
        hits, whole = predictions[0]
        row = bench.case_result(case, query, hits, times)
        row["whole_line_outcome"] = bench.outcome(whole, case["target"])
        all_times.extend(times)
        rows.append(row)
        bench.emit(row)
    result = bench.summary(rows, all_times)
    result["whole_line"] = bench.counts(rows, "whole_line_outcome")
    result["forward_passes"] = samples * result["boxes_total"]
    bench.emit(result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--weights",
        type=Path,
        required=True,
        help="directory with the pinned inference.onnx and inference.yml",
    )
    parser.add_argument("--image", type=Path, help="explicit local single-frame PNG")
    parser.add_argument("--region", action="append", default=[], metavar="[ID=]X,Y,W,H")
    parser.add_argument("--label", help="literal words to check, case-sensitive")
    parser.add_argument(
        "--samples", type=int, help="benchmark repetitions per case (default 3)"
    )
    args = parser.parse_args()
    try:
        if args.image is not None:
            if args.samples is not None:
                parser.error("--samples applies only to the fixture benchmark")
            bench.emit(local_result(args.image, args.region, args.label, args.weights))
        elif args.label is not None or args.region:
            parser.error("--label and --region require --image")
        else:
            benchmark(args.weights, 3 if args.samples is None else args.samples)
    except (OSError, ValueError, Image.DecompressionBombError, SyntaxError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
