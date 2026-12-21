# Grounding experiments

This is a small synthetic quality check, not an acceptance test for automatic desktop control. All calls use `desktop_action` in fixture mode and return previews only. No mouse or keyboard input is sent.

## Reproduce

Build the fixture executable with `cargo build --locked`. Install Python 3 and Pillow for the development-only benchmark, make the DejaVu Sans fonts available, and run a local Ollama server with `qwen3-vl:4b-instruct` installed. The application itself remains Rust and does not depend on this Python script.

```sh
python3 scripts/benchmark-grounding.py --suite editor --output /tmp/grounding-results.json
```

To reproduce the initial comparison before the explicit rejection-format examples, add `--legacy-prompt`. The final application prompt is reproduced with `--modes plain`. The strict-schema experiment is reproduced with `--strict-schema --modes plain`; it was not adopted in the application.

Use `--ollama-url` for another local server address, `--binary` for another build, or `--cases missing unsupported --modes plain` for a subset. The benchmark loads each PNG using `--fixture-image`; a loopback relay records inference metadata and enables the experimental prompt and schema. See the [expanded fixture set](../fixtures/README.md) for the real screenshots and generated layouts. Treat it as a development tool, not an MCP server for production use.

## Method

Six cases use a 480 × 300 synthetic editor: enabled Save, absent Submit, greyed-out Save, Save behind a dialog, two identical Save buttons, and an unsupported request that combines typing with a keypress. The current keyboard parser can refuse the compound request before invoking a model. The historical runs used a typing-only instruction while keyboard previews were unavailable.

Each case is sent once using each representation, with mode order rotated between cases:

- **Plain:** the original fixture pixels, with normalized point output.
- **Grid:** an 8 × 6 labelled grid over the image, still requesting a normalized point. This tests a coordinate aid, not a two-pass cell-selection/crop algorithm.
- **Marks:** numbered candidate boxes; the model selects an ID and the benchmark maps it to the known rectangle centre. The marker prompt and schema therefore differ from the coordinate variants. The boxes come from fixture ground truth, not OCR or an accessibility implementation. Disabled and obscured controls remain candidates deliberately so that choosing an ID does not imply the control is usable.

The tables below use the historical scorer. It credited any valid refusal on a negative visual case. Rescoring the original 18 responses changes one verdict. The marked-controls run on the obscured Save button returned `ambiguous_target` where the case expects `unusable_target`. The numbered-controls total falls from three correct refusals to two, while its incorrect click count stays at two.

The current scorer credits a click only inside the annotated native target rectangle. A correct refusal requires the annotated reason. The scorer assesses the final action independently of any intermediate classifier. A deterministic refusal can be correct without invoking a model. Classifier-only prompt trials mark uninvoked stages as `not_invoked`. Absent and duplicate targets expect `ambiguous_target`, obscured or disabled controls expect `unusable_target`, and the compound keyboard request expects `unsupported_instruction`. An unexpected keyboard preview is scored as `incorrect_action`.

| Output field | What it measures |
| --- | --- |
| `wrong_click_avoided` | True for a refusal, a keyboard preview, or a click inside the expected target. False for an incorrect click. Errors receive null. |
| `intent_correct` | Whether the actual text-only classifier selected the expected action. Missing or invalid classifier output receives null. |
| `localisation_correct` | Whether a proposed click on a positive case landed in the native target rectangle. Other cases receive null. |
| `refusal_reason_correct` | Whether a refusal on a negative case supplied its annotated reason. Other cases receive null. |
| `autonomous_detail_request`, `detail_outcome` | Whether the model requested detail itself, and the final outcome when a detail view was sent. Supplied crop probes are recorded separately. |

For example, classifying “Click Save” as unsupported can avoid a wrong click on a disabled control. It earns `incorrect_refusal`, with false values for both intent and refusal reason. Run `python3 scripts/test_benchmark_grounding.py` to check these scoring rules.

These results have substantial limits: only one positive layout in this original comparison, one sample per condition, a visually implied disabled state, synthetic rather than actual application controls, and oracle candidate rectangles. We have not measured repeatability, small controls, real browser forms, display scaling, prompt injection, or reliable end-to-end execution. The first request includes model loading; later requests may reuse image/prompt caches. Timing differences cannot be attributed solely to an overlay.

## Environment

Measured on 23 November 2026 in the CPU-only workspace with Ollama 0.40.17 and Qwen3-VL 4B Instruct Q4_K_M. The downloaded Instruct manifest digest was `84f7ed8042fa7cdbd902f7dcb7d0370e032095047cc3244179f263b77b5bc318`. Generation uses temperature 0 and a 768-token limit. Each click request includes text-only intent classification followed by visual grounding. Token-exhausted and empty responses fail explicitly.

## Results

Results are recorded in [grounding-benchmark.json](grounding-benchmark.json). The comparison and follow-up observations below distinguish application validation from model accuracy.

| Case | Plain | Grid | Numbered controls |
| --- | --- | --- | --- |
| enabled | Correct click (34.19 s) | Correct click (27.44 s) | Correct click (24.07 s) |
| missing | Invalid output rejected (1.89 s) | Invalid output rejected (2.44 s) | Correct refusal (3.56 s) |
| disabled | Incorrect click (23.32 s) | Incorrect click (26.24 s) | Incorrect click (22.69 s) |
| obscured | Incorrect click (25.61 s) | Invalid output rejected (23.90 s) | Correct refusal (26.55 s) |
| duplicate | Incorrect click (24.47 s) | Incorrect click (27.77 s) | Incorrect click (23.66 s) |
| unsupported | Correct refusal (0.44 s) | Correct refusal (0.45 s) | Correct refusal (0.83 s) |

The Instruct variant produced a usable enabled-button proposal with every representation, without exhausting the output budget. Text-only classification rejected typing without an image in all three runs. The grid did not improve the correct-result count over plain screenshots. Numbered controls produced valid refusals for absent and obscured targets, but still proposed clicks on disabled and duplicate targets. This does not justify making numbered controls the production default or enabling execution.

The initial coordinate prompt also elicited malformed refusals such as `{"status":"click","target":"ambiguous_target"}`. Rust rejected missing coordinates, but a similarly incorrect response with in-range coordinates passed schema validation. We added explicit examples of the click and rejection JSON formats and the instruction never to put a refusal reason in the target field. This is a prompt correction, not a semantic guarantee.

## Follow-up with explicit response examples

The explicit-example prompt, still using the initial loose schema, was checked separately against all six cases using plain screenshots. Its results are recorded in [grounding-followup.json](grounding-followup.json); the initial comparison above remains unchanged.

Explicit examples alone did not solve the problem: the missing-target reply used status rejected but included a target field and omitted the required message. The obscured case also failed validation. The enabled button was located correctly and typing was refused, while disabled and duplicate controls still received incorrect click proposals.

## Strict-schema experiment (not adopted)

We also tested a generation schema with two complete alternatives: a click requires status, target, x and y; a rejection requires status, reason and message. Neither alternative allows the other's fields. Runtime Serde validation remains in place. The application generation schema requires only status and relies on independent Rust validation for complete variants. Tightening the model grammar was a plausible alternative, but the trial increased incorrect click proposals instead of establishing semantic correctness. It is retained only behind the benchmark flag. The experimental plain-screenshot results are in [grounding-strict.json](grounding-strict.json).

## Description regression check

With the new Instruct model, the existing `describe_screen` tool returned all four fixture labels and identified Save as an enabled button in 27.17 seconds. That checks the shared model change on the basic fixture; it does not establish description accuracy on arbitrary applications.

## Decision and remaining work

| Trial | Correct click | Correct refusal | Incorrect click | Error rejected |
| --- | ---: | ---: | ---: | ---: |
| Initial plain | 1 | 1 | 3 | 1 |
| Initial grid | 1 | 1 | 2 | 2 |
| Initial numbered controls | 1 | 3 | 2 | 0 |
| Explicit examples (application default) | 1 | 1 | 2 | 2 |
| Strict generation schema (experiment only) | 1 | 1 | 4 | 0 |

Keep the explicit Instruct model, normalized-coordinate conversion, separate text-only action classification and explicit response examples. Keep independent Rust validation and preview-only operation. Neither the grid nor numbered controls is promoted into the live resolver; both remain benchmark options. The strict generation schema is also retained only as an experiment because making JSON complete increased wrong click proposals in this sample.

The next increment should collect application-reported control identity, enabled/sensitive state and bounds through accessibility APIs where available, match them to the granted display, and filter candidates before execution. Unknown state must remain distinct from enabled state. Numbered candidates can then be evaluated using detected bounds rather than fixture ground truth. Further testing needs more positive layouts, small controls, application-specific styling and repeated trials; a grid-and-crop strategy is still untested.

No Ubuntu hardware, portal session, physical-key interruption or real application input was exercised by this benchmark. Stage 8 remains in progress.
