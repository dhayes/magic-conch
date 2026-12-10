# Browser-tuned Laya on desktop control selection

The `cklxx/laya-browser` v19s checkpoint was fine-tuned to select browser operations and their targets. This experiment runs its original `decide(page, goal, history)` wrapper against synthetic accessibility controls. It measures the suggested target for one observation. Nothing is typed or clicked.

## Results

On the frozen hold-out, the model proposed an input on all eight tasks that required abstention in both candidate orders. For instance, the music channel's Mute control was disabled. The model chose Mute on the narration channel. On an ambiguous request to pause a backup, it chose Nightly in one ordering and Hourly in the other. Five of sixteen held-out target IDs changed with order.

| Cases | Candidate order | Correct target on positives | BLOCKED on negatives | Wrong target on negatives | Total correct | Median CPU decision |
|---|---|---:|---:|---:|---:|---:|
| Compact | original | 3/8 | 0/4 | 4/4 | 3/12 | 2.35 s |
| Compact | reversed | 4/8 | 0/4 | 4/4 | 4/12 | 2.16 s |
| Held-out | original | 6/8 | 0/8 | 8/8 | 6/16 | 2.55 s |
| Held-out | reversed | 3/8 | 0/8 | 8/8 | 3/16 | 2.47 s |

The positive-control task asked for text entry in a search field. Both runs proposed `TYPE_TEXT` on that field. Positive fixture scores count matching target IDs. The fixtures have no operation answer key. A negative fixture requires `BLOCKED`. The output records a claim of completion (`DONE`) separately. Pairing orders tests sensitivity and adds no independent task prompts.

The reported confidence describes the operation. For the erroneous narration proposal, the model reported 0.9074 confidence for `CLICK` in the reversed order. A target can still be wrong at this confidence. The experiment establishes neither probability calibration nor a safe threshold for input dispatch.

## Reproduce

Use Python 3.12 and these exact dependency versions in an isolated environment. The run used PyTorch's CPU build on Linux x86-64, float32 inference and two worker threads.

```sh
python -m pip install --index-url https://download.pytorch.org/whl/cpu 'torch==2.7.1+cpu'
python -m pip install 'transformers==5.17.0' 'tokenizers==0.23.3' 'safetensors==0.8.0'
hf download cklxx/laya-browser config.json model.safetensors modeling_laya_browser.py \
  tokenizer/tokenizer_config.json tokenizer/tokenizer.json \
  --revision 645cf366a2ae35f1086e8c20eff48f909bb49206 --local-dir ./laya-browser-weights
python scripts/benchmark-laya-browser.py --model-dir ./laya-browser-weights --suite compact
python scripts/benchmark-laya-browser.py --model-dir ./laya-browser-weights --suite held-out
```

Dependency and checkpoint acquisition require network access. The benchmark verifies SHA-256 digests for every loaded model file and runs offline. The checkpoint requires importing its pinned Python prediction wrapper. The weight file is 643,835,524 bytes. Peak resident process memory reached 2.19 GiB. Memory and timings are sample observations on a shared host running two CPU threads. They do not measure a live desktop, full task latency or GPU performance.

The adapter offers enabled observed controls as candidates, retains disabled controls in its page evidence, and includes each control's name, role, group, state and bounds. It offers text entry for text fields and the observed search comboboxes. Other enabled nodes offer a click. Browser-only navigation and scrolling are outside the fixture's action space. The native wrapper constructs separate questions for the operation and each available target type. Reversing the candidates preserves visible page text and geometry. Only observed page data and task text reach the model. The answer keys are used after prediction.

[Checkpoint and upstream browser benchmarks](https://huggingface.co/cklxx/laya-browser/tree/645cf366a2ae35f1086e8c20eff48f909bb49206) · [Raw held-out decisions](laya-browser-held-out.ndjson) · [Raw compact decisions](laya-browser-compact.ndjson)
