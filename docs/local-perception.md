# Choosing local evidence for desktop tasks

The Ubuntu Xorg preview lets a trusted client inspect the display the user shared and operate it under a revocable grant. For an identifiable control, the cheapest useful observation is often its current role, name, state and containing group. For a photograph or a custom-drawn canvas, pixels can be the only useful observation. The client can already request them directly.

A historical comparison on the same GTK form illustrates the distinction between local processing and user wait time. Accessibility reduced screenshot requests from four to zero and result bytes from 184,828 to 10,336. The two individual runs took 30.9 and 32.5 seconds. The repository's warm Firefox trials put exact field lookup at 22.85 ms median. In a separate Radeon laptop study, Qwen3-VL 2B took 9.66 seconds median to answer a visual question and answered nine of twelve exactly. These measurements cover different tasks. [Accessibility qualification](accessible-window-qualification.md) · [Local vision measurements](vision-latency.md)

## In the sharing app

- `inspect_window` with `match_status: true` checks an exact visible native status-bar message in the focused shared window. `desktop_steps` can make the same check as the trailing observation. To establish an operation's outcome, use a status message tied to the expected item or compare before and after the operation.
- `locate_screen_text` finds a literal label on the shared display. Supply one search area or up to eight already known text rectangles to reduce the pixels that reach the recognizer. An unavailable PP-OCR engine or an empty PP-OCR result can fall back to Tesseract within the same crop. A missing result can come from recognition errors. Duplicate matches remain visible in the reply.
- `suggest_window_control` reads enabled controls in one verified group and role. With `visible_label`, Magic Conch checks native names and runs OCR only on unnamed non-editable candidates with verifiable bounds. The reply keeps native labels and OCR evidence distinct. The `verify_with_laya` preview is a separate opt-in check of one independently matched accessible label against abstention in both option orders. The panel checks the candidates again following OCR or model work.

All three calls are read-only and use the panel's current grant. OCR results and model suggestions carry no authority to send input. [Tool arguments and result fields](tool-reference.md)

The Linux panel batches up to eight image crops into one PP-OCR worker invocation. It keeps the queries and bounds separate, loads weights once for that request and exits. A fallback remains local to its crop. A control suggestion with an explicit label can only receive Laya corroboration if the literal task evidence and that label agree. Neither an OCR match nor a model suggestion is an input reference.

## Enable local engines

Install the system OCR engine and English language data on Ubuntu to use `locate_screen_text` with the Linux sharing build.

```sh
sudo apt install tesseract-ocr tesseract-ocr-eng
```

PP-OCR and Laya are optional. Put their Python dependencies in a dedicated local environment and download the pinned files explicitly. The panel loads them on request from the configured local directories, verifies the bytes before inference, and uses the CPU. The application package contains no weights.

```sh
python3 -m venv ./perception-venv
./perception-venv/bin/python -m pip install 'onnxruntime==1.22.1' 'tokenizers==0.21.4' numpy scipy Pillow PyYAML
asset_dir="${XDG_DATA_HOME:-$HOME/.local/share}/magic-conch/perception"
mkdir -p "$asset_dir/ppocr" "$asset_dir/laya/tokenizer"
ppocr=https://huggingface.co/PaddlePaddle/PP-OCRv6_tiny_rec_onnx/resolve/2612ab37152ae0a677521bae4e1e3d4fb4cf7c30
laya=https://huggingface.co/Sharjeelbaig/laya-multilingual-onnx-int8/resolve/568737f5e9dfbf7e8719b6b1d52944d7942d5e10
for file in inference.onnx inference.yml; do curl -fL "$ppocr/$file" -o "$asset_dir/ppocr/$file"; done
for file in model.onnx tokenizer/tokenizer.json; do curl -fL "$laya/$file" -o "$asset_dir/laya/$file"; done
export MAGIC_CONCH_PERCEPTION_PYTHON="$PWD/perception-venv/bin/python"
export MAGIC_CONCH_PP_OCR_MODEL_DIR="$asset_dir/ppocr"
export MAGIC_CONCH_LAYA_MODEL_DIR="$asset_dir/laya"
linux-desktop-mcp --desktop-ui
```

For source builds, use the built `target/debug/linux-desktop-mcp` instead of the installed command. Set the environment on the **panel** process. Open the panel from that terminal after closing any running instance. Omitting either model directory leaves that engine unconfigured. Tesseract continues to work independently. For a local fixture connection, set the environment on the process running `--fixture`. [PP-OCR weights](ppocr-tiny-manifest.json) · [Laya model card and INT8 validation caveat](https://huggingface.co/Sharjeelbaig/laya-multilingual-onnx-int8)

## Other applications

- Check a named save, export or synchronization message with native status evidence. Add a file or application-state check when a prior message could still be present.
- Read a button label, numeric value or error message from a small region of a custom-drawn or inaccessible app. Keep an enclosing view or screenshot for duplicate labels and visual context. Recognition depends on the configured engine's language coverage.
- Use Laya as a local second opinion on already scoped evidence, or replay synthetic app tasks to identify which labels, roles and groups need better accessibility coverage. A disagreement can be a reason to inspect another control or ask the user before sending input.

## Scoped Laya verification

The follow-up supplied an explicit group and role for each of the 16 frozen requests. Controls outside that group and disabled controls were excluded. Missing or ambiguous groups supplied no choices. This qualifies the policy given caller-provided scope. It does not measure whether a client can discover that scope. Both the pinned INT8 export and the corresponding FP32 export used the same tokenizer and evidence.

| Policy | Correct hints / 8 | Correct abstentions / 8 | Wrong hints | Missed valid hints |
| --- | ---: | ---: | ---: | ---: |
| Unique candidate in scope | 3 | 7 | 1 | 5 |
| Unique literal label in the task | 3 | 8 | 0 | 5 |
| INT8, choice stable across both orders | 3 | 7 | 2 | 4 |
| FP32, choice stable across both orders | 4 | 6 | 3 | 3 |
| INT8, verify a literal match against absence | 3 | 8 | 0 | 5 |
| FP32, verify a literal match against absence | 3 | 8 | 0 | 5 |

In the opt-in preview, all verified candidate fields remain in the model's evidence. The selectable options are the independently matched literal label and abstention. The worker swaps the two option positions and requires agreement. In this set it corroborated three clear requests without expanding coverage over the literal filter. The models still made stable wrong choices in the broad-choice test, including choosing a 12-hour clock for a request for military time. This supports an optional second opinion and leaves general semantic selection unqualified. Re-run the comparison with `scripts/benchmark-laya-scoped.py --model-dir …` and add `--fp32-reference` with the pinned FP32 bundle. [FP32 export](https://huggingface.co/Sharjeelbaig/laya-multilingual-onnx/tree/fee2307e586ce4c991227b1428440d1753bbee93) · [Frozen cases](../fixtures/laya-held-out.json)

A bounded fine-tuning experiment can use synthetic pairs on a Colab GPU and evaluate the checkpoint on a local CPU. Keep the 16 frozen examples and entirely new apps out of training. Include rejected, disabled and genuinely ambiguous targets, shuffle candidate order during training, and compare actual selections, abstentions, order stability and latency against the deterministic matcher. Free GPU availability and runtimes vary. [Google Colab resource limits](https://research.google.com/colaboratory/faq.html#resource-limits) · [Browser model training project](https://github.com/ChenneyZhuang/laya-browser-agent)

A separate synthetic trial asked the same INT8 model to recommend an evidence source without exposing any window data or pixels. The two-order policy got four of 20 requests right and proposed an evidence source on three of the four requests that required abstention. The application keeps evidence choice tied to the caller's request and the current grant. Reproduce the comparison with `scripts/benchmark-laya-observation-route.py --model-dir …`.

## Product decisions

| User task | Choice and alternative | Cost, risk and acceptance |
|---|---|---|
| Find or operate a known control | Retain exact accessible name, role and group reference. Recheck the live target at dispatch. | Already available on supported X11 providers. Keep duplicate labels distinct, refuse ambiguous targets and verify application state in qualification. |
| Check whether a familiar native status message is visible | Ask for the exact expected label on the shared, focused native window. A screenshot is the fallback when the application supplies no verifiable status. | One read-only lookup. A visible “Saved” message can predate the current operation. Use fresh application-specific evidence to establish which file was saved. No clipboard, document body or editable value is needed. |
| Choose among plausible controls described in different words | Evaluate a local Laya choice against a compact list, including an explicit abstention option. A lexical shortlist is the cheap comparison. | Wrong choices on a small challenge set disqualify unattended activation. A future advisory ranking must reduce decisions on held-out tasks across apps, languages and provider failures before adding a runtime. |
| Find literal text when the provider is unavailable | Use scoped text recognition when the search region is independently known. | Duplicate labels, disabled controls and background windows can all produce valid OCR. Use matches as observations and inspect the context before acting. |
| Check whether a slow operation finished | Explore subscribing to a scoped accessibility event, then rereading the expected visible state before replying. | Defer until a trace shows repeated polling on a real app. Events can coalesce or be missed. Cancel on revoke, ignore other windows and retain a bounded timeout. |
| Interpret appearance or an unlabelled canvas | Keep explicit pixels and optional local vision. | Judge by the correct final answer and host turns. Full-screen inference on every interaction adds latency even when accessibility already contains the answer. |

## Jev and Laya

TypeSafe's hosted Jev takes state and typed questions, including choosing an item from a supplied list. Its experimental image API can propose bounding boxes. Sending a user's screen or accessibility data to a new service would change the sharing contract. [TypeSafe introduction](https://docs.typesafe.ai/introduction) · [Image API limitations](https://docs.typesafe.ai/primitives/box)

Laya offers local, open-weight typed decisions. The classic text encoder can rank accessibility candidates, while newer readers can take media. The published macOS computer-use project demonstrates the element-table approach with AX and a local driver. Magic Conch already has a session-bound Linux reader and a user-supervised input path. Reusing the decision idea would need only a read-only list of verified candidates. A score grants no permission, and a visible label can contain misleading instructions. The upstream model card lists Apache-2.0. Any future distribution would need a review of the particular checkpoint, conversion, tokenizer and runtime. [Laya](https://huggingface.co/convaiinnovations/laya) · [macOS example](https://github.com/ChenneyZhuang/laya-computer-use)

## Offline experiments

The selection experiments reuse twelve synthetic tasks from the project's earlier Qwen text-only trial. They include two similarly named controls, a disabled target, an absent target and misleading text. They are small challenge tests, separate from a real desktop acceptance run.

- A lexical ranker compared label words and group context, refused ties and excluded disabled controls. On the compact cases it selected four correct targets and correctly abstained twice. It missed three valid targets and picked three wrong controls. Adding 48 unrelated controls gave the same decisions. Reversing the candidates preserved every prediction. Use this experiment to test ranking proposals, never as the input path. Run `python3 scripts/benchmark-control-ranking.py`.
- Tesseract 5.5.0 with English data processed 37 full-screen fixture cases three times each. Of 28 valid targets, 13 had a unique correct match, seven had several matches, and eight had none. Two of nine refusal cases still yielded a unique match, both on disabled controls. Median elapsed time including process startup was 437 ms, p95 2.59 seconds. This is a different task from recognizing a line inside a supplied crop. Run `python3 scripts/benchmark-literal-ocr.py --help` for the setup and command. [Per-case OCR results](literal-ocr-results.ndjson)

### Laya CPU trial

We ran a pinned community INT8 conversion of the classic multilingual checkpoint locally through ONNX Runtime. One positive control classified the publisher’s Urdu refund request as billing. We then passed each of the twelve compact GUI tasks and its observed candidate list to the model. The expected answer was withheld. Only enabled candidates and an explicit abstention were selectable. The actual controls, free-form request and group context were repeated in the state.

| Decision method | Correct in fixture order | Correct with controls reversed | What changed |
|---|---:|---:|---|
| Local Laya, two CPU inference threads | 2/12 | 4/12 | Seven decisions changed when the observed controls and their derived options were reversed |
| Deterministic lexical ranking | 6/12 | 6/12 | All decisions stayed the same |
| Earlier Qwen3.5 0.8B text pilot | 3/12 compact | Unmeasured | Captured on the reference laptop with a different prompt and runtime |

In the original order Laya made one correct selection, one correct abstention, six wrong selections and four unnecessary abstentions. It identified the ordered photo but chose the wrong Save group and an incorrect enabled sibling for the disabled-target task. Median warm calls took 2.124 seconds in original order and 2.273 seconds reversed on this AMD EPYC 7763 runner. The lexical ranker took about 11 microseconds in the same comparison. The export executes a fixed 1,024-token padded input. Load time, native tree construction and client round trips are separate. One quantized conversion and twelve cases justify rejecting this configuration for automatic selection. A GUI-trained checkpoint or different reader would need its own measurement. The production binary gains no model dependency.

[Raw predictions, timings and pinned hashes](laya-control-ranking-results.ndjson) · [Offline reproduction](../scripts/benchmark-laya-controls.py) · [Conversion and limitations](https://huggingface.co/Sharjeelbaig/laya-multilingual-onnx-int8) · [Earlier Qwen pilot](screen-observation-plan.md#text-only-pilot)

## Where to use OCR

For an unnamed accessible control, start with the smallest region whose screen, coordinates and current state can be verified independently. The offline tool can test for words in a supplied PNG and report which supplied region IDs matched. Looking for “Save” can also match “Save As”. A disabled button can have a perfectly legible label. [Known-region tool, measurements and examples](ocr-candidate-boxes.md)

When only pixels are available, region discovery and text recognition have to be evaluated together. A PaddleOCR user reported that splitting large screenshots helped. The discussion also records version differences in the slicing API. Our image-derived experiment uses native-resolution proposals from the screenshot and measures duplicate and disabled labels. [Practitioner discussion](https://github.com/PaddlePaddle/PaddleOCR/discussions/14677) · [Region tool, results and failure cases](ocr-regions.md)

An upstream PaddleOCR user reported losing edge characters in tight crops. To test how much these results depend on the supplied bounds, we moved all four edges of every candidate by two native pixels, keeping the query and expected ID fixed. Shrinking each box gave 21/27 correct unique hints, unchanged boxes gave 19/27 and expanding gave 18/27. The corresponding unique hints on disabled or otherwise ineligible requests were 2/4, 2/4 and 1/4. These annotation-based variants are an exploratory sensitivity check. They establish no universal padding setting. Reproduce with `python3 scripts/benchmark-ocr-box-margins.py --weights "$model_dir"`. [Upstream crop discussion](https://github.com/PaddlePaddle/PaddleOCR/discussions/14787) · [Per-case results](ocr-box-margin-results.ndjson)

The pixel-only PP-OCRv6 tool runs the recognizer on every proposed region. Across 37 fixture queries it found 15 of 28 valid targets using a whole-line match, versus 13 with whole-frame Tesseract. Three of nine requests requiring refusal still produced one region. Median per-case latency was 130 ms with the recognizer loaded, compared with 455 ms for fresh Tesseract processes. Both read the same visible pixels. With the optional Tesseract fallback, PP-OCR missed on 16 of 37 cases and a second pass raised the result to 23/28 correct unique hints at 262 ms median. Four of nine refusal cases still yielded a single hint. The command identifies the source of each result because PP-OCR returns an entire proposal while Tesseract returns a word span. [Screenshot-only tool and timings](pixel-ppocr.md)

## Next qualification

1. On a real Ubuntu Xorg login, compare one known status check with the current screenshot path in Xed and a second native application. Count public calls, screenshots, elapsed time to a correct outcome, scope changes and empty or partial replies. Repeat on an app that uses a toast or custom-drawn status. GTK deprecated GtkStatusbar in 4.10, so measure provider coverage before expanding this feature. [GTK documentation](https://docs.gtk.org/gtk4/class.Statusbar.html)
2. Qualify visible, non-editable paragraph selection in Firefox. This could remove endpoint-finding and drag verification from copy tasks that previously took 10–13 calls. Require exact selected text, explicitly allowed selection method, visible range and unchanged clipboard before the user's Copy action. Compare with the existing pixel path when the provider is missing.
3. Measure scoped OCR end to end on additional native apps with unreliable accessibility labels. Include moved windows, duplicate or disabled matches, and blank regions. Compare successful answers and elapsed time with the screenshot path.
4. Revisit learned ranking only with a targeted checkpoint and held-out GUI traces. The separate macOS AX project's 12-case battery scored all three general Laya checkpoints at 0/12 for joint operation and element selection. Its browser sibling documents a browser-specific checkpoint. Evaluate domain transfer explicitly. [Desktop battery](https://github.com/ChenneyZhuang/laya-computer-use) · [Browser checkpoint](https://github.com/ChenneyZhuang/laya-browser-agent)

[Follow-up on Laya control selection](laya-followup.md) compares explicit absence choices, binary evidence checks and a browser-specialist checkpoint on paired target-present and target-absent tasks.
