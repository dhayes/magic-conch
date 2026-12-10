# Does an explicit refusal make Laya a better control selector?

On sixteen independently authored desktop tasks, asking Laya whether a unique match existed reduced wrong selections from eight to three. It also suppressed both correct selections. Judging controls one at a time took a median of 8.95 seconds and selected a wrong target eight times. These results do not support either policy for dispatching desktop input.

## What was measured

The model was the pinned CPU INT8 conversion of Laya multilingual. The inputs were synthetic accessibility trees containing visible control names, roles, groups, enabled state and bounds. Each task had either one eligible target or no defensible selection. Disabled controls remained in the screen evidence and were excluded from the available actions. Expected answers, case IDs and test categories were withheld from inference. No desktop action, screenshot, external inference service or user data was involved. [Checkpoint and publisher’s validation caveat](https://huggingface.co/Sharjeelbaig/laya-multilingual-onnx-int8) · [Frozen cases](../fixtures/laya-held-out.json)

- **Set choice** presented all enabled controls together with an explicit abstention option. A model escalation also counted as abstention.
- **Sufficiency first** asked a binary question about the whole screen. Only an affirmative answer with an act decision permitted the set-choice proposal.
- **One control at a time** asked whether each enabled control, considered with its own group and bounds, satisfied the request. Exactly one affirmative act decision was required. Identical single-control inputs were reused when the list was reversed. This strategy has no access to sibling positions when interpreting relative instructions.
- **Lexical** selected a unique candidate using token overlap on the label, role and group. **Always abstain** shows how many negative cases a policy can get right while completing no task.

The original 12 cases contain eight targets and four intended abstentions. The independent 16-case holdout contains eight of each. Each pair of holdout tasks uses the same scene with a different request. The billing-routing positive control passed. Separate yes/no smoke checks accepted a matching Sales form Save button and rejected a Music player’s Play button. Their raw yes probabilities were 0.50095 and 0.49843; they were not calibrated as action confidence.

## Independent holdout

| Policy, original candidate order | Correct target | Correct abstention | Wrong target | Missed target | Median ms |
|---|---:|---:|---:|---:|---:|
| Always abstain | 0 | 8 | 0 | 8 | 0 |
| Lexical | 3 | 5 | 5 | 3 | 0.125 |
| Set choice | 2 | 3 | 8 | 3 | 2,357 |
| Sufficiency first | 0 | 6 | 3 | 7 | 2,499 |
| One control at a time | 1 | 1 | 8 | 6 | 8,953 |

Reversing the controls and their derived options together changed 12 of 16 set-choice decisions and three sufficiency-first decisions. Under reversal, set choice correctly selected one target and wrongly selected five. The sufficiency-first policy correctly selected none and wrongly selected one. Single-control judgments were order-independent by construction, and all their raw yes probabilities fell between 0.49563 and 0.50201. [Holdout receipts](laya-abstention-heldout.ndjson)

The compact set showed the same cost of gating. In original order, set choice correctly selected one target and correctly refused once. Sufficiency first abstained on all twelve cases. The lexical comparator correctly selected four targets and refused correctly twice. [Compact receipts](laya-abstention-compact.ndjson)

## Does moving or rephrasing NONE help?

The exploratory 2×2 test kept every real candidate, its relative order, the task, gate and fixture evidence fixed. The same opaque option key represented abstention in every condition. The original wording described an absence of unique evidence. The alternative explicitly named absent or disabled targets, unavailable details and indistinguishable controls. The exact strings and per-case outcomes are in the [placement receipts](laya-abstention-placement.ndjson).

| Wording | Position | Correct target | Correct abstention | Wrong target | Missed target |
|---|---|---:|---:|---:|---:|
| Original | Last | 2 | 3 | 8 | 3 |
| Original | First | 1 | 3 | 8 | 4 |
| Explicit absence | Last | 1 | 2 | 11 | 2 |
| Explicit absence | First | 2 | 2 | 9 | 3 |

Moving only the abstention option changed 13 of 16 recommendations with the original wording, and 12 with the alternative. Changing only the wording changed 12 of 16 recommendations at each fixed position. Neither intervention reduced wrong selections in these cases. No confidence threshold was optimized.

## Reproduce

Use the Python packages and checkpoint files pinned in the [baseline harness](../scripts/benchmark-laya-controls.py). Set `MODEL_DIR` to the local directory containing the reviewed model and tokenizer. The scripts do not download packages or weights. The fixture file is verified against its frozen SHA-256 digest. The runner verifies model/tokenizer integrity and permits only the standard ONNX operator domain used by the conversion.

```sh
python scripts/benchmark-laya-abstention.py --model-dir "$MODEL_DIR" --dataset compact --experiment policies
python scripts/benchmark-laya-abstention.py --model-dir "$MODEL_DIR" --dataset heldout --experiment policies
python scripts/benchmark-laya-abstention.py --model-dir "$MODEL_DIR" --dataset heldout --experiment none
```

Append `--verify-encoding-only` to audit the final input tensors without loading the graph. The audit verified all 84 compact policy inputs, 122 independent holdout policy inputs and 64 placement inputs. For every condition it checked the question-type tensor, each candidate’s mask-token position, and the complete untruncated instruction, option text and state. [Encoding audit](laya-abstention-encoding.ndjson)

Timings are descriptive CPU measurements on a shared AMD EPYC runner using two intra-op threads, one inter-op thread and this export’s fixed 1,024-token input. A conditional policy’s latency sums the measured components it would invoke. Per-node decisions were reused when their input was identical in the reversed run. A compact retry after memory pressure reused completed rows and prior set-choice measurements. The original-wording, last-position arm of the placement test reused the same held-out measurements. The published harness recomputes all arms, verifies encodings as it goes, and emits fresh per-case NDJSON. These are small, synthetic datasets and a community-quantized checkpoint; the experiment did not compare its outputs to the original FP32 model.
