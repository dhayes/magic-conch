"""Shared Tesseract line and span semantics for the offline OCR experiments.

All boxes use exclusive right and bottom edges. A match is text evidence,
independent of the experiment's scoring and any associated control state.
"""

import csv
import io
import math
import os
from pathlib import Path
import subprocess


def parse_words(tsv):
    lines = {}
    for row in csv.DictReader(io.StringIO(tsv), delimiter="\t", quoting=csv.QUOTE_NONE):
        if row["level"] != "5" or not (text := row["text"].strip()):
            continue
        key = tuple(row[k] for k in ("page_num", "block_num", "par_num", "line_num"))
        x, y, w, h = (int(row[k]) for k in ("left", "top", "width", "height"))
        if x >= 0 and y >= 0 and w > 0 and h > 0:
            lines.setdefault(key, []).append((text, (x, y, x + w, y + h)))
    return lines.values()


def read_tsv(image, *, psm=11, timeout=60):
    if isinstance(image, Path):
        source, payload = str(image), None
    elif isinstance(image, bytes):
        source, payload = "stdin", image
    else:
        data = io.BytesIO()
        image.save(data, format="PNG")
        source, payload = "stdin", data.getvalue()
    result = subprocess.run(
        ["tesseract", source, "stdout", "-l", "eng", "--psm", str(psm), "tsv"],
        input=payload,
        capture_output=True,
        check=True,
        timeout=timeout,
        env={**os.environ, "OMP_THREAD_LIMIT": "1"},
    )
    return result.stdout.decode()


def read_words(image):
    return parse_words(read_tsv(image))


def find_spans(lines, query, mode="words"):
    """Match whole lines or consecutive words, preserving duplicate occurrences."""
    words = query.split()
    if not words or mode not in ("line", "words"):
        raise ValueError("supply a nonempty label and either line or words mode")
    for line in lines:
        if mode == "line" and len(line) != len(words):
            continue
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


def centres(spans):
    return [(math.floor((x + r - 1) / 2), math.floor((y + b - 1) / 2)) for x, y, r, b in spans]
