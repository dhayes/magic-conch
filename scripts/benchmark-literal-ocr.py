#!/usr/bin/env python3
"""Locate exact labels in public full-screen fixtures with the installed Tesseract CLI.

Requires the grounding benchmark's Pillow/DejaVu fonts plus Tesseract and its
English language data. No model downloads, live capture or desktop input.

Run `python3 scripts/benchmark-literal-ocr.py --samples 3` from the checkout.
The run on fixture revision 3cddf5e used Tesseract 5.5.0, English traineddata
SHA-256 7d4322bd2a7749724879683fc3912cb542f19906c83bcc1a52132556427170b2,
and an AMD EPYC 7763 CPU. Of 28 valid targets, 13 unique spans landed inside
the annotated target, seven were ambiguous and eight were missed. Two of nine
refusal cases returned a unique span on a disabled control. Both duplicate
Save fixtures yielded zero recognized labels. Across 111 fresh processes,
median latency was 437.1 ms and P95 was 2594.0 ms including image loading,
OCR and span matching. Fixture generation and desktop capture are excluded.
Use these results to evaluate text discovery. Look up control state and
identity independently before acting on a candidate.
"""

import argparse
import json
import math
from pathlib import Path
import runpy
from statistics import median
import subprocess
import tempfile
from time import perf_counter


ROOT = Path(__file__).resolve().parents[1]
# Fixture readers also load this script with runpy outside the scripts directory.
OCR = runpy.run_path(str(ROOT / "scripts/benchmark_ocr.py"))
# Transcribed from the annotated controls, independently of OCR output.
LABELS = {
    "fedora-kcalc-seven": "7", "windows-writer-file-menu": "Datei",
    "macos-cyberduck-open": "Open Connection", "macos-dia-file-menu": "File",
    "macos-hello-click": "Click Me!", "macos-vivaldi-search": "Search",
    "krita-animation-workspace": "File", "krita-pixel-brush": "Presets",
    "krita-pop-up-palette": "100%", "krita-profile-picker": "RGB/Alpha",
    "krita-layer-menu": "Remove Layer", "krita-resource-manager": "Cancel",
    "krita-brush-editor": "Brush", "krita-shape-docker": "Text",
    "inkscape-align-distribute": "Selection Area", "inkscape-fill-stroke": "Stroke style",
    "inkscape-document-properties": "Snap", "vlc-windows-11-windows": "Open File",
    "gimp-debian-xfce": "Archivo", "obs-studio-controls": "Ezarpenak",
    "obs-studio-audio-settings": "Cancel", "obs-studio-french-main-window": "Paramètres",
    "gimp-levels-dialog": "OK", "gimp-curves-dialog": "Reset",
    "gimp-crop-options": "Highlight opacity", "gimp-scale-dialog": "Scale",
    "gimp-export-dialog": "Export", "macos-vivaldi-absent-submit": "Submit",
    "macos-cyberduck-disabled-disconnect": "Disconnect",
    "obs-studio-audio-settings-disabled-apply": "Apply",
    "gimp-crop-options-disabled-auto-shrink": "Auto Shrink",
}


def cases(directory):
    screenshots = ROOT / "fixtures/screenshots"
    annotations = {row["name"]: row for row in json.loads((screenshots / "cases.json").read_text())}
    for name, label in LABELS.items():
        entry = annotations[name]
        box = None if entry["target"] is None else entry["boxes"][str(entry["target"])]
        yield name, label, screenshots / entry["image"], box, "target" if box else "refuse"

    grounding = runpy.run_path(str(ROOT / "scripts/benchmark-grounding.py"))
    editor = grounding["editor_cases"](ROOT)
    duplicates = grounding["layout_cases"](editor, {"editor-two-windows-save"})
    for entry in [*editor, *duplicates]:
        name = entry["name"]
        if name == "unsupported":
            continue
        label = "Submit" if name == "missing" else "Save"
        path = directory / f"{name}.png"
        entry["image"].save(path)
        yield name, label, path, entry["target"], "target" if entry["target"] else "refuse"


def matches(tsv, label):
    return OCR["centres"](OCR["find_spans"](OCR["parse_words"](tsv), label))


def score(points, box):
    if len(points) != 1:
        return "not_found" if not points else "ambiguous"
    if box is None:
        return "candidate_on_refusal"
    x, y = points[0]
    return "correct" if box[0] <= x <= box[2] and box[1] <= y <= box[3] else "wrong_location"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=3, help="fresh OCR processes per fixture")
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be positive")
    version = subprocess.check_output(["tesseract", "--version"], text=True).splitlines()[0]
    print(json.dumps({"engine": version, "language": "eng", "psm": 11, "omp_threads": 1,
                      "samples_per_case": args.samples}), flush=True)
    elapsed = []
    counts = {}
    with tempfile.TemporaryDirectory() as temporary:
        for name, label, path, box, expected in cases(Path(temporary)):
            times = []
            first = None
            for _ in range(args.samples):
                start = perf_counter()
                points = OCR["centres"](OCR["find_spans"](OCR["read_words"](path), label))
                times.append((perf_counter() - start) * 1000)
                if first is not None and first != points:
                    raise RuntimeError(f"OCR result changed across samples for {name}")
                first = points
            outcome = score(first, box)
            group = counts.setdefault(expected, {})
            group[outcome] = group.get(outcome, 0) + 1
            elapsed.extend(times)
            print(json.dumps({"case": name, "label": label, "expected": expected, "matches": len(first),
                              "outcome": outcome, "median_ms": round(median(times), 1)}), flush=True)
    print(json.dumps({"counts": counts, "ocr_calls": len(elapsed), "median_ms": round(median(elapsed), 1),
                      "p95_ms": round(sorted(elapsed)[math.ceil(len(elapsed) * .95) - 1], 1)}))


if __name__ == "__main__":
    main()
