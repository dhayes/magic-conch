#!/usr/bin/env python3
"""Evaluate the production Laya worker with explicit, independently supplied scope."""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
from statistics import median
from time import perf_counter

from perception_worker import (
    LAYA_REVISION, LAYA_TOKENIZER_SHA, corroborating_candidate, cpu_options, load_laya,
    rank, strict_choice, verified_bytes,
)


REFERENCE_REVISION = "fee2307e586ce4c991227b1428440d1753bbee93"
REFERENCE_SHA = "a92b735885d6352e825ede5634143d9d6ec4b0d6c4657db0af5cc6e7aa044bc1"


# These represent the group reference and role a caller must supply. An absent
# or ambiguous group cannot yield a valid reference. Score scope separately.
SCOPES = {
    "H01": ("Sheet sides", "radio_button"),
    "H02": ("Page order", "check_box"),
    "H03": ("Hourly backup", "button"),
    "H04": (None, "button"),
    "H05": ("Figure 2", "text_field"),
    "H06": ("Figure 3", "text_field"),
    "H07": ("Narration channel", "button"),
    "H08": ("Music channel", "button"),
    "H09": ("Time format", "radio_button"),
    "H10": ("Clock face", "check_box"),
    "H11": ("Guitar track", "button"),
    "H12": ("Drum track", "button"),
    "H13": ("Chapter Two bookmark", "button"),
    "H14": ("Chapter One bookmark", "button"),
    "H15": ("Foreground and background", "button"),
    "H16": ("Foreground", "button"),
}


def outcome(expected, actual):
    if actual is None:
        return "correct_refusal" if expected is None else "missed"
    return "correct" if expected == actual else "wrong"


def load_reference(directory):
    import onnxruntime as ort
    from tokenizers import Tokenizer

    model = directory / "model.onnx"
    with model.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != REFERENCE_SHA:
            raise ValueError("The FP32 model does not match the pinned reference")
    tokenizer = Tokenizer.from_str(verified_bytes(directory / "tokenizer" / "tokenizer.json",
                                                 34_363_188, LAYA_TOKENIZER_SHA).decode())
    options = cpu_options(ort, 2)
    options.enable_cpu_mem_arena = False
    session = ort.InferenceSession(str(model), options, providers=["CPUExecutionProvider"])
    return session, tokenizer


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model-dir", type=Path, required=True)
    parser.add_argument("--fp32-reference", action="store_true", help="Test the pinned original FP32 export")
    args = parser.parse_args()
    fixtures = Path(__file__).resolve().parents[1] / "fixtures" / "laya-held-out.json"
    cases = json.loads(fixtures.read_text())
    session, tokenizer = (load_reference if args.fp32_reference else load_laya)(args.model_dir)
    totals = {key: Counter() for key in ("unique", "literal_label", "forward", "paired", "corroborated", "verification")}
    timed = []
    print(json.dumps({"type": "setup", "model_revision": REFERENCE_REVISION if args.fp32_reference else LAYA_REVISION,
                      "variant": "fp32" if args.fp32_reference else "int8", "scope": "caller_supplied"}))
    for case in cases:
        group, role = SCOPES[case["case"]]
        eligible = [n for n in case["nodes"] if n["group"] == group and n["role"] == role and n["state"] == "enabled"]
        originals = {i: node["id"] for i, node in enumerate(eligible, 1)}
        nodes = [dict(id=i, name=node["name"], role=role, bounds=node["bounds"], enabled=True,
                      checked=None, selected=None, focused=None, expanded=None)
                 for i, node in enumerate(eligible, 1)]
        start = perf_counter()
        forward = reverse = None
        scope = {"name": group, "role": "group"}
        distinct = len({node["name"].strip().casefold() for node in nodes}) == len(nodes)
        if nodes and distinct:
            forward = strict_choice(session, tokenizer, case["task"], nodes, scope)
            if forward is not None:
                reverse = strict_choice(session, tokenizer, case["task"], nodes[::-1], scope)
            timed.append(round(1000 * (perf_counter() - start), 3))
        label = corroborating_candidate(case["task"], nodes) if distinct else None
        verified = rank(session, tokenizer, case["task"], nodes, scope, label)["suggestion"] if label is not None else None
        decisions = {"unique": originals.get(1) if len(originals) == 1 else None,
                     "literal_label": originals.get(label), "forward": originals.get(forward),
                     "paired": originals.get(forward) if forward == reverse else None,
                     "corroborated": originals.get(forward) if forward == reverse == label else None,
                     "verification": originals.get(verified)}
        scores = {key: outcome(case["expected"], actual) for key, actual in decisions.items()}
        for key, score in scores.items():
            totals[key][score] += 1
        print(json.dumps({"type": "case", "case": case["case"], "group": group, "role": role,
                          "candidates": list(originals.values()), "expected": case["expected"],
                          "decisions": decisions, "outcomes": scores}, ensure_ascii=False))
    print(json.dumps({"type": "summary", "counts": totals, "model_requests": len(timed),
                      "median_model_ms": median(timed) if timed else None}))


if __name__ == "__main__":
    main()
