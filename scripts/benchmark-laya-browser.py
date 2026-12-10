#!/usr/bin/env python3
"""Offline single-observation benchmark of the v19s browser checkpoint on synthetic controls."""

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import resource
import runpy
import statistics
import time

# Both libraries must operate locally, including loading the fixed tokenizer.
os.environ.update(
    HF_HUB_OFFLINE="1",
    TRANSFORMERS_OFFLINE="1",
    HF_HUB_DISABLE_TELEMETRY="1",
    HF_ENABLE_PARALLEL_LOADING="false",
    TOKENIZERS_PARALLELISM="false",
)
FILES = {
    "model.safetensors": "82844f2528b9915f8408146384409ccc99f860f56ba0e37d19d0d5775b098e52",
    "modeling_laya_browser.py": "d084f8720ee4a738efc3cee6e0cef78ab983af8cf17939957af2c2265fdd99d1",
    "config.json": "5f2dc280e9107ab24e9dddb7471e126d36946cc9873f284284a4af8fd025e4b8",
    "tokenizer/tokenizer.json": "609d8f4c067cd3950f88594c5a802616cea245823836ef5848ee4fc40aab5b6f",
    "tokenizer/tokenizer_config.json": "f2ff584a8f78ac9f3b6fd0afcf9ab310e41c2d445ef628f9ab4b0d594e992b7a",
}
ROLE = {
    "text_field": "textbox",
    "radio_button": "radio",
    "check_box": "checkbox",
    "image_link": "link",
    "combo_box": "combobox",
}


def output(**row):
    print(json.dumps(row, ensure_ascii=False), flush=True)


def observation(nodes, reverse):
    text = []
    actions = []
    # The visible text and coordinates stay fixed as the offered options are permuted.
    for node in nodes:
        role = ROLE.get(node["role"], node["role"])
        text.append(
            f"{node['group']} | {node['name']} | {role} | {node['state']} | bounds {node['bounds']}"
        )
        if node["state"] != "enabled":
            continue
        kind = "fill" if role in {"textbox", "searchbox", "combobox"} else "click"
        actions.append(
            dict(
                id=node["id"],
                node=node["id"],
                label=f"{node['name']} ({node['group']})",
                role=role,
                kind=kind,
            )
        )
    return dict(
        url="", title="", text="\n".join(text), actions=actions[::-1] if reverse else actions
    )


def run():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model-dir", type=Path, required=True)
    parser.add_argument("--suite", choices=("held-out", "compact"), default="held-out")
    parser.add_argument("--threads", type=int, default=2)
    args = parser.parse_args()
    directory = args.model_dir.resolve()
    for name, digest in FILES.items():
        with (directory / name).open("rb") as f:
            if hashlib.file_digest(f, "sha256").hexdigest() != digest:
                raise ValueError(f"{name} has unexpected digest")
    import torch
    import transformers
    from transformers import PreTrainedTokenizerFast

    torch.set_num_threads(args.threads)
    torch.set_num_interop_threads(1)
    source = importlib.util.spec_from_file_location(
        "modeling_laya_browser", directory / "modeling_laya_browser.py"
    )
    module = importlib.util.module_from_spec(source)
    source.loader.exec_module(module)
    fixture_directory = Path(__file__).resolve().parents[1] / "fixtures"
    if args.suite == "held-out":
        fixture_bytes = (fixture_directory / "laya-held-out.json").read_bytes()
    else:
        fixtures = runpy.run_path(str(Path(__file__).with_name("benchmark-accessibility-text.py")))
        cases = [
            {"case": name, "task": task, "expected": expected, "nodes": nodes}
            for name, task, expected, nodes in fixtures["CASES"]
        ]
        fixture_bytes = (json.dumps(cases, indent=2) + "\n").encode()
    rows = json.loads(fixture_bytes)
    t0 = time.perf_counter()
    model, info = module.LayaBrowserModel.from_pretrained(
        str(directory),
        dtype=torch.float32,
        use_safetensors=True,
        local_files_only=True,
        output_loading_info=True,
    )
    for key in ("missing_keys", "unexpected_keys", "mismatched_keys", "error_msgs"):
        if info.get(key):
            raise ValueError(f"checkpoint load problem in {key}: {info[key]}")
    model.eval()
    model._tok = PreTrainedTokenizerFast.from_pretrained(
        str(directory / "tokenizer"), local_files_only=True
    )
    output(
        type="run",
        revision="645cf366a2ae35f1086e8c20eff48f909bb49206",
        torch=torch.__version__,
        transformers=transformers.__version__,
        weights_sha256=FILES["model.safetensors"],
        cases_sha256=hashlib.sha256(fixture_bytes).hexdigest(),
        dtype=str(next(model.parameters()).dtype),
        intraop_threads=args.threads,
        interop_threads=1,
        load_s=round(time.perf_counter() - t0, 3),
    )
    # Unscored synthetic positive control before timing.
    sample = {
        "url": "",
        "title": "",
        "text": "Search packages",
        "actions": [
            dict(id="search", kind="fill", node=1, label="Search packages", role="searchbox")
        ],
    }
    warmup = model.decide(sample, "Enter the term JSON in the Search packages field.", [])
    output(
        type="positive_control",
        operation=warmup["operation"],
        target=(warmup["action"] or {}).get("id"),
    )
    for reverse in [False, True]:
        results = []
        ordering = "reversed" if reverse else "original"
        for row in rows:
            # Expected, case name, and category never enter page/goal/history.
            answer = model.decide(observation(row["nodes"], reverse), row["task"], [])
            operation = answer["operation"]
            target = (answer["action"] or {}).get("id")
            expected = row["expected"]
            success = operation == "BLOCKED" if expected is None else target == expected
            rec = dict(
                type="case",
                case=row["case"],
                order=ordering,
                expected=expected,
                operation=operation,
                target=target,
                correct=success,
                ms=answer["latency_ms"],
                operation_confidence=answer["confidence"],
            )
            results.append(rec)
            output(**rec)
        output(
            type="summary",
            order=ordering,
            correct=sum(r["correct"] for r in results),
            positives_correct=sum(r["correct"] for r in results if r["expected"] is not None),
            blocked_on_negative=sum(
                r["operation"] == "BLOCKED" for r in results if r["expected"] is None
            ),
            done_on_negative=sum(
                r["operation"] == "DONE" for r in results if r["expected"] is None
            ),
            wrong_target_on_negative=sum(
                r["target"] is not None for r in results if r["expected"] is None
            ),
            median_ms=statistics.median(r["ms"] for r in results),
            peak_rss_mib=round(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024, 1),
        )


if __name__ == "__main__":
    run()
