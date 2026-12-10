#!/usr/bin/env python3
"""Measure MobileCLIP2-S0 classification of supplied thumbnail rectangles.

The four public TorchVision sample photos are assembled into a fixture grid.
The benchmark grades top-label matches and selection of the second dog in visual
order. It uses the OpenCLIP ONNX export and requires its tokenizer.
"""

import argparse
from hashlib import file_digest
import json
from pathlib import Path
from statistics import median
from time import perf_counter

import numpy as np
import onnxruntime as ort
from PIL import Image, ImageOps
from tokenizers import Tokenizer


PHOTOS = (("astronaut.jpg", "person"), ("dog1.jpg", "dog"),
          ("leaning_tower.jpg", "building"), ("dog2.jpg", "dog"))
CLASSES = ("person", "dog", "building")


def session(path, threads):
    options = ort.SessionOptions()
    options.intra_op_num_threads = threads
    return ort.InferenceSession(path, options, providers=["CPUExecutionProvider"])


def unit_vectors(features):
    return features / np.linalg.norm(features, axis=-1, keepdims=True)


def text_embeddings(model_dir, threads, context_length, pad_id):
    tokenizer = Tokenizer.from_file(str(model_dir / "tokenizer.json"))
    tokenizer.enable_padding(length=context_length, pad_id=pad_id)
    encoded = tokenizer.encode_batch([f"a photo of a {label}" for label in CLASSES])
    inputs = np.array([line.ids for line in encoded], dtype=np.int64)
    encoder = session(model_dir / "text.onnx", threads)
    features = encoder.run(None, {encoder.get_inputs()[0].name: inputs})[0]
    return unit_vectors(features)


def fixture_grid(photo_dir, edge):
    gutter = 12
    grid = Image.new("RGB", (edge * 2 + gutter * 3, edge * 2 + gutter * 3), "#fcfcfc")
    candidates = []
    for index, (filename, label) in enumerate(PHOTOS):
        y, x = divmod(index, 2)
        left = gutter + x * (edge + gutter)
        top = gutter + y * (edge + gutter)
        bounds = left, top, left + edge, top + edge
        with Image.open(photo_dir / filename) as photo:
            grid.paste(ImageOps.fit(photo.convert("RGB"), (edge, edge)), (left, top))
        candidates.append((filename, label, bounds))
    return grid, list(reversed(candidates))


def classify(encoder, grid, candidates, labels, resolution):
    batches = []
    for _, _, bounds in candidates:
        crop = grid.crop(bounds).resize((resolution, resolution), Image.Resampling.BILINEAR)
        batches.append(np.asarray(crop, dtype=np.float32).transpose(2, 0, 1) / 255)
    features = encoder.run(None, {encoder.get_inputs()[0].name: np.stack(batches)})[0]
    predictions = (unit_vectors(features) @ labels.T).argmax(axis=1)
    rows = [(filename, expected, CLASSES[predicted], bounds)
            for (filename, expected, bounds), predicted in zip(candidates, predictions, strict=True)]
    return sorted(rows, key=lambda row: (row[3][1], row[3][0]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model_dir", type=Path, help="directory with ONNX models and tokenizer")
    parser.add_argument("photo_dir", type=Path, help="directory with the four TorchVision photos")
    parser.add_argument("--samples", type=int, default=3)
    parser.add_argument("--threads", type=int, default=2)
    args = parser.parse_args()
    if args.samples < 1 or args.threads < 1:
        parser.error("specify positive sample and thread counts")

    config = json.loads((args.model_dir / "open_clip_config.json").read_text())
    model = json.loads((args.model_dir / "model_config.json").read_text())
    context_length = config["model_cfg"]["text_cfg"]["context_length"]
    resolution = config["model_cfg"]["vision_cfg"]["image_size"]
    start = perf_counter()
    labels = text_embeddings(args.model_dir, args.threads, context_length, model["pad_id"])
    encoder = session(args.model_dir / "visual.onnx", args.threads)
    load_ms = (perf_counter() - start) * 1000
    checksums = {}
    for name in ("text.onnx", "text.onnx.data", "visual.onnx", "visual.onnx.data", "tokenizer.json"):
        with (args.model_dir / name).open("rb") as data:
            checksums[name] = file_digest(data, "sha256").hexdigest()
    print(json.dumps({"type": "setup", "model": "MobileCLIP2-S0", "sha256": checksums,
                      "onnxruntime": ort.__version__, "threads": args.threads, "load_ms": round(load_ms, 3)}))
    rows = []
    for edge in (96, 160):
        grid, candidates = fixture_grid(args.photo_dir, edge)
        for index in range(args.samples):
            start = perf_counter()
            predictions = classify(encoder, grid, candidates, labels, resolution)
            dogs = [filename for filename, _, label, _ in predictions if label == "dog"]
            row = {"type": "sample", "edge": edge, "sample": index + 1, "cold": not rows,
                   "elapsed_ms": round((perf_counter() - start) * 1000, 3),
                   "predictions": predictions,
                   "matched": sum(expected == label for _, expected, label, _ in predictions),
                   "second_dog_correct": len(dogs) >= 2 and dogs[1] == "dog2.jpg"}
            rows.append(row)
            print(json.dumps(row))
    print(json.dumps({"type": "summary", "samples": len(rows),
                      "correct_second_dog": sum(row["second_dog_correct"] for row in rows),
                      "matched": sum(row["matched"] for row in rows), "candidates": len(rows) * len(PHOTOS),
                      "cold_ms": round(load_ms + rows[0]["elapsed_ms"], 3),
                      "median_warm_ms": median(row["elapsed_ms"] for row in rows[1:])}))


if __name__ == "__main__":
    main()
