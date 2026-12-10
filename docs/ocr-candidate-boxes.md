# Check a label in supplied screenshot regions

Use this offline command when you have a PNG, candidate rectangles in its native pixel coordinates, and a literal label to look for. It reads the supplied image and returns matching region IDs. It runs locally on CPU. The normal desktop sharing panel does not invoke this experiment.

## Try it on a fixture

From the repository root, install the Python packages in a virtual environment and download the two official model files. The recognizer checks both files against the hashes in the [pinned manifest](ppocr-tiny-manifest.json) before loading them. The ONNX model is 4,462,639 bytes and its vocabulary/configuration file is 55,571 bytes.

```sh
python3 -m venv .venv
. .venv/bin/activate
python -m pip install Pillow numpy PyYAML onnxruntime==1.22.1
model_dir="${XDG_CACHE_HOME:-$HOME/.cache}/magic-conch/ppocr-tiny-2612ab3"
model_url=https://huggingface.co/PaddlePaddle/PP-OCRv6_tiny_rec_onnx/resolve/2612ab37152ae0a677521bae4e1e3d4fb4cf7c30
mkdir -p "$model_dir"
for file in inference.onnx inference.yml; do
  curl -fL "$model_url/$file" -o "$model_dir/$file"
done
python scripts/benchmark-ax-box-ppocr.py --weights "$model_dir" \
  --image fixtures/screenshots/fedora-kde.png --label 7 \
  --region seven=30,843,48,30 --region eight=84,843,48,30
```

The public KCalc screenshot returns `{"status":"one","matching_region_ids":["seven"]}`. Each rectangle is `[ID=]X,Y,WIDTH,HEIGHT`, relative to the image's upper-left corner. Omitted IDs default to their one-based argument positions. IDs must be unique. Two overlapping rectangles that both contain the same readable label produce two IDs and `multiple`. Unmatched labels return `no_match`, including when the crop contains different text or recognition failed to read the requested words.

The query matches consecutive, case-sensitive words in one region. For example, `Save` can match `Save As`, while `Saved` does not match `Save`. Check the control’s identity, role, enabled state and current window through a trusted source before using a location. A returned ID carries no input permission.

The command accepts a single-frame PNG up to 32 MiB, 8,192 pixels per edge and 16,777,216 pixels overall. It composites transparent pixels onto white. Grayscale and RGB PNGs using a transparent color key must use eight bits per sample. Supply 1–32 in-bounds rectangles of at most 1,048,576 pixels each and 4,194,304 summed pixels. Each crop must fit the 2,048-pixel width limit when scaled to the recognizer’s 48-pixel text-line height. The label must contain 1–240 printable characters.

## Fixture comparison

The evaluation used all 31 real screenshot cases with existing literal-label transcriptions, covering 27 distinct images and 48 annotated rectangles. Both cropped methods composited transparent pixels onto white and evaluated every supplied rectangle in spatial order. The expected target ID was used only for scoring. Full-frame Tesseract used the same labels over the complete screenshot. The 12 annotated cases without a literal query and the generated editor cases were excluded.

| Result on the same fixtures | Full-frame Tesseract | Tesseract contact sheet | PP-OCRv6 tiny on each box |
| --- | ---: | ---: | ---: |
| Correct unique hints, 27 valid targets | 13 | 12 | 19 |
| Multiple hints on valid targets | 7 | 1 | 1 |
| Missed valid target | 7 | 14 | 7 |
| Incorrect unique location on valid targets | 0 | 0 | 0 |
| Correct among 21 targets with one supplied box | 10 | 8 | 16 |
| Correct among 6 targets with multiple supplied boxes | 3 | 4 | 3 |
| Unique hint on a refusal case, out of 4 | 2 | 1 | 2 |

The recognizer's advantage was concentrated in one-box fixtures, where the annotation already supplies the location. PP-OCR produced unique hints for disabled **Apply** and **Auto Shrink**. The contact sheet also returned **Auto Shrink**. The fixtures have no live accessibility evidence for enabled state, control identity or session ownership. Results measure label recognition given annotated crops. They do not measure rectangle discovery, complete coverage of the desktop, or safe activation. A caller that omits an equally plausible control can turn an ambiguity into an apparent unique hit.

The Tesseract method enlarged each rectangle 3×, normalized dark backgrounds and submitted one contact sheet per case to Tesseract 5.5.0 with English data and page segmentation mode 6. Matching words must lie wholly inside one rectangle. PP-OCR used the official tiny recognition model and the repository's existing BGR resize and greedy CTC decoder. On these fixtures, requiring the entire decoded line to equal the query also returned 19 correct targets, eliminating the one ambiguous hit by producing a miss. [Stock recognition implementation](../scripts/benchmark-scoped-ocr.py)

### Timing

Each cropped method ran three repetitions per case. The timed interval includes opening and decoding the source PNG, preparing crops, OCR and matching. PP-OCR reused one ONNX Runtime 1.22.1 CPU session with one inference thread. Tesseract started a fresh single-threaded CLI per sheet.

| Measurement | Median | P95 |
| --- | ---: | ---: |
| PP-OCR, 93 case runs and 144 crop inferences | 20.62 ms | 199.51 ms |
| Tesseract, 93 case runs and 93 processes | 142.52 ms | 365.35 ms |

PP-OCR session initialization took 21.89 ms separately. Three fresh Python invocations on the supplied editor fixture took 473, 479 and 462 ms end to end (median 473 ms; OS caches may have been warm). The archived full-screen Tesseract baseline has a median of 466.3 ms across these 31 case medians. That baseline came from a separate run. Desktop capture and a live provider's work to obtain candidate bounds are outside these timings. [Full-frame results](literal-ocr-results.ndjson) · [Contact-sheet results](ocr-candidate-box-tesseract.ndjson) · [Per-box recognition results](ocr-candidate-box-ppocr.ndjson)

### Reproduce

Install the Tesseract CLI and its English language data for the contact-sheet comparison. Run from the repository root with the Python environment and `model_dir` above. Redirect benchmark output to a new file to retain it for comparison.

```sh
python scripts/benchmark-ax-box-ocr.py --samples 3
python scripts/benchmark-ax-box-ppocr.py --weights "$model_dir" --samples 3
PP_OCR_TEST_WEIGHTS="$model_dir" python scripts/test_ocr_candidate_boxes.py -v
```
