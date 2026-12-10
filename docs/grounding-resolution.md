# Warm screenshot resolution benchmark

This experiment times one natural-language click preview through the Rust fixture MCP server. Three screenshots exercise different failure modes. Vivaldi has a text-labeled Search button on a 3,306 × 2,235 screen, LibreOffice Writer has a 25 × 29 pixel printer icon on a 1,920 × 1,080 desktop, and Cyberduck has a disabled Disconnect control on a 1,948 × 1,034 desktop. A successful Cyberduck result requires a valid refusal. A malformed reply counts as an error.

## Measurements

| Model | Longest edge (px) | Median end-to-end (s) | Median image and prompt (s) | Median visual reply (s) | Enabled hits | Disabled refusals |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4B | 960 | 29.0 | 25.7 | 1.7 | 1/2 | 0/1 |
| 4B | 1,280 | 28.9 | 25.0 | 1.2 | 1/2 | 0/1 |
| 4B | 1,600 | 34.5 | 32.5 | 1.6 | 2/2 | 0/1 |
| 2B | 960 | 18.2 | 16.7 | 0.7 | 1/2 | 0/1 |

Every configuration found Vivaldi's Search button and proposed clicking Cyberduck's disabled Disconnect button. Only the 4B model at 1,600 pixels hit Writer's printer icon, on the left edge of its annotated rectangle. The warm 1,600-pixel Vivaldi call took 44.93 seconds in this run. The fastest configuration still exceeded the 2–5 second target for an interactive command. These results support keeping local action resolution optional and preview-only. The same three commands on GPU hardware would give a direct comparison.

End-to-end time covers the text-only intent call, the visual grounding call, MCP and local relay overhead. Image and prompt time is Ollama's visual-call `prompt_eval_duration`, which combines image and text processing. Reply time is that call's `eval_duration`. The fixture PNG was resized and saved before the timed request. Each reported median covers three distinct cases, with one measured attempt per case and configuration. This is a small diagnostic sample. [Raw responses, per-call timings, dimensions and coordinates](grounding-resolution.json).

## Method

The workspace ran Ollama 0.40.17 on an AMD EPYC 9V45 CPU. Both Q4_K_M models used four inference threads and a 4,096-token context. The Ollama model digest prefixes were `84f7ed8042fa` (4B) and `afc393e3572c` (2B). We ran one unmeasured preview on a different screenshot immediately before each model's series. All measured requests ran sequentially, at temperature zero, using the default application prompts and plain screenshots. The resize preserved the aspect ratio and used Lanczos filtering. The benchmark maps each proposed point from view pixels to original pixels and checks it against the inclusive native bounds. All actions used fixture preview mode.

Both runners started with `--image-min-tokens 1024` and logged a minimum image area of 1,048,576 pixels. Both 960 × 540 and 1,280 × 720 fall below that area, so reducing the supplied dimensions need not reduce the internal vision workload proportionally. This setting describes the runtime used for this trial.

## Run the comparison today

The measurements above used the single-view resolver. For new runs the benchmark passes the original fixture to Rust, which resizes the overview once and retains the native pixels for detail. The relay checks the first visual request against the expected PNG dimensions and logs all image sizes. If the executable silently caps both 1,280 and 1,600 at 960, the benchmark stops. A model-requested second view can change total latency. Use the recorded revision and its script to reproduce the historical method.

Start Ollama with a 4,096-token context window, the selected model installed and no concurrent inference. From the repository root, build the default Rust binary and repeat the following commands for each model. The example uses the default Ollama port.

```bash
cargo build
model=qwen3-vl:4b-instruct
python3 scripts/benchmark-grounding.py --suite screenshots --modes plain --model "$model" \
  --cases macos-hello-click --output /tmp/grounding-warmup.json
for size in 960 1280 1600; do
  python3 scripts/benchmark-grounding.py --suite screenshots --modes plain --model "$model" \
    --max-edge "$size" --cases ubuntu-writer-print macos-cyberduck-disabled-disconnect macos-vivaldi-search \
    --output "/tmp/${model}-${size}.json"
done
```

For the smaller-model follow-up, set `model=qwen3-vl:2b-instruct` and run the warm-up and 960-pixel comparison.

## Qwen3.5-4B follow-up

We ran the same three previews with `qwen3.5:4b` (Ollama digest `d8b0f5e9760c`, Q4_K_M). Each size had one warm-up on the Hello fixture. We used the same CPU workspace, four inference threads, 4,096-token context, application prompts and `think: false` setting. To reproduce, set `model=qwen3.5:4b` in the commands above and run each edge cap after warming the model.

| Longest edge (px) | Median end-to-end (s) | Median visual prompt (s) | Median visual reply (s) | Enabled hits | Disabled refusals |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 960 | 15.8 | 12.3 | 1.3 | 1/2 | 0/1 |
| 480 | 7.1 | 4.6 | 1.2 | 0/2 | 0/1 |

At 960 pixels, the older Qwen3-VL-4B-Instruct took 29.0 seconds versus 15.8 seconds for Qwen3.5-4B. Both found Search, missed the printer and proposed a click for disabled Disconnect. Qwen3.5 placed its Disconnect proposal at the left edge of the image. The newer runner reported a minimum image area of 8,192 pixels. The visual prompt for Writer contained 755 tokens, down from 1,273 on the older runner. Each configuration has one attempt per case. [Per-case timings, replies and native click points](grounding-qwen35.json).

At 480 pixels the median fell to 7.1 seconds. Both enabled clicks missed and the model still proposed a click on the disabled-control case.
