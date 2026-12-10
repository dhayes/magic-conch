# Faster screen observations

**Status.** The fixture baseline, focused questions, and named-control lookup on X11 are implemented in the working tree. An isolated GTK 3 test exercises real AT-SPI and X11 scoping. The live Firefox baseline, Wayland scoping, and region arguments are next.

Use `inspect_desktop` on a supported share to find windows, the system menu, or taskbar entries. It reads window-manager geometry and available shell controls without capturing pixels. When the result is partial, an omitted item may still be present. Use `inspect_window` to discover unfamiliar controls and `describe_screen` for a visual overview. Use a local vision model for visual questions, native accessibility for visible controls, and fresh captures to verify whether a previous visual answer can be reused. Keep sharing, display selection, revocation, and input authorization under the existing platform session owner.

The X11 panel returns a bounded set of accessible nodes and short-lived references. Each ref binds a provider, native window and ancestor context to the sharing session. Reference clicks and focused-field typing recheck that evidence before dispatch. Query or narrow a group for partial results. The macOS adapter negotiates read-only inspection through the native panel. The current Wayland portal grants a monitor stream without an independently verifiable association between the focused provider and visible regions. Use the visual route there. [Client examples](tool-reference.md#discover-and-operate-a-form)


The desktop overview has a native Cinnamon 6.6 regression test. On a host with Cinnamon, GTK 3 PyGObject, Xvfb, xprop and dbus-run-session, run `cargo build --locked --features desktop`, then `bash scripts/test-cinnamon-overview.sh`. The test starts its own display, session bus and Cinnamon profile, exercises MCP over stdio, and checks the result against the window manager. The two-output GTK test in the Linux workflow separately verifies coordinates and visibility on each shared display.

To test client discovery, set `DESKTOP_MCP_TEST_RESTORE_CLIENT="$PWD/scripts/test-cinnamon-agent.py"` when running the Cinnamon test. This optional run uses a signed-in Codex CLI. The client receives the restore goal without a tool name, label, reference, or coordinates. The test checks its MCP calls, the focused X11 window, and the capture and inference counters.

## What the probes measured

| Probe | Warm latency on the Linux laptop | Outcome |
|---|---:|---|
| Qwen3-VL 2B with Radeon GPU offload, full description | 21.8 s median | Two screenshots at a maximum 960 px edge |
| Same model and inputs, focused question | 9.35–9.76 s | Read `Wilber.png` and identified LibreOffice Writer |
| AT-SPI lookup of one Export button in an isolated GTK window | 0.47 ms median | Twenty warm lookups returned the label, enabled state, and bounds |

The focused probes spent over nine seconds on image and prompt processing and about 0.1 seconds generating each answer. The accessibility timing measures a single-button fixture. Measure Firefox and the complete MCP path during implementation. The GPU-offload and CPU-only medians for a full 2B description were 21.8 and 25.3 seconds. Full 4B descriptions took about 51 seconds either way. Halving the input edge to 480 px lost detail with comparable latency. The bundled Qwen3-VL runner was observed using a 1,024-image-token minimum. [Resolution benchmark and runner details](grounding-resolution.md)

The optimized click-preview tile scan took 0.33–0.84 ms at 1080p and 1.99–3.62 ms at 4K on the Ryzen AI 5 340. These are ranges of warm medians across three synthetic cases (caret, localized animation, and broad change), with 31 samples each. The scan timings exclude capture, PNG processing, and target verification. The end-to-end refresh savings still need a live replay.

## Reproduce the fixture benchmark

Build the fixture binary with `cargo build --locked`. Run these commands from the repository root. Supply `--ollama-port PORT` to relay to a local Ollama server with the selected model installed. Each run reports accuracy and timing as JSON. [Benchmark script](../scripts/benchmark-descriptions.py)

```sh
python3 scripts/benchmark-descriptions.py --cases editor writer export --samples 3
python3 scripts/benchmark-descriptions.py --cases editor writer export --samples 3 --focused
```

The first real focused run returned `unknown` for all three readable fixtures with a generated tagged-union schema. A flat decoder schema restored all three expected answers through MCP while Rust continued to enforce the status-dependent fields. Those successful requests reused cached image prompts, so record unseen-image runs separately when setting latency expectations.

## Milestone 1 · Baseline and public contract

The MCP entry point is in [main.rs](../src/main.rs). The [Linux panel bridge](../src/desktop/bridge.rs) has an argument-free `Description` request. [Linux desktop observation](../src/desktop.rs), the [macOS helper path](../src/macos.rs), fixtures, and standalone capture modes already carry different capture and session responsibilities. Inventory and test their current behavior before extracting shared code.

| Call | Planned result |
|---|---|
| `describe_screen({})` | Existing overview with its current fields and coverage limits. |
| `describe_screen({"question":"What filename is in the export dialog?"})` | A short grounded answer or an explicit unknown or ambiguous outcome. |
| `describe_screen({"control":{"role":"button","name":"Export"}})` | Visible matches with observed role, state, and bounds when available. |
| A focused question with an optional region | An answer grounded in the specified display region. The request identifies the capture from which it obtained the coordinates. |

- Define mutually exclusive request forms, bounds on input and output, coordinate units, and typed invalid-input errors. Use native pixels relative to the selected display. Validate regions against their source session, capture, display layout, and bounds.
- Document the new results with observation identity, evidence source, coverage, and diagnostic timing. Distinguish uncertainty, ambiguity, no match within a bounded search, and a provider that is unavailable. Expose supported request forms per session.
- Preserve the old Linux request for empty arguments. Negotiate support for new requests so mismatched MCP and panel versions have a predictable result. Exercise the equivalent version-skew cases for the macOS helper.
- Build a repeatable benchmark through the real MCP entry point using repository fixtures and a local browser page. Log stage timings for capture, accessibility, preprocessing, model load, prompt evaluation, generation, and end-to-end delivery where available. Record model, runtime, display scale, GPU allocation, cold or warm state, and accuracy. Keep raw screen contents out of persistent diagnostic logs.

**Acceptance.** Existing clients and integration tests pass with the old arguments and response. New schemas are discoverable. The benchmark has a documented invocation and produces comparable timing and accuracy rows.

## Milestone 2 · Shared Rust observation code and focused vision

Extract request and result types and a small observation service into a shared Rust module. Keep platform-specific permissions, capture, focus, lifecycle, and geometry outside that module. Use the existing [image preparation](../src/natural/view.rs) and [Ollama client](../src/ollama.rs). Add provider seams as the implementations need them.

| Responsibility | Boundary |
|---|---|
| Request validation and result assembly | Shared types for overview, question, selector, evidence, coverage, and timing. |
| Source capture and scope | Platform supplies a frame, display geometry, session identity, and revocation state. Convert native coordinates at the boundary. |
| Accessibility lookup | An adapter supplies bounded, read-only observations with normalized roles, states, bounds, and coverage. |
| Vision | Use the selected model and runtime with a request-specific prompt, image, and output budget. |
| Routing and reuse | Shared service applies deadlines, evaluates provider capabilities and evidence, and checks validity before delivery. |

Support focused vision through the normal MCP entry point. Use a dedicated short-answer prompt and validated output schema. Keep the overview prompt for empty requests. For a valid region, use a native crop when it helps preserve text. Offer the fixture provider through the same validation and routing code.

Keep the Linux capture lock scoped to capture. Preserve macOS’s session check before response delivery. Respect request cancellation and revocation during capture, preprocessing, inference, and delivery.

**Acceptance.** Cover exact text, a missing label, conflicting candidates, unreadable text, a visual question, a stale region, cancellation, and sharing ending during inference. Benchmark focused accuracy and latency on held-out fixtures.

## Milestone 3 · Linux accessibility and browser ordering

The first X11 adapter uses the existing Rust D-Bus dependency for a read-only, bounded named-control lookup. It checks the active window and local process against X11, then verifies scope and visibility before returning display-relative bounds. GTK versions that omit screen coordinates can return `unavailable`. The isolated GTK 3 test checks a unique label, duplicate labels, a disabled control, and a hidden control. Next, verify Firefox on X11 and qualify Wayland scoping. [GNOME AT-SPI component API](https://gnome.pages.gitlab.gnome.org/at-spi2-core/libatspi/iface.Component.html)

The initial Firefox smoke test used the screenshot fallback because Firefox had not registered with AT-SPI. Temporarily enabling desktop accessibility with Firefox focused registered it without restarting the browser. The old lookup then hit its 256-node limit. Firefox's AT-SPI Collection query returned 42 visible candidates in 19 ms in a live probe, including the exact label `Open a new tab (Ctrl+T)` and an `Images` link. The X11 adapter now uses Collection when available and still checks the ancestry, bounds, and hit point of each proposed match. Verify the full MCP path and visible result ordering before marking browser accessibility complete. [Firefox ATK platform adapter](https://searchfox.org/firefox-main/source/accessible/atk/Platform.cpp) · [AT-SPI Collection interface](https://gnome.pages.gitlab.gnome.org/at-spi2-core/devel-docs/doc-org.a11y.atspi.Collection.html)

Run the GTK accessibility fixture with a private `XDG_RUNTIME_DIR` as well as a private D-Bus session and Xvfb display. The AT-SPI socket disappeared from the live desktop when the earlier fixture shared its runtime directory. The isolated fixture now leaves that socket intact. The existing Firefox process did not register again after the bus was restored, even with accessibility enabled and Firefox focused. Restart Firefox with accessibility enabled before rerunning the live lookup. [Linux test workflow](../.github/workflows/linux.yml)

- Restrict traversal to windows attributable to the shared display in the current session. Bound elapsed time, node count, depth, and returned text. Use visibility state and reliable geometry to determine scope. Exclude protected values, off-display content, and obscured elements where visibility cannot be established.
- Return uncertainty when control identity, state, or visibility cannot be established. Treat unavailable buses, denied access, stale nodes, unsupported applications, and uncertain compositor geometry as ordinary fallback cases. Use vision or refer the caller to a screenshot when appropriate.
- For the second dog image in Firefox, identify the visible results grid and its thumbnails, excluding filter chips and navigation. Establish visual order from reliable bounds and layout. Use a screenshot if membership or order is ambiguous. Verify the opened preview with a focused question.
- Treat accessibility bounds as observations. When direct accessibility clicks are supported, re-resolve the target under the current sharing grant and verify its identity, visibility, and hit point before dispatch. Coordinate clicks still use the fresh screenshot, session, target verification, and takeover checks.

### Route selection for accessibility and vision

1. **Direct accessibility.** Use `click_accessible` directly for a known control. Use `inspect_window` for unfamiliar layouts or duplicate names, and `describe_screen` with `control` for a read-only exact lookup. After a successful field click, pass the existing field reference to targeted `type_text` to let the panel check focus as part of typing. When the next key depends on a known focus outcome, request `expected_focus_ref` on a supported action and use its returned one-use frame. An inconclusive post-dispatch result calls for observing the outcome before another attempt. When a results group is known, deduplicate thumbnail and link wrappers, then derive reading order from verified bounds and the page direction. Return uncertainty when the group is incomplete or ties make the order ambiguous.
2. **Experimental local text model.** A synthetic pilot tested this route. Evaluate it on live tasks before enabling it. Try it when the focused, shared window has usable evidence and the unresolved part is semantic, such as a paraphrased label or duplicate buttons distinguished by their section. Start with a small shortlist of candidates and their labels, roles, groups, states, and bounds. Use identifiers scoped to that observation. Exclude hidden, obscured, off-display, and protected text. Request a structured response that selects a supplied identifier, cites the supplied evidence for an answer, or reports insufficient evidence. Recheck the chosen target and scope before input, and use the regular click path when Natural pace is selected.
3. **Screenshot or vision.** Use a fresh screenshot for exact pixels or a pointer frame. Use focused vision when the accessibility tree omits evidence required by the request, such as a photograph’s color, or when the existing visibility checks cannot substantiate a proposed location. If the text route times out, abstains, or returns an invalid target, escalate to that path or ask when the user’s intent is ambiguous.

Compare direct accessibility, accessibility with the text model, and focused vision on the same held-out Firefox tasks. Include duplicate labels, visually reordered grids, offscreen items, overlays, and questions that require information missing from the tree. Record correct and incorrect target selections, abstentions, median and p95 end-to-end latency, and how often the task still needs a screenshot. Include tree construction and fallback in the timing.

#### Text-only pilot

The Ryzen AI 5 340 ran Qwen3.5 0.8B on CPU through bundled Ollama 0.40.17. Each of 12 synthetic tasks was run with 3–4 supplied candidates and again with 48 extra navigation controls. Eight tasks had a reference target and four required abstention. Requests carried text only, used unique trial markers and an ID-constrained response schema, and alternated profile order. No prompt tokens were reported as cached. The dedicated runner loaded the model for a separate cold sample in 4.67 s total, including 3.93 s of model load.

| Snapshot | Prompt tokens | Warm median | Warm p95 | Median prompt processing | Exact outcomes | Wrong target selections |
|---|---:|---:|---:|---:|---:|---:|
| Compact | 196–262 | 0.85 s | 1.07 s | 0.54 s | 3/12 | 9/12 |
| Wide | 2,261–2,327 | 6.08 s | 6.20 s | 5.92 s | 4/12 | 0/12 |

The compact profile selected a control on every request, including all four cases that required abstention. The wide profile abstained every time, including the eight cases with a target. These results cover loopback inference with supplied evidence. They exclude live accessibility capture, validation, and fallback. Use deterministic control matching and ordering for now. A narrower prompt or a different text model needs a held-out live comparison before using model-selected targets. As an approximate timing check, a 0.85 s intermediate step would have to avoid the 1.59 s Radeon vision call on more than half of eligible requests to reduce average time in a sequential route. Tree and validation costs increase that threshold. [Radeon vision benchmark](vision-latency.md#cpu-and-radeon-follow-up)

With the isolated Ollama instance running and `qwen3.5:0.8b` installed, run `python3 scripts/benchmark-accessibility-text.py --port 45829`. Use the [vision benchmark runner setup](vision-latency.md#reproduce).

**Acceptance.** Use a deterministic Firefox page with known ordering, duplicate labels, an overlay, and offscreen items. Test GTK, X11 and Wayland, and mixed-DPI layouts. Run Google Images as a live smoke test. Aim for p95 under one second end to end for supported labeled controls on the reference laptop and report fallback rate alongside latency.

## Milestone 4 · Reuse exact visual evidence

Add a bounded, in-memory cache scoped to the sharing session. Implement whole-frame reuse first. Add region reuse once the observation can account for every pixel region its answer used.

Ollama's vision API takes complete encoded images. It exposes no way to replace a rectangle in the model's previous image. On Ollama 0.40.17 with warm Qwen3-VL 2B, a known export image took 24 ms of prompt processing with 1,192 of 1,193 prompt tokens cached. A previously unseen one-pixel change took 8.934 s with 133 tokens cached. Repeating that changed image took 30 ms with 1,192 tokens cached. All three answers matched. These counters combine multiple stages of prompt processing. [Ollama vision API](https://docs.ollama.com/capabilities/vision) · [Pinned runner image hashing](https://github.com/ggml-org/llama.cpp/blob/b12257/tools/mtmd/mtmd-helper.cpp#L409-L442)

Compare captures in the app, reuse an answer when its evidence is identical, and send a changed crop as a new image when that crop contains enough context. Measure unchanged and changed crops separately. Treat runtime-level partial re-encoding as a separate experiment.

For passive updates, compare against the last image the caller received so small changes accumulate. Start with exact decoded-pixel comparison in tiles and inspect only changed tiles. An unexplained tiny component can trigger a brief recheck before sending an update. Try 150 ms as an initial delay and 300 ms as a ceiling. Always surface persistent unknown changes. A decimal point, checkbox tick, or warning dot can be smaller than a caret. Changes inside a region the caller is watching should surface promptly.

Exclude the system pointer at capture where the platform supports it. A blinking text caret is part of the application pixels. The first approach is to cache both already-analyzed frames as exact matches. If that misses too often, test caret detection based on repeated alternation at one position, stable surrounding pixels, and editor state where available. Clear that detection when focus, selection, input, geometry, or nearby content changes. Explicit screenshots continue to return pixels, and action verification stays exact.

- Capture fresh pixels before reuse. Key on exact decoded evidence and dimensions, question or overview form, selected-display geometry, model identity, prompt/schema version, and preprocessing profile. When an answer used both a crop and contextual pixels, verify both. A pixel change outside an independently sufficient crop can still permit reuse.
- Return a new frame identity and capture time on a hit, with metadata identifying reuse. Recheck the active session before delivery. Keep input authorization tied to the existing screenshot rules. Read accessibility state fresh, since pixel equality cannot verify focus or enabled state.
- Bound memory and entry count and clear entries when sharing ends or scope changes. Add concurrent request coalescing only after independent waiter cancellation and session revocation are covered.

**Acceptance.** Identical evidence yields a hit and zero model calls. A single changed pixel inside that evidence yields a miss. Cover changes outside a crop, model switches, monitor rearrangement, overlapping windows, concurrent calls, and revocation immediately before delivery.

## Milestone 5 · Reduce the actual visual-token workload

Run these experiments in parallel with accessibility work once the baseline is repeatable.

1. Inspect controls available in the pinned runtime and measure effective image tokens or runner configuration. Separate per-request settings from runtime startup settings.
2. Compare the current 2B baseline with a lower supported visual-token budget, a native crop for detail questions, and an alternative model or runtime if the bundled runner has a fixed floor. Alternate run order and use the same inputs. Record warm and cold timing, memory use, and GPU offload.
3. Score exact filenames, small text, disabled controls, repeated labels, ambiguity, and photo identification. Promote profiles by question class when they meet quality and latency targets. Keep a higher-detail route for dense text and uncertainty.
4. Isolate experimental runtime settings from user-managed Ollama services. Record the effective settings and publish the reproducible comparison.

**Acceptance.** Compare speed and quality using measured visual workload. Retain the baseline for any question class where a faster profile falls below the quality threshold.

### Additional latency experiments

1. Combine a single input action with an expected visible result in one MCP call. Arm the observation before acting, require evidence from a post-action frame or event, and report whether input was already sent if verification times out. Compare time to a verified preview and host-model turn count against the separate click and observation calls.
2. Keep capture resources open for the sharing session. Measure process startup and PNG encoding on X11, PipeWire setup on Wayland, and display discovery on macOS separately. Require a fresh producer sequence for action verification, and measure the effect on idle power.
3. Compare Qwen3-VL 2B against Qwen3.5 0.8B and Gemma 4 E2B with low visual-token budgets on previously unseen frames. Try PP-OCRv6 for literal text and MobileCLIP2-S0 for classifying candidate thumbnail crops in visual order. Record actual vision tokens, warm and cold latency, accuracy, and shared memory use on the Radeon laptop. [Qwen3.5 0.8B](https://huggingface.co/Qwen/Qwen3.5-0.8B) · [Gemma 4 E2B](https://huggingface.co/google/gemma-4-E2B-it) · [PaddleOCR](https://www.paddleocr.ai/latest/en/version3.x/algorithm/PP-OCRv6/PP-OCRv6.html) · [MobileCLIP](https://github.com/apple-aiml-research/ml-mobileclip)
4. On user-requested frames, test preparing the image embedding while the host plans its next step. Compare identical and changed frames across both repeated and different questions. Cancel background work when the sharing session ends or a foreground request needs the runner.

The CPU fixture pilots cover Qwen3.5 0.8B, Qwen3-VL 2B prompt reuse, PP-OCRv6 on supplied text bounds, and MobileCLIP2 on supplied thumbnail bounds. The smaller Qwen missed too many answers to replace the default and its primer did not save image processing for a different question. [Vision benchmarks and reproduction commands](vision-latency.md)

The X11 panel now keeps its capture worker open for the sharing session. Across two isolated 1080p Xvfb runs, median capture fell from 136 ms to 38–49 ms. Warm and one-shot PNGs matched after fresh pixel updates. The native test also covers worker cancellation, recovery, and a one-shot fallback. Five MCP screenshot calls on the live 1920×1200 desktop took 73–195 ms end to end. That run has no same-session one-shot baseline. Persistent capture for Wayland and macOS remains open.

On X11, `move_and_click` now accepts an optional named accessibility result. It checks that the result is absent before the click, then waits for a unique visible match after button release. The reply reports dispatch and verification separately, and takeover or revocation interrupts the wait. The test suite covers a visible result, timeout, uncertainty, and interrupted control. [MCP input tools](tool-reference.md#mouse-and-keyboard-control)

## Milestone 6 · Cross-platform qualification and rollout

| Platform | Adapter work | Native acceptance |
|---|---|---|
| Linux | GTK session owner, X11 and Wayland frame adapters, AT-SPI lookups. Standalone capture modes use the supported vision path. | Multiple displays, fractional scaling, handoff, revocation, accessibility service unavailable, and browser ordering. |
| macOS | Use shared Rust vision and reuse. Add read-only `AXUIElement` evidence through the existing Swift panel boundary, which already observes Accessibility focus for input checks. | Screen recording and Accessibility permissions exercised independently, Retina point-to-pixel conversion, secondary displays, and permission changes during lookup. |
| Windows | Establish the native session owner, selected-display capture, and coordinate mapping. Add UI Automation evidence using a dedicated COM MTA thread. | Mixed DPI, negative desktop coordinates, inaccessible or elevated windows, slow providers, and session changes. |

Run common provider contract tests across fixture and native adapters. Keep native OS tests for permissions, geometry, and lifecycle. Ship the optimizations in independent changes so regressions can be isolated. [Existing macOS preview](macos.md) · [Apple Accessibility API](https://developer.apple.com/documentation/applicationservices/axuielement) · [Microsoft UI Automation threading](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-threading)

## Handoff

- [x] Add the fixture MCP benchmark and focused questions with a bounded answer and compatibility for omitted arguments.
- [ ] Measure the live MCP baseline and qualify focused vision on held-out fixtures, a live Linux session, and the native macOS panel. Add frame-scoped regions when the capture contract supports them.
- [x] Add named-control lookup on X11 and verify basic GTK 3 matches and visibility in isolation.
- [x] Verify an image-result lookup and a screenshot-free click in isolated X11 Firefox. The second result resolved in 16–28 ms and opened in 504 ms at Natural pace, including post-click accessibility verification. The fixture excluded navigation and offscreen thumbnails.
- [x] Verify that model-proposed locations map to native screenshot pixels. One cold Qwen3-VL 2B CPU run returned a point inside the fixture's Save button in 20.2 s. The point still requires visual confirmation before coordinate input.
- [ ] Verify the windowed Firefox offset fix in the live MCP. The desktop suite and isolated GTK accessibility test passed.
- [ ] Qualify Firefox on X11 and Wayland, then run the Google Images smoke test.
- [x] Run a synthetic accessibility text-model pilot using supplied candidates. [Results and reproduction](#text-only-pilot)
- [ ] Compare the proposed text-model route on live Firefox tasks, including accessibility capture, target validation and screenshot fallback.
- [x] Check click preview target pixels exactly and require broad changes across native tiles before refreshing full-screen context. Headless coverage includes clipped tiles, quadrant boundaries, and the preview response. [Live Ubuntu checks](natural-actions.md#live-ubuntu-acceptance)
- [ ] Add whole-frame reuse, then independently scoped region reuse.
- [ ] Publish the visual-token benchmark and profile decision.
- [ ] Qualify shared behavior on macOS and use the same provider contract when adding Windows.

For each landed milestone, link its pull request and measurement or test evidence here. Record the next concrete step and any platform checks still pending so another session can continue from the repository.
