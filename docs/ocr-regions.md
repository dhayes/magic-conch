# Read-only literal text candidates

The region pass recovered four labels missed by whole-frame Tesseract, including **Save** in the bundled editor. It also read disabled **Apply** and **Save** labels. The standalone command returns observed text bounds for inspection. It does not determine control identity, enabled state, or whether the visible text can be activated.

```sh
python3 scripts/benchmark-region-ocr.py --image fixtures/test-editor.png --label Save
```

On the tested version this returned one text box, `[93, 207, 137, 220]` in the original PNG’s pixels. Right and bottom edges are exclusive. Two separate occurrences yield two boxes. A single observed box cannot establish uniqueness. An empty list means no exact text candidate was recognized. Use the independent accessibility provider or review the image to identify the control. This script reads a supplied PNG and runs local OCR. It has no desktop connection, model endpoint or input dispatch.

## Method

The experiment finds connected areas of similar luminance across the entire screenshot. It selects compact, mostly flat rectangular backgrounds containing contrast, orients their contrast for dark text on a light background, scales them to a common height, and packs up to 48 per OCR image. Tesseract scans each sheet with English language data and sparse-text segmentation. Word spans may match only within one OCR line and one source region. The reverse mapping recovers native-pixel text bounds. Case, punctuation and word order must match exactly. The combined result retains candidates from both whole-image and region passes and merges overlapping spans only when their centers also agree.

Region proposals use pixels alone. The fixture annotations enter only when scoring the returned coordinates. The method is biased toward text inside flat rectangular surfaces and can miss unboxed menus, gradients and tiny labels. It limits a supplied PNG to one frame, 64 MiB, 10 megapixels and 8192 pixels per side. Both OCR passes use the same snapshot with transparent pixels composited on white. Grayscale and RGB PNGs that use a transparency color key require eight-bit channels; other source depths with those color keys are rejected. More than 100,000 components or 256 proposals skips the region scan and marks the result; whole-image evidence remains available.

## Measured results

Each case was run three times. The 37-case literal suite contains 28 annotated targets and nine expected refusals. A target counts as correct only when exactly one observed candidate center is inside the annotated rectangle. For refusal cases, a single candidate is an incorrect suggestion if used to decide an action. Counts below are per distinct case.

| Method | Correct / 28 | Multiple / 28 | Missed / 28 | Single candidate on refusal / 9 | Median / P95 CPU-host wall time |
| --- | ---: | ---: | ---: | ---: | ---: |
| Whole frame | 13 | 7 | 8 | 2 | 412 / 2521 ms |
| Image-derived regions | 14 | 2 | 12 | 3 | 198 / 643 ms |
| Combined candidates | 17 | 7 | 4 | 4 | 600 / 2930 ms |

The combined method recovered the editor’s **Save**, macOS **Click Me!**, Krita **100%**, and OBS’s Basque **Ezarpenak**. For the one-window and two-window duplicate **Save** cases the whole-frame pass produced no candidates and the combined pass produced two. Both methods returned no **Submit** candidate in the two absent-target cases. The combined false suggestions were disabled Cyberduck **Disconnect**, OBS **Apply**, GIMP **Auto Shrink**, and the editor’s disabled **Save**. There were no unique candidates outside an eligible target’s annotated box on this suite.

Both passes may recognize the same letters with different whitespace. Merging uses at least 75% coverage of the smaller box and a center difference of at most one quarter of the smaller extent on each axis. A single label read with inconsistent geometry may still appear twice. Closely overlaid text may appear once. Separate occurrences can also go unread. Candidate counts cannot decide uniqueness or whether an action is available.

A separate six-case check used existing public layouts after the procedure was selected. All six are variations of the same editor artwork. The combined pass recovered all four valid **Save** rectangles across portrait, ultrawide and scaled layouts. It found two occurrences in the duplicate layout and no match for the obscured button. Whole-frame OCR missed all four valid targets. These layout results demonstrate sensitivity to scale and placement on one fixture family; they are not an independent sample of applications.

## Measuring when to stop recognition

A separate run measured three actual policies on each of the 37 cases. Each policy started from a fresh file read and ran its own OCR calls, three times per case. Execution order rotated across cases and repetitions. The timer includes reading the PNG, decoding to RGB, white compositing and re-encoding when required, all selected OCR work, and mapping matches. It excludes Python startup, fixture generation, desktop capture and scoring. Filesystem caches could remain warm. These timings can be compared within this table.

| Policy | Cases running both stages / 37 | OCR processes across three repeats | Median / P95 | Combined text occurrences omitted |
| --- | ---: | ---: | ---: | ---: |
| Always run both stages | 37 | 231 | 672 / 3368 ms | 0 |
| Whole frame first, regions only if empty | 15 | 162 | 477 / 3107 ms | 0 |
| Regions first, whole frame only if empty | 16 | 168 | 384 / 3052 ms | 11 across 5 cases |

Whole-frame-first reduced median time by 195 ms and produced every candidate found by the combined scan on these fixtures. It can miss further occurrences on other images whenever the first stage finds text. Regions-first skipped six **Brush** occurrences in Krita and two **Search** occurrences in Vivaldi. It also missed one each for **Presets**, **RGB/Alpha** and **Scale**. Four eligible cases then appeared unique despite another visible occurrence found by the combined scan. That raised the nominal single-hit score from 17 to 21 of 28. All three policies produced a single candidate on the same four disabled controls. The file lookup command continues to collect both stages. [Per-trial results and timings](ocr-regions-policies.ndjson)

## Reproduction

The recorded per-case counts and timing summaries are available for the [37 literal cases](ocr-regions-literal.ndjson) and [six additional layouts](ocr-regions-layouts.ndjson).

Run in the checkout containing `benchmark-literal-ocr.py`. The experiment uses Pillow, NumPy, SciPy, the existing DejaVu fixture fonts and a local Tesseract installation with English data. No model download is part of the command.

```sh
python3 scripts/test_benchmark_region_ocr.py
python3 scripts/benchmark-region-ocr.py --suite literal --samples 3
python3 scripts/benchmark-region-ocr.py --suite layouts --samples 3
python3 scripts/benchmark-ocr-fallback.py --samples 3
```

The run used Tesseract 5.5.0, English traineddata SHA-256 `7d4322bd2a7749724879683fc3912cb542f19906c83bcc1a52132556427170b2`, Pillow 13.0.0, NumPy 2.3.5, SciPy 1.17.0, Python 3.12.16 and an AMD EPYC 7763 host. Each OCR call started a fresh process with `OMP_THREAD_LIMIT=1`. The 37 cases used 231 OCR processes in total across repeats; the six additional layouts used 36. Whole-frame time starts immediately before matching and the Tesseract process, with the visible PNG bytes prepared in memory. Region time includes pixel segmentation, crop preparation, sheet encoding, OCR, mapping and merging with the baseline. The table excludes reading the screenshot, making the visible PNG/RGB snapshot, fixture generation, Python imports and desktop capture. Results measure this CPU environment and these annotated examples.
