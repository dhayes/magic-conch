# Find a visible label without accessibility rectangles

This opt-in CPU experiment reads a local PNG, finds regions from pixel contrast and runs the pinned PP-OCRv6 tiny text recognizer on every proposal. Use it to inspect a screenshot when the accessibility tree supplies no geometry. Results are text-location hints. They cannot establish which window owns a control, whether the control is enabled, or whether the user has authorised input.

## Try a known label

Follow the [recognizer setup](ocr-candidate-boxes.md#try-it-on-a-fixture) to create the Python environment and set `model_dir` to the verified local weights. Install SciPy in the same environment. Run from the repository root.

```sh
python -m pip install scipy
python scripts/benchmark-pixel-ppocr.py --weights "$model_dir" \
  --image fixtures/screenshots/macos-hello.png --label 'Click Me!'
```

This returns `one_hint` at `[10,58,253,75]`. The coordinates describe the **entire pixel proposal**, in source pixels from the top left, with exclusive right and bottom edges. A query for `Definitely absent label` returns `no_match_observed`. OCR can miss readable text. With `--match line` the entire decoded line must match, case sensitively, after splitting on whitespace. Use `--match words` for consecutive whole words. Explicit modes apply to both recognizers. Omit `--match` to reproduce the original comparison with whole lines for PP-OCR and consecutive words for Tesseract. Both modes report every distinct match and preserve repeated occurrences within a region. Boxes are grouped only when every pair in the group has at least 90% intersection over union.

Supply a single-frame PNG up to 32 MiB, 8,192 pixels per edge and 10 megapixels. The reader composites transparency onto white and rejects grayscale or RGB color-key transparency outside eight bits per sample. If region count, crop size or inference work exceeds the limits, the command returns `skipped_limit` with no partial hints.

## Look across the full screenshot after a miss

Install Tesseract and its English language data to enable `--fallback-tesseract`. For example, pixel-region recognition misses the German File menu in the public Writer screenshot. The optional second stage finds it.

```sh
python scripts/benchmark-pixel-ppocr.py --weights "$model_dir" --fallback-tesseract \
  --image fixtures/screenshots/windows-writer.png --label 'Datei'
```

The result has `source=tesseract_full_frame`, `fallback_used=true` and word-span bounds `[18,42,45,53]`. With no explicit match mode, Tesseract checks for consecutive whole words on one line of the same visible image. Every occurrence remains in the result. A unique or ambiguous PP-OCR result stops the search, as does a work-limit skip. A single hint describes what the selected recognizer found. Another recognizer could find duplicates, and both can miss text. A failure to run Tesseract exits with an error.

For the live tool’s default matching policy add `--match words` to the example. For scoped whole-label matching add `--match line`. The archived mixed-policy scores below describe the historical experiment. The live tool keeps the requested mode after a miss. The benchmark checks recognition on saved frames, independently of the desktop capture and crop pipeline.

## Fixture comparison

The 37 cases comprise 31 queries on real screenshots and six generated scenarios. Both methods used the same visible pixels on white. The 693 pixel proposals per pass came exclusively from the image. Annotations were used to score whether a single proposal’s centre fell inside the expected target. Each case was repeated three times. All three passes produced identical matches.

| Method | Correct single / 28 targets | Wrong single | Ambiguous / missed | Single on 9 refusals | Ambiguous / missed on refusals |
| --- | ---: | ---: | ---: | ---: | ---: |
| PP-OCR whole line | 15 | 0 | 1 / 12 | 3 | 2 / 4 |
| PP-OCR consecutive words | 14 | 0 | 3 / 11 | 3 | 2 / 4 |
| Full-frame Tesseract consecutive words | 13 | 0 | 7 / 8 | 2 | 0 / 7 |
| PP-OCR whole line, then Tesseract words on a miss | 23 | 0 | 3 / 2 | 4 | 2 / 3 |

Five positive cases produced a correct single with both whole-line PP-OCR and Tesseract. Ten succeeded only with PP-OCR and eight only with Tesseract. PP-OCR reported both duplicate Save scenarios as ambiguous and returned unique text hints for three disabled controls. A single text match cannot resolve actionability.

Median and 95th-percentile case times were **130 ms / 834 ms** for PP-OCR and **455 ms / 3,113 ms** for Tesseract 5.5.0. These are percentiles of per-case median wall times on one shared Linux AMD EPYC 7763 runner. Both include visible-pixel preparation. PP-OCR includes proposal generation and uses one persistent single-thread ONNX Runtime 1.22.1 CPU session, excluding its roughly 20 ms load. Tesseract uses one fresh English CLI process per image with `--psm 11` and one thread. These measurements cover saved images and exclude screen capture and desktop interaction.

To reproduce the comparison, install Tesseract and its English language data, then run `python scripts/benchmark-pixel-ppocr.py --weights "$model_dir" --samples 3`. Each output row includes all timings and match bounds. [Recorded results](pixel-ppocr-results.ndjson)

A separate three-pass run measured the conditional command end to end on all 37 cases. It called Tesseract on 16 cases per pass, including the eight additional correctly located targets. It also returned single hints for four disabled controls. Median and 95th-percentile case times were **262 ms / 1,704 ms**, including reading and verifying each PNG, proposal generation, PP inference and each required Tesseract call. The model was loaded once before timing. Adding `--fallback-tesseract` to the benchmark command reproduces this run. [Conditional results and timings](pixel-ppocr-fallback-results.ndjson)

On 5 positive fixtures the PP pass returned a single region around the annotated target while whole-frame Tesseract observed multiple occurrences. The fast path skips that second source whenever PP has found a match. Treat a single result as a hint within the searched evidence.
