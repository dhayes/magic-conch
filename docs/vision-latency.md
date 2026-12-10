# Local vision latency pilots

The Ryzen AI 5 340 and Radeon 840M laptop ran bundled Ollama 0.40.17 on a dedicated loopback port with an isolated model store under `target/`. The image experiments used static fixtures.

## Focused questions on fresh frames

Qwen3.5 0.8B evaluated two questions on each of six fixtures. Each call changed a corner pixel after resizing to make the image prefix unique. The suite covers literal filenames and labels, small controls, visual identification, a disabled toolbar item, ambiguity, and missing evidence. It repeats the same question set at both sizes and rotates which fixture receives the cold load.

| Longest input edge | Cold wall time | Median warm wall time | Median warm prompt time | Image tokens | Exact matches |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 960 px | 6.670 s | 2.457 s | 2.243 s | 135–567 | 9/12 |
| 480 px | 4.820 s | 1.600 s | 1.315 s | 120–180 | 5/12 |

The 960 px run read the exact export filename and the volume, identified the flower and cone, and missed the Levels numeric field, a disabled control, and an ambiguous option. Reducing the edge to 480 px lost the export filename, volume, and flower. The runner completed all 24 calls. Each row has one cold request and eleven warm requests.

The Qwen3.5 GGUF tag had digest `de63045f29755`. Ollama reported 574,074,386 bytes of tracked model allocation and zero GPU bytes. The tracked allocation excludes some file-backed memory. The benchmark records AMDGPU GTT and VRAM usage before and after each request for system context.

The Qwen3-VL 2B export fixture used 1,044 actual image tokens at an 851 × 685 input. Ollama's pinned launcher applies a 1,024-token floor to Qwen3-VL. The first Vulkan pilot detected the Radeon with 691 MiB free and placed the text and projector models on CPU with a 96 MiB Vulkan compute buffer. Available system memory was 2.1–3.5 GiB during the initial trials, and CPU retries disconnected. The follow-up below ran after more memory became available. [Pinned Ollama runner](https://github.com/ollama/ollama/blob/v0.40.17/llm/llama_server.go#L1053-L1061)

### CPU and Radeon follow-up

Six serial runs evaluated the same 12 questions on fresh inputs capped at a 960 px edge. For each fixture and question, the input hash matched across all six runs. Runner logs confirmed that each request decoded its full image workload. Wall time measures the loopback Ollama request. A cold sample loads the model before answering the first question. Each warm median covers the remaining 11 questions while the model is resident. File caching can affect the cold timings.

| Model | Backend | Cold wall time | Median warm wall time | Median warm prompt time | Image tokens | Exact matches |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Qwen3-VL 2B | CPU | 17.261 s | 14.390 s | 14.157 s | 1,044–1,080 | 9/12 |
| Qwen3-VL 2B | Radeon and CPU | 17.945 s | 9.658 s | 9.268 s | 1,044–1,080 | 9/12 |
| Qwen3.5 0.8B | CPU | 5.413 s | 2.519 s | 2.267 s | 135–567 | 9/12 |
| Qwen3.5 0.8B | Radeon | 7.137 s | 1.586 s | 1.402 s | 135–567 | 9/12 |
| Gemma 4 E2B Q4_K_M | CPU | 13.563 s | 2.116 s | 1.796 s | 77–252 | 7/12 |
| Gemma 4 E2B Q4_K_M | Radeon and CPU | 18.956 s | 2.297 s | 1.882 s | 77–252 | 7/12 |

All three Radeon runs used Vulkan for the vision projector. Vulkan held 19 of 29 Qwen3-VL text layers, all 25 Qwen3.5 text layers and all 26 of its draft layers, and 28 of 36 Gemma text layers with all five of its draft layers. Total GTT usage at request boundaries rose from 4.61 to 7.01 GiB for Qwen3-VL, from 4.50 to 6.10 GiB for Qwen3.5, and from 4.42 to 6.89 GiB for Gemma. CPU runs stayed between 4.50 and 4.54 GiB. GTT is a system-wide AMDGPU counter. The CPU and Radeon runs did not always begin with the same free memory.

Both Qwen models read the export filename exactly. Qwen3.5 read the Cyberduck Search label and missed the Levels numeric field. Qwen3-VL read the field and missed Search. Gemma read all three and missed the flower and cone questions. All profiles missed the disabled-control and ambiguity questions. [Qwen3.5 0.8B](https://ollama.com/library/qwen3.5:0.8b) · [Gemma 4 E2B Q4_K_M](https://ollama.com/library/gemma4:e2b-it-q4_K_M)

Model digests started with `92dbba19ee0f` for Qwen3-VL, `de63045f2975` for Qwen3.5, and `b37049369adf` for Gemma. Gemma used explicit memory mapping on both backends.

## Prompt reuse and image preparation

On Qwen3-VL 2B, an exact repeat of the export filename question reused 1,192 of 1,193 prompt tokens. The CPU run took 34 ms for the warm prompt and 430 ms round trip. The Vulkan compute-only pilot also reused 1,182 of 1,197 tokens when the question changed from the filename to the top-right button. Both reused requests skipped image decoding and answered correctly. The partial Vulkan placement made its timing unsuitable as a full GPU reference.

The prefix suite primes image variants with known questions for four controlled combinations of frame and question equality. Two additional combinations use a one-token warmup request with an image and an empty question. Each changed frame differs from its paired seed by one input pixel. The benchmark compares completed requests in sequence. Cancellation, foreground competition, and end-to-end host planning overlap remain open.

Qwen3.5 0.8B completed the full matrix on the export fixture. Every query answered correctly. With the tested chat template and runner, an exact repeat reused the image prefix. A different question on an identical screenshot reprocessed all 567 image tokens. An image-only primer also reprocessed all 567 tokens when the question arrived, providing no saved prompt work in this setup.

| Input frame at query | Seed and query questions | Cached prompt tokens | Image tokens decoded on query | Prompt time | Wall time |
| --- | --- | ---: | ---: | ---: | ---: |
| Identical | Same | 718 / 722 | 0 | 48 ms | 471 ms |
| Identical | Different | 0 / 726 | 567 | 3,525 ms | 3,963 ms |
| One pixel changed | Same | 0 / 722 | 567 | 3,796 ms | 4,187 ms |
| One pixel changed | Different | 0 / 726 | 567 | 3,060 ms | 3,259 ms |
| Identical | Empty seed question | 0 / 726 | 567 | 2,877 ms | 3,038 ms |
| One pixel changed | Empty seed question | 0 / 726 | 567 | 2,879 ms | 3,032 ms |

## Scoped text and thumbnail classification

| CPU pilot | Cold initialization plus first inference | Median warm inference | Matches |
| --- | ---: | ---: | --- |
| PP-OCRv6 tiny text-line recognition | 53.946 ms | 5.000 ms | 18/18 on six crops |
| MobileCLIP2-S0 four-thumbnail selection | 982.028 ms | 141.127 ms | 24/24 labels and 6/6 second-dog selections |

The OCR run used ONNX Runtime 1.22.0 with one CPU inference thread and native-pixel boxes marked on the fixtures. The crops cover an export filename, a folder name, a numeric field, the player volume, and two controls. Timing includes preparing a crop and decoding its text. The fixture provides each crop's location. [Official PP-OCRv6 tiny recognition weights](https://huggingface.co/PaddlePaddle/PP-OCRv6_tiny_rec_onnx/tree/2612ab37152ae0a677521bae4e1e3d4fb4cf7c30)

The MobileCLIP2 run used two CPU inference threads and the OpenCLIP ONNX export. It classified four boxes from a 2 × 2 grid with two dogs, an astronaut, and a building. Supplied boxes arrive in reverse order. The benchmark sorts by position and selects the second predicted dog. The median includes preparing, classifying, and sorting a four-crop batch with label embeddings already computed. The six trials reuse the same photos at 96 px and 160 px. Browser thumbnail discovery and open-set image recognition remain unmeasured. [Apple model](https://huggingface.co/apple/MobileCLIP2-S0) · [ONNX export](https://huggingface.co/RuteNL/MobileCLIP2-S0-OpenCLIP-ONNX/tree/2a4361b) · [TorchVision sample photos](https://github.com/pytorch/vision/tree/v0.24.0/gallery/assets)

## Reproduce

Extract the Ollama 0.40.17 companion Debian package and run its binary on a separate local port with its own weights directory. The package is available from the release workflow or from `bash scripts/build-linux.sh --package`. If you downloaded it, use its local path in `runtime_package`. The CPU pilot enabled runner debug logging and used one runner slot with the optional host prompt archive disabled. Live telemetry or measurements from a busy server can affect the results. [Ollama environment settings](https://docs.ollama.com/faq)

```bash
runtime_package="target/linux-dev/linux-desktop-mcp-ollama_0.40.17-1_$(dpkg --print-architecture).deb"
mkdir -p target/vision-runtime
dpkg-deb --extract "$runtime_package" target/vision-runtime
runtime="$PWD/target/vision-runtime/usr/lib/linux-desktop-mcp/ollama/bin/ollama"
export OLLAMA_HOST="127.0.0.1:45829"
export OLLAMA_MODELS="$PWD/target/vision-model-store"
export OLLAMA_NO_CLOUD=1 OLLAMA_VULKAN=0 OLLAMA_IGPU_ENABLE=0
export OLLAMA_NUM_PARALLEL=1 OLLAMA_MAX_LOADED_MODELS=1 OLLAMA_DEBUG=1 LLAMA_ARG_CACHE_RAM=0
"$runtime" serve > target/vision-runner.log 2>&1
```

With the same `OLLAMA_HOST` in another terminal, pull the model tags into that local store. Run the fixture tests sequentially. The model suite unloads its selected model between edge sizes and reports the installed digest, cold and warm duration, exact-match counts, and individual calls. The optional debug log exposes decoded image tokens separately from prompt tokens. `--mmap` explicitly asks Ollama to map model weights when testing a memory-constrained host.

```bash
python3 scripts/benchmark-vision.py models --port 45829 --models qwen3.5:0.8b \
  --cases export editor levels crop cyberduck player --runner-log target/vision-runner.log
python3 scripts/benchmark-vision.py prefix --port 45829 --models qwen3.5:0.8b \
  --cases export --runner-log target/vision-runner.log
```

For the follow-up, run this fixture set once with the CPU settings above and once after restarting the isolated server with `OLLAMA_VULKAN=1 OLLAMA_IGPU_ENABLE=1`. Record the actual text and projector placement from the runner log for each device configuration.

```bash
python3 scripts/benchmark-vision.py models --port 45829 --edges 960 \
  --models qwen3-vl:2b-instruct qwen3.5:0.8b \
  --cases export editor levels crop cyberduck player --runner-log target/vision-runner.log
python3 scripts/benchmark-vision.py models --port 45829 --edges 960 --mmap \
  --models gemma4:e2b-it-q4_K_M \
  --cases export editor levels crop cyberduck player --runner-log target/vision-runner.log
```

Install Pillow, NumPy, PyYAML, ONNX Runtime 1.22.0 and Tokenizers in a local Python environment for the CPU specialty pilots. Obtain `inference.onnx` and `inference.yml` from the linked PP-OCRv6 revision. Obtain `text.onnx`, `text.onnx.data`, `visual.onnx`, `visual.onnx.data`, `open_clip_config.json`, `model_config.json` and `tokenizer.json` from the linked MobileCLIP2 revision. The photo directory needs `astronaut.jpg`, `dog1.jpg`, `leaning_tower.jpg`, and `dog2.jpg` from TorchVision.

```bash
python3 scripts/benchmark-scoped-ocr.py target/vision-ocr
python3 scripts/benchmark-thumbnail-clip.py target/vision-clip target/vision-clip
```
