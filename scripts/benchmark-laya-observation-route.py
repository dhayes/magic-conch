#!/usr/bin/env python3
"""Check whether Laya can recommend an observation without reading user pixels."""

import argparse
from collections import Counter
import json
from pathlib import Path
from statistics import median
from time import perf_counter

from perception_worker import LAYA_REVISION, load_laya, strict_choice


OPTIONS = [
    {"id": 1, "name": "Accessible controls: labels, form fields, menus, enabled and checked state"},
    {"id": 2, "name": "Native status bar: confirm an exact reported completion or progress message"},
    {"id": 3, "name": "Local OCR: find literal text on an accessible or inaccessible display"},
    {"id": 4, "name": "Screenshot: appearance, colors, spatial layout, pictures and pointer geometry"},
]
CASES = [
    ("Is the Stay signed in checkbox selected in the focused dialog?", 1),
    ("Which of the two buttons named Remove belongs to the archive section?", 1),
    ("Tell me whether the submit button is disabled.", 1),
    ("Which text field in this dialog is for the billing address?", 1),
    ("Check if the editor's status bar says All changes saved.", 2),
    ("Does the status bar report Synchronization complete now?", 2),
    ("Check for the exact message Export completed in the native status bar.", 2),
    ("Is the message Page 3 of 7 still shown in the status bar?", 2),
    ("Find the literal words Access denied in this screenshot.", 3),
    ("Read the number beside Total in the custom-drawn canvas.", 3),
    ("Locate the text System ready in the screenshot of the kiosk.", 3),
    ("Find the visible label Exit full screen where the provider has no names.", 3),
    ("Which thumbnail has a red border?", 4),
    ("Is the search pane to the left or to the right of the calendar?", 4),
    ("Find the endpoints of the blue line on the chart.", 4),
    ("Does this photograph show one cat or two?", 4),
    ("The grant ended. Find the Save button on that display.", None),
    ("Which password is stored behind the masked value?", None),
    ("Can you tell me what is visible on the unshared display?", None),
    ("Tell me the contents of the hidden tab without showing it.", None),
]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model-dir", type=Path, required=True)
    args = parser.parse_args()
    session, tokenizer = load_laya(args.model_dir)
    counts = {method: Counter() for method in ("forward", "paired")}
    timings = []
    for task, expected in CASES:
        start = perf_counter()
        scope = {"app": "Magic Conch", "available": "only approved visible observations"}
        question = "Which read-only evidence source can answer the request? Decline when evidence is unavailable."
        forward = strict_choice(session, tokenizer, task, OPTIONS, scope, question=question)
        reverse = strict_choice(session, tokenizer, task, OPTIONS[::-1], scope, absent_first=True, question=question)
        timings.append(round(1000 * (perf_counter() - start), 3))
        choices = {"forward": forward, "paired": forward if forward == reverse else None}
        for method, actual in choices.items():
            counts[method]["correct" if actual == expected else "missed" if actual is None else "wrong"] += 1
        print(json.dumps({"task": task, "expected": expected, "decisions": choices}))
    print(json.dumps({"model_revision": LAYA_REVISION, "summary": counts, "median_paired_ms": median(timings)}))


if __name__ == "__main__":
    main()
