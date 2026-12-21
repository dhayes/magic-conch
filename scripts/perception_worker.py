"""Local PP-OCR and Laya worker embedded by the Linux sharing panel."""

import hashlib
import io
import json
import math
from pathlib import Path
import re
import sys


PP_OCR_REVISION = "2612ab37152ae0a677521bae4e1e3d4fb4cf7c30"
LAYA_REVISION = "568737f5e9dfbf7e8719b6b1d52944d7942d5e10"
LAYA_MODEL_SHA = "595ace4250075c227624ca510bd6489e46d00f109234869191411c4655963990"
LAYA_TOKENIZER_SHA = "609d8f4c067cd3950f88594c5a802616cea245823836ef5848ee4fc40aab5b6f"
MAX_REGIONS = 256


def verified_bytes(path, limit, digest):
    with path.open("rb") as stream:
        data = stream.read(limit + 1)
    if len(data) > limit or hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"{path.name} does not match the pinned model")
    return data


def cpu_options(ort, threads):
    options = ort.SessionOptions()
    options.intra_op_num_threads = threads
    options.inter_op_num_threads = 1
    return options


def rectangles(image):
    """Find bounded, flat regions with text-like contrast in the supplied crop."""
    import numpy as np
    from scipy import ndimage

    gray = np.asarray(image, dtype=np.int16)
    flat = np.ones(gray.shape, dtype=bool)
    flat[1:] &= np.abs(gray[1:] - gray[:-1]) <= 4
    flat[:, 1:] &= np.abs(gray[:, 1:] - gray[:, :-1]) <= 4
    labels, components = ndimage.label(flat)
    if components > 100_000:
        return None
    areas = np.bincount(labels.ravel())
    boxes = []
    for index, obj in enumerate(ndimage.find_objects(labels), 1):
        if obj is None:
            continue
        ys, xs = obj
        width, height = xs.stop - xs.start, ys.stop - ys.start
        if 19 <= width <= 500 and 10 <= height <= 78 and width >= height and areas[index] >= 0.55 * width * height:
            box = (xs.start, ys.start, xs.stop, ys.stop)
            low, high = image.crop(box).getextrema()
            if high - low >= 28:
                boxes.append(box)
                if len(boxes) > MAX_REGIONS:
                    return None
    return boxes


def array_for_line(image, box, height, min_width):
    import numpy as np
    from PIL import Image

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


def load_ocr(directory):
    import numpy as np
    import onnxruntime as ort
    import yaml

    model = verified_bytes(directory / "inference.onnx", 4_462_639,
                           "9ef676d6ed3c88256a2d92c640c44f25b0c40947e111b14b8be8f594091563e6")
    manifest = verified_bytes(directory / "inference.yml", 55_571,
                              "66170210bad538e83fff3c4a3867e547d6bf20b50d64b20347c4b913f3034ea1")
    config = yaml.safe_load(manifest)
    characters = [*config["PostProcess"]["character_dict"], " "]
    session = ort.InferenceSession(model, cpu_options(ort, 1), providers=["CPUExecutionProvider"])
    input_name = session.get_inputs()[0].name

    def recognize(image, box):
        scores = session.run(None, {input_name: array_for_line(image, box, 48, 320)})[0][0]
        if not np.isfinite(scores).all():
            raise ValueError("Non-finite OCR output")
        return decode_line(scores, characters)

    return recognize


def same_region(a, b):
    intersection = max(0, min(a[2], b[2]) - max(a[0], b[0])) * max(
        0, min(a[3], b[3]) - max(a[1], b[1])
    )
    area_a = (a[2] - a[0]) * (a[3] - a[1])
    area_b = (b[2] - b[0]) * (b[3] - b[1])
    return intersection >= 0.9 * (area_a + area_b - intersection)


def distinct_hits(hits):
    # Each member must agree so a chain of overlaps cannot fuse two labels.
    groups = []
    for box, occurrences in sorted(hits):
        for group in groups:
            if all(same_region(box, other) for other, _ in group):
                group.append((box, occurrences))
                break
        else:
            groups.append([(box, occurrences)])
    return [(g[0][0], max(count for _, count in g)) for g in groups]


def recognize_boxes(image, query, boxes, predict):
    words = query.split()
    word_hits, line_hits = [], []
    for box in boxes:
        tokens = predict(image, box).split()
        count = sum(tokens[i:i + len(words)] == words for i in range(len(tokens) - len(words) + 1))
        if count:
            word_hits.append((box, count))
        if tokens == words:
            line_hits.append((box, 1))
    return len(boxes), distinct_hits(word_hits), distinct_hits(line_hits)


def scan_ocr(image, query, match_mode, predict, boxes=None):
    if boxes is None:
        boxes = rectangles(image.convert("L"))
    if boxes is None:
        return {"status": "limit"}
    dimensions = [(r - l, b - t) for l, t, r, b in boxes]
    if any(w * h > 1_048_576 or w * 48 > h * 2048 for w, h in dimensions):
        return {"status": "limit"}
    if sum(w * h for w, h in dimensions) > 4_194_304:
        return {"status": "limit"}
    _, words, lines = recognize_boxes(image, query, boxes, predict)
    return {"status": "ok", "matches": lines if match_mode == "line" else words}


def scan_crops(wire, request, directory):
    """One model load per request. Each supplied PNG is an independent crop."""
    from PIL import Image

    sizes = request["crop_sizes"]
    if not 1 <= len(sizes) <= 8 or any(size <= 0 for size in sizes) or sum(sizes) > 32 * 1024 * 1024:
        raise ValueError("invalid crop count or size")
    if not request["direct"] and len(sizes) != 1:
        raise ValueError("a full text search accepts a single image")
    results = []
    remaining = 10_000_000
    predict = load_ocr(directory)
    for size in sizes:
        payload = wire.read(size)
        if len(payload) != size:
            raise ValueError("incomplete crop")
        with Image.open(io.BytesIO(payload), formats=["PNG"]) as image:
            remaining -= image.width * image.height
            if remaining < 0 or image.n_frames != 1:
                raise ValueError("image exceeds its pixel or frame limit")
            boxes = [(0, 0, image.width, image.height)] if request["direct"] else None
            results.append(scan_ocr(image.convert("RGB"), request["label"],
                                    request["match_mode"], predict, boxes))
    return results


def load_laya(directory):
    import onnxruntime as ort
    from tokenizers import Tokenizer

    # The checked graph contains standard ONNX operators and inline weights.
    # Give the runtime the verified bytes, avoiding a second pathname lookup.
    model = verified_bytes(directory / "model.onnx", 332_148_830, LAYA_MODEL_SHA)
    tokenizer_path = directory / "tokenizer" / "tokenizer.json"
    if not tokenizer_path.is_file():
        tokenizer_path = directory / "tokenizer.json"
    tokenizer = Tokenizer.from_str(verified_bytes(tokenizer_path, 34_363_188, LAYA_TOKENIZER_SHA).decode())
    options = cpu_options(ort, 2)
    options.enable_cpu_mem_arena = False
    session = ort.InferenceSession(model, options, providers=["CPUExecutionProvider"])
    return session, tokenizer


def strict_choice(session, tokenizer, task, candidates, scope, candidate_id=None, absent_first=False,
                  question="Which enabled control fulfills the request?"):
    import numpy as np

    def encode(text):
        return tokenizer.encode(text, add_special_tokens=False).ids

    # Opaque keys and explicit absence. Stop if anything would be truncated.
    options = [(str(node["id"]), json.dumps(node["name"], ensure_ascii=False))
               for node in candidates if candidate_id is None or node["id"] == candidate_id]
    absence = ("none", "insufficient evidence or no unique matching control")
    options = [absence, *options] if absent_first else [*options, absence]
    question = encode(f"choice question: {question} {task}")
    parts = [[4] + encode(f" {key}: {label}") for key, label in options]
    if len(question) + sum(map(len, parts)) > 256 or len(parts) > 20:
        return None
    ids = [1, *question, 1]
    markers = []
    for part in parts:
        markers.append(len(ids))
        ids.extend(part)
    state = json.dumps({"scope": scope, "controls": candidates}, ensure_ascii=False, separators=(",", ":"))
    encoded_state = encode(state)
    if any(token in (0, 1, 2, 4) for part in [question, encoded_state, *(p[1:] for p in parts)] for token in part):
        return None
    ids.extend([1, *encoded_state, 1])
    if len(ids) > 1024:
        return None
    count = len(markers)
    feed = {
        "input_ids": np.array([ids + [0] * (1024 - len(ids))], dtype=np.int64),
        "attention_mask": np.array([[1] * len(ids) + [0] * (1024 - len(ids))], dtype=np.int64),
        "marker_pos": np.array([markers + [0] * (20 - count)], dtype=np.int64),
        "marker_mask": np.array([[True] * count + [False] * (20 - count)], dtype=np.bool_),
        "qtype": np.array([0], dtype=np.int64),
    }
    scores, actions = session.run(["option_logits", "act_logits"], feed)
    active_scores = scores[0, :count]
    if not np.isfinite(active_scores).all() or not np.isfinite(actions).all():
        raise ValueError("Non-finite Laya output")
    key = options[int(active_scores.argmax())][0]
    return int(key) if key != "none" and actions[0].argmax() == 0 else None


def corroborating_candidate(task, candidates):
    # Normalize case and whitespace only. Signs, punctuation and underscores
    # can distinguish different controls, commands or file names.
    supplied = " ".join(task.casefold().split())
    if re.search(r"\b(?:not|never|avoid|except|but|without)\b|n['’]t\b", supplied):
        return None
    found = []
    for candidate in candidates:
        label = " ".join(candidate["name"].casefold().split())
        if label and re.search(r'(?:^|[\s"“«(])' + re.escape(label) + r'(?=$|[\s"”»)]|[.,!?;:](?:\s|$))', supplied):
            found.append(candidate["id"])
    return found[0] if len(found) == 1 else None


def rank(session, tokenizer, task, candidates, scope, corroboration):
    forward = strict_choice(session, tokenizer, task, candidates, scope, corroboration)
    if forward != corroboration:
        return {"status": "abstained", "suggestion": None}
    reverse = strict_choice(session, tokenizer, task, candidates[::-1], scope, corroboration, absent_first=True)
    # Keep all other verified controls in state. Only the literal match and
    # abstention are choices, in both positions, so no wrong sibling can win.
    if reverse != forward:
        return {"status": "order_dependent", "suggestion": None}
    return {"status": "corroborated", "suggestion": forward}


def preview(request, directory):
    task, candidates = request["task"], request["candidates"]
    candidate = corroborating_candidate(task, candidates)
    label = request.get("visible_label")
    if candidate is None or (label is not None and not any(
            node["id"] == candidate and node["name"].split() == label.split()
            for node in candidates)):
        return {"status": "insufficient_label_evidence", "suggestion": None}
    session, tokenizer = load_laya(directory)
    return rank(session, tokenizer, task, candidates, request["scope"], candidate)


def main():
    mode, directory = sys.argv[1:]
    wire = sys.stdin.buffer
    header = wire.readline(65_537)
    if len(header) > 65_536:
        raise ValueError("request header exceeds its limit")
    request = json.loads(header)
    directory = Path(directory)
    if mode == "ocr":
        result = scan_crops(wire, request, directory)
    elif mode == "laya":
        result = preview(request, directory)
    else:
        raise ValueError("unknown perception request")
    print(json.dumps(result, separators=(",", ":")))


if __name__ == "__main__":
    main()
