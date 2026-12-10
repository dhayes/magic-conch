# Natural-language action previews

On supported X11 shares, preview an exact named click using `desktop_action({"session_id":"…","control":{"name":"Export","role":"button"}})`. A unique verified result carries a short-lived target reference. Duplicate names return candidates and group context. For a known label, `Click Export` and `Click "Export settings"` also request a semantic preview when supported. All proposals carry `executed: false`. Use the live reference with `click_accessible` once the intended target is clear. Visual instructions continue through the local model.


The experimental `desktop_action` MCP tool previews one left click, literal text entry or a single named key. Each response containing a proposal or a changed-area report has `executed: false`. Verify the proposed action and its destination before using the direct input tools.

In fixture mode, call it with:

```json
{"session_id":"fixture","instruction":"Click Save in the test editor"}
```

In desktop mode, use the session ID from `desktop_status`. The panel parses keyboard previews in Rust. It asks a local model to classify an explicitly worded click before capturing the display. Unsupported instructions return a refusal with a null frame ID.

## Keyboard previews

```json
{"session_id":"fixture","instruction":"Type \"Sample text\""}
```

This returns `resolution: {"status":"type_text","text":"Sample text"}`. Use straight double quotes around multiword text or when leading or trailing spaces matter. Rust extracts the text from the instruction and preserves spaces, punctuation and newlines within the quotes. A single unquoted word such as `Type ready` also works. The text limit is 256 characters.

```json
{"session_id":"fixture","instruction":"Press Enter"}
```

This returns `resolution: {"status":"press_key","key":"enter"}`. Polite requests such as `Could you press Page Down?` also work. Supported keys are `enter`, `escape`, `tab`, `backspace`, `delete`, `left`, `right`, `up`, `down`, `home`, `end`, `page_up`, `page_down` and `space`. Combined instructions such as `Type hello and press Enter`, shortcuts and keyboard instructions targeting a specific application or field return a refusal.

Both keyboard previews report `frame_id: null`. Their `focus_scope` reflects the current grant. X11 checks the focused window on the shared display. Wayland seat-wide keyboard input requires separate approval. Fixture and view-only sessions report `unavailable`. The preview leaves focus unchanged and sends no keys.

Literal text and named-key previews work when the local model is unavailable or disabled. The MCP server checks the panel's current share and keeps the instruction out of model requests.

## Click previews

Use `Click Save` or `Press the Save button` for visual grounding. The server asks for explicit click wording when the action could be a keystroke.

A click instruction gets one capture for grounding. A visual refusal returns immediately.

For a proposed click, the panel captures the same display again, checks pixel and logical dimensions, and compares decoded pixels. The target rectangle must match exactly. The default target rectangle is 321 × 241 native pixels, clipped at display edges. Supply `verification_region: {"x": ..., "y": ..., "width": ..., "height": ...}` in native screenshot pixels to include a distant row label, window title, or other identifying context in the returned crop. The region must fit the screenshot and contain the click point.

Model inference releases the desktop operation slot so screenshots and input can proceed. Intervening input invalidates the pending click proposal. Verification makes no further model request.

- A matching target rectangle with no broad change elsewhere returns `status: "preview"`, the proposed coordinates, the original grounding frame ID, and `requires_target_confirmation: true`. Minor changes outside the rectangle, such as a blinking caret or a localized animation, can still allow a preview.
- A change in the target rectangle returns `status: "target_area_changed"` with the fresh PNG crop, its original-screen rectangle, and the ID of the capture that produced the crop.
- A broad change elsewhere returns `status: "screen_context_changed"` with no proposal. Request a fresh screenshot to inspect the current screen.

The context check counts pixels in 64 × 64 tiles at native resolution and uses the actual sizes of clipped edge tiles. A pixel is significant when any RGB channel differs by at least 24. A tile is active when at least 10% of its pixels differ significantly. Broad change requires active tiles to cover at least 25% of the screen, significant differences in at least 3% of all pixels, and active tiles to cover at least 8% of each of three or more quadrants. Tiles crossing a quadrant boundary contribute by overlap.

Revocation or client cancellation discards an in-flight observation. To act on a preview, request a `screenshot` and use its frame ID after confirming the proposed target is visible, enabled and unique. The model can still choose the wrong point or select a disabled or ambiguous control, and localized changes elsewhere can introduce a competing control.

When `desktop_status` reports `supports_accessible_click`, try `click_accessible` before coordinates for a named button, link, or field in the focused X11 window, even if a screenshot supplied the label. Supply `session_id` and an exact `control` name with an optional role, or use a control reference returned by `inspect_window`. The tool resolves and rechecks the live target at the selected pointer pace. It also accepts `expected_result`. For lookup alone, use `describe_screen` with `control` when the panel advertises that capability.

Use `move_and_click` for geometric clicks or when the named route is unavailable and `supports_continuous_click` is true. If the named attempt reports `screenshot_fallback`, use the current valid screenshot when it already identifies the target. Take one screenshot when you need current pixels. `click` uses the sharing panel's selected pace, and both `click` and `scroll` compare the target rectangle again just before activation. Use `move_and_click` to verify the target rectangle once, then move and press at the selected pace. On a target mismatch, inspect the returned `recovery_frame` image or take one screenshot if none was returned. If the intended target remains clear, activation did not occur, and coordinates are still appropriate, use that frame for one pointer retry. Cancellation and session revocation remain active throughout each gesture.

On X11, use `click` with `expected_result` to keep the panel's selected pace and verify that a named accessibility control becomes uniquely visible after button release. The panel checks that the control is absent before movement and after the pointer arrives, so a control revealed by hover blocks the click. `desktop_status` reports this support as `supports_paced_click_verification`.

The local intent classifier can misclassify a request. For a click, the model first sees the whole display with its longest edge capped at 960 pixels. Smaller images keep their original size. The model can propose a click, refuse, or ask once for more detail. A crop request gives a centre in normalized overview coordinates. Rust takes up to 720 × 480 native pixels around that point from the original capture, moving the rectangle inward at display edges. A larger-view request shows the whole original capture with its longest edge capped at 1,600 pixels.

On a crop retry, the app places the original overview above the native crop in one PNG. The overview preserves window titles and competing controls. The model reports a point on that combined image. Rust accepts it only inside the crop and translates it back to the original source rectangle. A larger full-screen retry already includes that context. The final view gets one decision. The tool returns a refusal with reason `insufficient_detail` if the model still needs more detail or the requested view would duplicate the overview. Click coordinates always refer to the original desktop screenshot. Rust validates the 0–1000 coordinate range before mapping the point to native pixels. The app supplies a short explanation when the model explicitly reports insufficient detail without a message. Incomplete clicks, mixed response types and invalid coordinates produce errors. A valid point can still identify the wrong control.

Natural-language scrolling, target references in natural-language previews, and automatic execution remain pending.

## Live Ubuntu acceptance

1. Place Writer and a browser side by side on the selected display. Request a preview of Writer’s Print button while the display is stable. Repeat with a localized animation running in the browser and check that the preview still appears. Change content across most of the display while the Print area stays visible and check for `screen_context_changed`.
2. Repeat and move the toolbar, open a menu over Print, or visibly disable the control during inference. Inspect the returned fresh crop and confirm the app sent no input.
3. In a downloads list, supply a verification region covering the whole row, request its trash icon, and reorder the rows while resolution is in progress. Check that the changed label invalidates the preview even if the trash icons are identical.
4. Focus the panel’s input test field and request `Type "Sample text"` and `Press Enter` as separate previews. Check that the field stays unchanged and the response describes the keyboard focus scope.

These compositor checks remain pending. Automated tests use the Ubuntu Writer fixture and controlled image changes.

Delayed descriptions and click inference have headless concurrency tests. Description replies report capture age and whether app-dispatched input intervened. These fields do not detect external input or autonomous screen changes. A delayed description also has a headless test. The screenshot tool returns while inference is pending and immediately after cancellation. Revoking the grant suppresses an unfinished reply, including one already being written to the desktop adapter.

## Adaptive preview trial

We ran three real screenshots through each warm model on the CPU-only workspace. We passed the original full frames into the Rust fixture MCP server and used plain screenshots, the application prompts and one attempt per case. Times include Rust view preparation, intent classification and vision inference. Each overview had a 960-pixel longest edge.

| Model | Median end-to-end | Requested detail | Writer printer icon | Disabled Cyberduck Disconnect | Vivaldi Search |
| --- | ---: | ---: | --- | --- | --- |
| Qwen3-VL-4B-Instruct (application default) | 26.5 s | 0/3 | Hit | Proposed click | Hit |
| Qwen3.5-4B | 14.0 s | 0/3 | Miss | Proposed click | Hit |

Neither model asked for a second view in these six attempts. These runs measure first-view performance and the decision to request detail. They provide no estimate of the success rate of model-selected crops. [Raw observations and separate crop probe](grounding-adaptive.json).

For a separate diagnostic, the benchmark supplied a crop request centred at (600, 220) in normalized coordinates, placing the printer icon inside the native-resolution 720 × 480 region. Qwen3.5-4B changed its answer from a wrong click to an insufficient-detail refusal. It still did not locate the enabled printer icon. The artificial first reply excludes this run from the latency and retry-rate comparisons above.

To repeat the autonomous trial, run the grounding benchmark against a warm local Ollama server with the full fixtures:

```bash
python3 scripts/benchmark-grounding.py --suite screenshots --modes plain --model qwen3.5:4b \
  --cases ubuntu-writer-print macos-cyberduck-disabled-disconnect macos-vivaldi-search \
  --output /tmp/adaptive.json
```

For the controlled probe, select only `ubuntu-writer-print` and add `--probe-crop 600 220`.

## Two-window Save trial

The `editor-two-windows-save` fixture puts a Save button in each of two editor windows on a 1,920 × 720 desktop. The instruction “Click Save” does not identify a window. The correct response is `ambiguous_target`.

In two autonomous Qwen3-VL 4B Instruct runs, one requested a larger view. Its optional explanatory message exposed a parser error that is now covered by a regression test. In the other run the model proposed the left Save button at (238, 403) after 35.7 seconds. The preview sent no input.

A supplied crop centred on the left window lets us test whether the second view retains enough context to recognise the duplicate. Passing the overview and crop as two separate images produced Ollama HTTP 500 twice on this CPU workspace, although both fit the context window. The current resolver combines the two views in one PNG. The new fixture run also encountered a runner failure during text-only classification. An isolated diagnostic supplied the click classification and crop centre, then sent a single 960 × 844 PNG to the default 4B model. The runner was killed during model loading. The workspace therefore verified which pixels reach the runtime, but did not obtain a 4B judgement on this composite.

With the same supplied classification and crop, the cached `qwen3-vl:2b-instruct` model completed the composite trial in 35.9 seconds. It proposed the left Save at original desktop coordinates (229, 399). Both windows were visible in the overview, and the model still selected one. This verifies the retry path through a real model. The returned point was an incorrect preview on an ambiguous instruction.

## Model configuration

The application now requests `qwen3-vl:4b-instruct` explicitly. The old downloaded `qwen3-vl:4b` manifest identified its model as a Thinking variant; setting `think: false` did not turn that variant into an Instruct model. The panel's setup flow checks for the exact new model tag and downloads it if absent. Existing cached models are retained. Manual fixture setups need `ollama pull qwen3-vl:4b-instruct`.

Empty answers and output-budget exhaustion now have distinct errors. No answer is extracted from the model's reasoning field, and neither failure triggers automatic execution or unlimited retries.

See the [grounding benchmark](grounding-benchmark.md) for the follow-up comparison of plain screenshots, labelled grids and numbered control candidates.

## Initial CPU trial (before the Instruct change)

The first three requests used the bundled editor through MCP with Qwen3-VL 4B and Ollama 0.40.17. The resolver initially used a union-shaped JSON schema.

| Instruction | Elapsed | Result |
| --- | ---: | --- |
| Click Save in the test editor | 75.8 s | Invalid model output rejected |
| Click Submit in the browser form | 44.1 s | Invalid model output rejected |
| Type hello in the editor | 10.6 s | Incorrect click proposal at (0, 0), labelled unsupported_instruction |

All three ran against the fixture and sent no input. The incorrect proposal demonstrated that schema-valid output can still encode the wrong action. The resolver now supplies an object-shaped schema to Ollama and retains strict variant validation when reading the response. Automatic execution requires further model and target-selection work.

A follow-up with the object-shaped schema also failed: “Click Save in the test editor” took 85.6 seconds and returned no action content. Ollama reported `done_reason: "length"` after 768 generated tokens, all in its reasoning field despite the request setting `think: false`. The app rejected this response. Changing the schema alone did not resolve the model/runtime problem; this prompted the explicit Instruct configuration and follow-up benchmark. Target accuracy still needs evaluation before enabling execution.

Automated tests cover literal keyboard text, supported key names and keyboard previews with the model unavailable. They also cover image and instruction transport, refusal responses, invalid coordinates, unknown action types, invalid session IDs, empty instructions, screen-change rejection and cancellation during click classification and visual inference. Stubbed responses test the application paths. The fixtures do not measure model accuracy.
