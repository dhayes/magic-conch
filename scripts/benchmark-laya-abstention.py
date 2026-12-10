#!/usr/bin/env python3
"""Offline Laya policy and NONE-position experiments. See docs/laya-abstention.md."""

import argparse
import collections
import hashlib
import json
from pathlib import Path
import runpy
import statistics
import time

SCRIPTS = Path(__file__).resolve().parent
REPO = SCRIPTS.parent
pilot = runpy.run_path(str(SCRIPTS / "benchmark-laya-controls.py"))
lexical = runpy.run_path(str(SCRIPTS / "benchmark-control-ranking.py"))
PREFLIGHT = "The visible controls contain exactly one enabled target that fulfills the task. All required details are supported by the evidence."
POINTWISE = "The described control matches the task, including its purpose and the specified location or group. All details needed to identify the intended target are supported."
BINARY_OPTIONS = [
    ("false", "no, the statement does not hold"),
    ("true", "yes, the statement holds"),
]
OLD_NONE = "No unique enabled matching control is supported by the evidence."
NEW_NONE = "Target absent: no single visible and enabled control meets every part of the task. This includes a missing match, unavailable details, a disabled target, or indistinguishable controls."
HOLDOUT_SHA = "1f38d126c791b9286aa26dff4803bac4cc8b7fbdc06d69daeadedb33e42dcc82"


def duration_ms(function, *args):
    start = time.perf_counter()
    result = function(*args)
    return result, round((time.perf_counter() - start) * 1000, 3)


def verify_encoding(tokenizer, kind, instruction, options, state, feeds):
    # Check the final tensors independently of the input builder. A clipped
    # instruction, NONE wording or slice of state could confound the ablation.
    def encode(text):
        return tokenizer.encode(text, add_special_tokens=False).ids

    ids = feeds["input_ids"][0].tolist()
    positions = [
        pos
        for pos, active in zip(feeds["marker_pos"][0], feeds["marker_mask"][0])
        if active
    ]
    expected = [1] + encode(f"{kind} question: {instruction}") + [1]
    expected_positions = []
    for label, description in options:
        expected_positions.append(len(expected))
        expected.extend([4] + encode(f" {label}: {description}"))
    expected.append(1)
    expected += encode(json.dumps(state, ensure_ascii=False, separators=(",", ":"))) + [
        1
    ]
    if (
        positions != expected_positions
        or int(feeds["qtype"][0]) != {"choice": 0, "noul": 2}[kind]
    ):
        raise ValueError(
            f"{kind} marker positions or question type differ from the request"
        )
    used = int(feeds["attention_mask"].sum())
    if used != len(expected) or ids[:used] != expected:
        raise ValueError(f"Truncated or mismatched tokens in {kind} input")


class Evaluator:
    def __init__(self, path, audit_only):
        import numpy as np
        import tokenizers

        self.np = np
        tokenizer = path / "tokenizer.json"
        if not tokenizer.exists():
            tokenizer = path / "tokenizer" / "tokenizer.json"
        pilot["verify_file"](tokenizer, pilot["TOKENIZER_SHA"])
        self.tokenizer = tokenizers.Tokenizer.from_file(str(tokenizer))
        self.verified = collections.Counter()
        self.session = None
        self.load_ms = None
        if not audit_only:
            import onnx
            import onnxruntime as rt

            model = path / "model.onnx"
            pilot["verify_file"](model, pilot["MODEL_SHA"])
            pilot["validate_graph"](onnx, model)
            config = rt.SessionOptions()
            config.intra_op_num_threads = 2
            config.inter_op_num_threads = 1
            config.enable_cpu_mem_arena = False
            self.session, self.load_ms = duration_ms(
                rt.InferenceSession, str(model), config, ["CPUExecutionProvider"]
            )

    def infer(self, kind, instruction, options, state):
        labels, feeds = pilot["inputs"](
            self.np, self.tokenizer, state, instruction, options, kind
        )
        verify_encoding(self.tokenizer, kind, instruction, options, state, feeds)
        self.verified[kind] += 1
        if self.session is None:
            return None, "encoding_only", None
        logits, gate = self.session.run(["option_logits", "act_logits"], feeds)
        scores = logits[0, : len(labels)]
        if not self.np.isfinite(scores).all() or not self.np.isfinite(gate).all():
            raise ValueError("Non-finite model output")
        probabilities = self.np.exp(scores - max(scores))
        probabilities /= sum(probabilities)
        best = labels[self.np.argmax(scores)]
        return best, ("act", "escalate")[self.np.argmax(gate[0])], probabilities

    def binary(self, state, statement):
        label, gate, probabilities = self.infer(
            "noul", statement, BINARY_OPTIONS, state
        )
        return dict(
            yes=label == "true",
            gate=gate,
            p_yes=None if probabilities is None else round(float(probabilities[1]), 5),
            passed=label == "true" and gate == "act",
        )

    def rank(self, query, nodes, none_text=OLD_NONE, first=False):
        real = [
            (
                node["id"],
                f"{node['role']}, {node['name']}, {node['group']}, bounds {node['bounds']}",
            )
            for node in nodes
            if node["state"] == "enabled"
        ]
        none = [("abstain", none_text)]
        options = none + real if first else real + none
        instruction = (
            "Choose the visible enabled control that uniquely fulfills the task, or abstain. Task: "
            + query
        )
        best, gate, _ = self.infer(
            "choice", instruction, options, {"task": query, "controls": nodes}
        )
        return (None if best == "abstain" else best), gate


def get_cases(dataset):
    if dataset == "heldout":
        path = REPO / "fixtures/laya-held-out.json"
        if hashlib.sha256(path.read_bytes()).hexdigest() != HOLDOUT_SHA:
            raise ValueError("The frozen holdout has changed")
        return json.loads(path.read_text())
    return [
        dict(case=name, task=task, expected=expected, nodes=nodes)
        for name, task, expected, nodes in lexical["fixtures"]["CASES"]
    ]


def policies(model, case):
    query, original = case["task"], case["nodes"]
    pointwise = []
    for node in original:
        if node["state"] != "enabled":
            continue
        description = {key: value for key, value in node.items() if key != "id"}
        verdict, ms = duration_ms(
            model.binary, {"task": query, "control": description}, POINTWISE
        )
        pointwise.append({"id": node["id"], **verdict, "ms": ms})
    qualified = [node["id"] for node in pointwise if node["passed"]]
    chosen = qualified[0] if len(qualified) == 1 else None
    for order, nodes in [("original", original), ("reversed", original[::-1])]:
        ranked, lexical_ms = duration_ms(lexical["choose"], query, nodes)
        (raw, gate), set_ms = duration_ms(model.rank, query, nodes)
        prediction = raw if gate == "act" else None
        preflight, pre_ms = duration_ms(
            model.binary, {"task": query, "controls": nodes}, PREFLIGHT
        )
        results = {
            "abstain": (None, 0, 0),
            "lexical": (ranked, lexical_ms, 0),
            "set": (prediction, set_ms, 1),
            "preflight": (
                prediction if preflight["passed"] else None,
                pre_ms + (set_ms if preflight["passed"] else 0),
                1 + int(preflight["passed"]),
            ),
            "pointwise": (
                chosen,
                sum(node["ms"] for node in pointwise),
                len(pointwise),
            ),
        }
        yield dict(
            order=order,
            raw_set=raw,
            gate=gate,
            preflight_verdict=preflight,
            pointwise=pointwise
            if order == "original"
            else "reused identical single-node inputs",
            policies={
                k: dict(pick=p, ms=round(ms, 3), calls=n)
                for k, (p, ms, n) in results.items()
            },
        )


def none_ablation(model, case):
    for wording, description in [("old", OLD_NONE), ("new", NEW_NONE)]:
        for position in ["last", "first"]:
            (raw, gate), ms = duration_ms(
                model.rank,
                case["task"],
                case["nodes"],
                description,
                position == "first",
            )
            yield dict(
                wording=wording,
                position=position,
                raw=raw,
                gate=gate,
                pick=raw if gate == "act" else None,
                ms=ms,
            )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model-dir", type=Path, required=True)
    parser.add_argument("--dataset", choices=["heldout", "compact"], default="heldout")
    parser.add_argument(
        "--experiment", choices=["policies", "none"], default="policies"
    )
    parser.add_argument(
        "--verify-encoding-only",
        action="store_true",
        help="Verify all tokenized fields and option markers without running inference",
    )
    args = parser.parse_args()
    model = Evaluator(args.model_dir, args.verify_encoding_only)
    cases = get_cases(args.dataset)
    dataset_sha = (
        HOLDOUT_SHA
        if args.dataset == "heldout"
        else hashlib.sha256(json.dumps(cases, sort_keys=True).encode()).hexdigest()
    )
    pilot["emit"](
        type="run",
        experiment=args.experiment,
        dataset=args.dataset,
        dataset_sha256=dataset_sha,
        revision=pilot["REVISION"],
        model_sha256=pilot["MODEL_SHA"],
        threads=2,
        session_load_ms=model.load_ms,
    )
    if not args.verify_encoding_only:
        label, gate = pilot["positive_control"](
            model.np, model.session, model.tokenizer
        )

        task = "Choose Save in the Sales form."
        correct = {
            "name": "Save",
            "group": "Sales form",
            "role": "button",
            "state": "enabled",
        }
        unrelated = {
            "name": "Play video",
            "role": "button",
            "group": "Music player",
            "state": "enabled",
        }
        pilot["emit"](
            type="controls",
            publisher_billing=label,
            publisher_gate=gate,
            easy_positive=model.binary({"task": task, "control": correct}, POINTWISE),
            easy_negative=model.binary({"task": task, "control": unrelated}, POINTWISE),
        )

    evaluate = policies if args.experiment == "policies" else none_ablation
    for case in cases:
        for row in evaluate(model, case):
            if not args.verify_encoding_only:
                pilot["emit"](
                    type="case", case=case["case"], expected=case["expected"], **row
                )
    pilot["emit"](type="encoding_verified", question_counts=model.verified)


if __name__ == "__main__":
    main()
