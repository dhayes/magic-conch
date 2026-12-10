#!/usr/bin/env python3
"""Offline CPU comparison of Laya and lexical selection on compact synthetic GUI trees.

Tested with Python 3.12, onnx==1.18.0, onnxruntime==1.22.1, tokenizers==0.21.4 and numpy==2.5.5.
Supply model.onnx and tokenizer/tokenizer.json (or tokenizer.json) from
Sharjeelbaig/laya-multilingual-onnx-int8 revision 568737f5e9dfbf7e8719b6b1d52944d7942d5e10.
The script verifies both SHA-256 digests and performs no downloads or desktop actions.

Run: python scripts/benchmark-laya-controls.py --model-dir /path/to/checkpoint
Output is NDJSON. Each case runs once per order, after one unscored warm-up.
"""
import argparse
import hashlib
import json
from pathlib import Path
import runpy
import statistics
import time

MODEL = "Sharjeelbaig/laya-multilingual-onnx-int8"
REVISION = "568737f5e9dfbf7e8719b6b1d52944d7942d5e10"
MODEL_SHA = "595ace4250075c227624ca510bd6489e46d00f109234869191411c4655963990"
TOKENIZER_SHA = "609d8f4c067cd3950f88594c5a802616cea245823836ef5848ee4fc40aab5b6f"
CONTEXT_SIZE = 1024
HEAD_SIZE = 256
OPTIONS = 20


def emit(**row):
    print(json.dumps(row, ensure_ascii=False, separators=(",", ":")), flush=True)


def verify_file(path, expected):
    with path.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
            raise ValueError(f"{path.name} does not match the pinned digest")


def validate_graph(onnx, path):
    model = onnx.load_model(path, load_external_data=False)
    if model.functions:
        raise ValueError("Unexpected local ONNX functions in the checkpoint")

    def inspect(graph):
        if any(t.data_location == onnx.TensorProto.EXTERNAL for t in graph.initializer):
            raise ValueError("Unexpected external weights")
        for node in graph.node:
            if node.domain not in ("", "ai.onnx"):
                raise ValueError(f"Unexpected operator domain {node.domain}")
            for attr in node.attribute:
                if attr.type == onnx.AttributeProto.GRAPH:
                    inspect(attr.g)
                elif attr.type == onnx.AttributeProto.GRAPHS:
                    for nested in attr.graphs:
                        inspect(nested)
    inspect(model.graph)


def inputs(np, tokenizer, state, instruction, options, question_type="choice"):
    # Model input layout from the pinned exporter's src/index.ts.
    def encode(text):
        return tokenizer.encode(text, add_special_tokens=False).ids

    if len(options) > OPTIONS:
        raise ValueError("This exported graph accepts at most 20 options")
    parts = [[4] + encode(f" {label}: {description}")[:48] for label, description in options]
    head_budget = HEAD_SIZE - sum(map(len, parts))
    if head_budget < 16:
        per_option = max(4, (HEAD_SIZE - 16) // len(parts))
        parts = [part[:per_option] for part in parts]
        head_budget = HEAD_SIZE - sum(map(len, parts))

    ids = [1] + encode(question_type + " question: " + instruction)[:max(8, head_budget)] + [1]
    markers = []
    for part in parts:
        markers.append(len(ids))
        ids.extend(part)
    ids.append(1)
    state_text = json.dumps(state, ensure_ascii=False, separators=(",", ":"))
    ids.extend(encode(state_text)[:CONTEXT_SIZE - len(ids) - 1])
    ids.append(1)
    used, count = len(ids), len(markers)
    feeds = {
        "input_ids": np.array([ids + [0] * (CONTEXT_SIZE - used)], dtype=np.int64),
        "attention_mask": np.array([[1] * used + [0] * (CONTEXT_SIZE - used)], dtype=np.int64),
        "marker_pos": np.array([markers + [0] * (OPTIONS - count)], dtype=np.int64),
        "marker_mask": np.array([[True] * count + [False] * (OPTIONS - count)], dtype=np.bool_),
        "qtype": np.array([{"choice": 0, "noul": 2}[question_type]], dtype=np.int64),
    }
    return [label for label, _ in options], feeds


def choose_option(np, session, tokenizer, state, instruction, options):
    labels, feeds = inputs(np, tokenizer, state, instruction, options)
    scores, actions = session.run(["option_logits", "act_logits"], feeds)
    scores = scores[0, :len(labels)]
    if not np.isfinite(scores).all() or not np.isfinite(actions).all():
        raise ValueError("Non-finite model output")
    label = labels[np.argmax(scores)]
    choice = None if label == "abstain" else label
    gate = ("act", "escalate")[np.argmax(actions[0])]
    return choice, gate


def predict(np, session, tokenizer, task, nodes):
    # Opaque labels are fixture IDs. Expected answers never enter the prompt.
    options = [
        (node["id"], f"{node['role']}, {node['name']}, {node['group']}, bounds {node['bounds']}")
        for node in nodes if node["state"] == "enabled"
    ]
    options.append(("abstain", "No unique enabled matching control is supported by the evidence."))
    instruction = "Choose the visible enabled control that uniquely fulfills the task, or abstain. Task: " + task
    return choose_option(np, session, tokenizer, {"task": task, "controls": nodes}, instruction, options)


def positive_control(np, session, tokenizer):
    # Pinned publisher example examples/basic.ts: an Urdu duplicate-charge and refund request.
    return choose_option(np, session, tokenizer,
                         {"body": "مجھ سے انوائس 4411 کے لیے دو بار رقم وصول ہوئی۔ براہ کرم آج ہی رقم واپس کریں۔"},
                         "Which team should handle body?",
                         [("billing", "invoices, payments, refunds"), ("technical", "bugs and outages"),
                          ("sales", "pricing and purchase questions")])


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--model-dir", type=Path, required=True)
    args = parser.parse_args()
    import numpy as np
    import onnx
    import onnxruntime as rt
    import tokenizers

    model = args.model_dir / "model.onnx"
    tokenizer_path = args.model_dir / "tokenizer" / "tokenizer.json"
    if not tokenizer_path.exists():
        tokenizer_path = args.model_dir / "tokenizer.json"
    verify_file(model, MODEL_SHA)
    verify_file(tokenizer_path, TOKENIZER_SHA)
    validate_graph(onnx, model)
    tokenizer = tokenizers.Tokenizer.from_file(str(tokenizer_path))
    config = rt.SessionOptions()
    config.intra_op_num_threads = 2
    config.inter_op_num_threads = 1
    start = time.perf_counter()
    session = rt.InferenceSession(str(model), sess_options=config, providers=["CPUExecutionProvider"])
    emit(type="run", model=MODEL, revision=REVISION, model_sha256=MODEL_SHA,
         tokenizer_sha256=TOKENIZER_SHA, profile="compact", intra_op_threads=2, inter_op_threads=1,
         onnx=onnx.__version__, onnxruntime=rt.__version__, tokenizer=tokenizers.__version__,
         numpy=np.__version__, session_load_ms=round((time.perf_counter()-start)*1000, 3))

    lexical = runpy.run_path(str(Path(__file__).with_name("benchmark-control-ranking.py")))
    cases = lexical["fixtures"]["CASES"]
    choose = lexical["choose"]
    control_choice, control_gate = positive_control(np, session, tokenizer)
    emit(type="positive_control", case="publisher-billing", expected="billing",
         raw_choice=control_choice, gate=control_gate,
         correct=control_choice == "billing" and control_gate == "act")
    predict(np, session, tokenizer, cases[0][1], cases[0][3])
    paired = {}
    for order in ["original", "reversed"]:
        rows = []
        for case, task, expected, nodes in cases:
            if order == "reversed":
                nodes = nodes[::-1]
            start = time.perf_counter()
            raw, gate = predict(np, session, tokenizer, task, nodes)
            ms = (time.perf_counter()-start)*1000
            decision = None if gate == "escalate" else raw
            lexical_us = []
            for _ in range(100):
                start = time.perf_counter_ns()
                ranked = choose(task, nodes)
                lexical_us.append((time.perf_counter_ns()-start)/1000)
            row = dict(type="case", order=order, case=case, expected=expected,
                       laya=decision, raw_choice=raw, gate=gate, lexical=ranked,
                       laya_ms=round(ms, 3), lexical_median_us=round(statistics.median(lexical_us), 3))
            rows.append(row)
            paired.setdefault(case, []).append(decision)
            emit(**row)
        emit(type="summary", order=order, count=len(rows),
             laya_correct=sum(r["laya"] == r["expected"] for r in rows),
             lexical_correct=sum(r["lexical"] == r["expected"] for r in rows),
             laya_median_ms=round(statistics.median(r["laya_ms"] for r in rows), 3),
             lexical_median_us=round(statistics.median(r["lexical_median_us"] for r in rows), 3))
    emit(type="order_consistency", changed=[key for key, values in paired.items() if values[0] != values[1]])


if __name__ == "__main__":
    main()
