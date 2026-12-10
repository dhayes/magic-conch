#!/usr/bin/env python3
"""Measure PP-OCRv6 tiny recognition on known fixture text-line bounds.

Requires Pillow, PyYAML, NumPy, ONNX Runtime, and the official model files.
The pilot measures recognition given a crop, independently of finding the crop.
"""

import argparse
from hashlib import file_digest
import json
import math
from pathlib import Path
from statistics import median
from time import perf_counter

import numpy as np
import onnxruntime as ort
from PIL import Image
import yaml


ROOT = Path(__file__).resolve().parents[1]
LINES = {
    "editor-button": ("fixtures/test-editor.png", (90, 204, 140, 226), "Save"),
    "export-filename": ("fixtures/screenshots/gimp-export-dialog.png", (263, 35, 345, 57), "Wilber.png"),
    "export-folder": ("fixtures/screenshots/gimp-export-dialog.png", (225, 156, 315, 178), "Screenshots"),
    "levels-number": ("fixtures/screenshots/gimp-levels-dialog.png", (306, 409, 345, 435), "1.00"),
    "player-volume": ("fixtures/screenshots/vlc-classic-player.png", (744, 526, 776, 540), "100%"),
    "cyberduck-search": ("fixtures/screenshots/macos-cyberduck.png", (1507, 72, 1587, 99), "Search"),
}


def array_for_line(image, box, height, min_width):
    crop = image.crop(box)
    width = math.ceil(crop.width * height / crop.height)
    resized = crop.resize((width, height), Image.Resampling.BILINEAR)
    bgr = np.asarray(resized, dtype=np.float32)[:, :, ::-1]
    normalized = bgr.transpose(2, 0, 1) / 127.5 - 1
    batch = np.zeros((1, 3, height, max(width, min_width)), dtype=np.float32)
    batch[0, :, :, :width] = normalized
    return batch


def decode_line(scores, characters):
    if scores.shape[1] != len(characters) + 1:
        raise ValueError("model output does not match the CTC vocabulary")
    result = []
    previous = 0
    for index in scores.argmax(axis=1):
        if index and index != previous:
            result.append(characters[index - 1])
        previous = index
    return "".join(result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model_dir", type=Path, help="directory with inference.onnx and inference.yml")
    parser.add_argument("--samples", type=int, default=3)
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("specify a positive sample count")

    model = args.model_dir / "inference.onnx"
    with model.open("rb") as data:
        digest = file_digest(data, "sha256").hexdigest()
    config = yaml.safe_load((args.model_dir / "inference.yml").read_text())
    if config["Global"]["model_name"] != "PP-OCRv6_tiny_rec" or config["PostProcess"]["name"] != "CTCLabelDecode":
        parser.error("specify the official PP-OCRv6 tiny recognition model directory")
    _, height, width = next(op["RecResizeImg"]["image_shape"] for op in config["PreProcess"]["transform_ops"]
                            if "RecResizeImg" in op)
    characters = [*config["PostProcess"]["character_dict"], " "]
    options = ort.SessionOptions()
    options.intra_op_num_threads = 1
    start = perf_counter()
    session = ort.InferenceSession(model, options, providers=["CPUExecutionProvider"])
    load_ms = (perf_counter() - start) * 1000
    print(json.dumps({"type": "setup", "model": config["Global"]["model_name"], "sha256": digest,
                      "onnxruntime": ort.__version__, "threads": 1, "load_ms": round(load_ms, 3)}))

    input_name = session.get_inputs()[0].name
    rows = []
    for sample in range(args.samples):
        for name, (fixture, box, expected) in LINES.items():
            with Image.open(ROOT / fixture) as source:
                image = source.convert("RGB")
            start = perf_counter()
            tensor = array_for_line(image, box, height, width)
            scores = session.run(None, {input_name: tensor})[0][0]
            answer = decode_line(scores, characters)
            row = {"type": "sample", "fixture": name, "sample": sample + 1, "bounds": box,
                   "cold": not rows, "elapsed_ms": round((perf_counter() - start) * 1000, 3),
                   "expected": expected, "recognized": answer, "matched": answer == expected}
            rows.append(row)
            print(json.dumps(row))
    print(json.dumps({"type": "summary", "matched": sum(row["matched"] for row in rows),
                      "samples": len(rows), "cold_ms": round(load_ms + rows[0]["elapsed_ms"], 3),
                      "median_warm_ms": median(row["elapsed_ms"] for row in rows[1:])}))


if __name__ == "__main__":
    main()
