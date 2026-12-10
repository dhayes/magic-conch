# Accessible window inspection and input qualification

The goal was to let a desktop client complete an unfamiliar form without sending screenshots. On isolated Linux X11, a real MCP client completed the form in eight calls with Ollama off. App-side counters confirmed it removed Work's item once, left Personal untouched, enabled updates once and entered the requested text only in Contact email.

## Real client comparison

The runs used the same English task, GTK form, client, virtual display and input pace. The prompt supplied the intended outcome without provider identifiers or coordinates. Both versions ran locally. Reply sizes count serialized MCP results. Panel time is included in tool time. The remaining wall time includes client startup, inference and time between calls. Neither run waited for handoff.

| Real client, one run per version | Baseline main at 6b55563 | Feature |
| --- | ---: | ---: |
| Correct final state | Yes | Yes |
| Wrong or duplicate activations | 0 | 0 |
| Tool calls | 10 | 8 |
| Screenshot tool calls / internal pixel reads | 4 / 6 | 0 / 0 |
| Local model calls | 0 | 0 |
| Reply bytes | 184,828 | 10,336 |
| Wall time | 30.932 s | 32.496 s |
| Time in MCP calls / instrumented panel work | 0.349 / 0.285 s | 0.268 / 0.221 s |

The final run used one status check, three inspections, three clicks and one targeted typing request. The reduction in reply bytes was 94.4%. This sample establishes that a real agent can discover and complete the semantic route. Agent wall time varied. A separate development run completed the form and requested a verification screenshot.

A second real-client task used Firefox to discover its New Tab toolbar button and identify a yellow triangle on a fixture canvas. With the provider available, the client made four calls, requested one screenshot, received 33,726 bytes and took 22.52 s (0.152 s in tools). With Firefox accessibility disabled it recognized the unavailable provider, used status and one screenshot, received 30,560 bytes and took 14.09 s (0.056 s in tools). Each was one trial.

Two further real-agent runs navigated Firefox, scrolled to a synthetic article paragraph, selected it by dragging and invoked Ctrl+C. Independent page instrumentation confirmed the full selection stayed visible and focused. An independent X11 reader found the exact paragraph on the clipboard, which had been seeded with different text. Developer Tools stayed closed. The registered run took 36.238 s, 12 calls, five screenshots, nine native pixel reads and 275,318 reply bytes. The missing-provider run took 36.086 s, 12 calls, six screenshots, ten reads and 316,736 bytes. Tool time was 0.816 / 0.515 s, instrumented panel work 0.544 / 0.430 s respectively. Both used zero model calls and waited zero seconds for handoff. The first client supplied an unnecessary session ID to its first inspection and recovered. The second tried one named click before switching to coordinates. The tool descriptions and status guidance were clarified following those trials.

After clarifying the guidance, both article trials were repeated with a fresh agent. The missing-provider run switched directly to pixels and used ten calls, five screenshots, nine native pixel reads and 267,284 bytes in 31.968 s. The registered run used a successful named click and seven screenshots in 13 calls (nine native reads, 370,551 bytes, 55.003 s). Its first Ctrl+End lacked a frame and was rejected before dispatch. The client took a fresh frame, scrolled, dragged and copied. Both selections and clipboards matched without a local model or a handoff. The registered repeat did not call `inspect_window`, so it could not test whether the wording alone fixed the unnecessary argument.

## Deterministic measurements

- Five runs of the German Firefox form over public MCP stdio passed the independent form-state checks. Median elapsed time was 1.627 s and nearest-rank p95 was 1.709 s. The initial overview occupied 4,331–4,332 structured JSON bytes. Panel counters for native capture and model inference stayed at zero throughout the semantic workflow, including the second client's requests.
- In a warm Firefox session, exact field lookup took 22.85 ms median and 28.39 ms p95 over 20 calls. Substring inspection took 57.91 ms median and 83.84 ms p95. Replies were 714 and 1,210 bytes respectively. Both used zero captures.
- Forty paired-path field trials verified the exact text and an empty sibling. At both Natural and Slow pace, using a reference reduced the median size of the two replies from about 85 KB to 1,372 bytes. The field checks added about 100 ms median on four-character input. [Timing table, setup and reproduction](semantic-input-qualification.md)
- With the Firefox provider unavailable, a discovery attempt followed by a screenshot took 29.05 / 36.20 ms on baseline and 29.55 / 33.99 ms on the feature (median / p95, 20 samples per version). A direct screenshot for visual content took 21.55 / 25.85 ms and 21.18 / 22.71 ms respectively. These local round trips exclude agent deliberation.

## Wikipedia search and article-link follow-up

In a private 1920 × 1200 X11 session, Firefox displayed a locally served copy of Wikipedia's Cat article with its Vector and site styles. The first public call, `inspect_window({})`, returned 48 controls with partial coverage. Among them were Firefox's address bar, the page's Search button, and a text field named “Search Wikipedia” with its own reference. The page supplies that accessible name via `aria-label="Search Wikipedia"`.

A real Codex agent received just the goal of entering `cats` in the Wikipedia page search without submitting it. It called status, inspected the window with empty arguments, clicked the field reference, refreshed that reference to confirm focus and typed. The page reported focus on `searchInput` and the exact value `cats`, with no navigation. This took five calls and 22.94 s with zero screenshots or internal pixel reads. The prompt supplied no tool names, provider labels or coordinates.

In a separate two-tab replay, three runs per build activated the field by reference and entered `cats`. The fixture independently confirmed focus and text. With the visible “Cat intelligence” link scrolled into view in the second tab, the previous exact-name click failed before dispatch in all three runs. With the corrected ownership traversal it opened the expected article in all three. The destination was verified from the local HTTP request. No captures or model calls were required. Median exact field lookup went from 450 to 217 ms. Median exact link lookup went from 379 ms (rejected) to 218 ms (matched). Cold search inspection measured 522 and 716 ms respectively. The site assets were served locally with external scripts disabled. The original session did not identify which native scope check failed.

A separate native GTK regression places two windows belonging to one app at identical coordinates. It verifies inspection in both focus directions, exclusion of the inactive window's controls, and refusal when both windows have identical titles. The fixture and a large-article Firefox test run in the Linux workflow.

## Acceptance record

“Verified” describes the environment and test named in each row. “Partial” identifies separate qualification still outstanding.

| ID | Result | Evidence |
| --- | --- | --- |
| A1 | Verified on X11 | Firefox stdio substring discovery finds the toolbar's New Tab control. Exact-name Firefox activation still works. |
| A2 | Verified on X11 | Native GTK and Firefox fixtures exercise off/on/mixed, selected tabs, focus and expansion, with application-owned state. |
| A3 | Verified on X11 | Large native form, bounded traversal, filtered and narrowed reads, partial coverage and capture/model counters. |
| A4 | Verified in virtual X11 | View-only grant, occlusion, protected-field sentinels, off-output windows and guarded delivery after takeover or revocation. |
| B1 | Verified on X11 and in dispatch tests | Scoped duplicate-label reference activates Work once. Changing the identifying group during movement prevents the press. |
| B2 | Verified on X11 and in dispatch tests | Test checks state before motion, before press and after release. Already satisfied, changed during motion, disabled, unknown and unverified outcomes have separate assertions. |
| B3 | Verified on X11 and in controller tests | Two stdio clients, malformed/expired/evicted refs, handoff and stop/restart. Four native runs replaced the GTK modal and restarted the provider process. An identically named checkbox in a new window could not verify the old action. |
| B4 | Verified | Exact names, frame clicks, expected-result verification and conflicting selectors have regression coverage. |
| C1 | Verified on X11 | Both form fixtures check the receiving field and sibling. Targeted requests validate focus and eligibility, and conflicting evidence is rejected. |
| C2 | Verified on X11 and in dispatch tests | Native GTK moves focus to the sibling when the first character arrives. MCP reports one confirmed unit, the first field contains `A`, the sibling stays empty, no keys remain down, and replay leaves both values unchanged. A blocked native-dispatch double exercises takeover and uncertainty for an in-flight unit. |
| C3 | Verified | Firefox replay produces the string once. Replay tests cover changed text/target, old sessions, duplicates in progress, uncertain delivery and stored outcomes after ref expiry. |
| C4 | Verified on X11 and in controller tests | Forty measured field inputs, bounded provider checks, interrupted dispatch, existing keyboard layouts, shortcuts and holds. |
| D1 | Verified | Native stdio tests cover an unfamiliar dialog, one-call exact click, a disabled button and visual-only content. The Firefox canvas trial used a screenshot. |
| D2 | Verified on X11 | Unique, ambiguous and disabled GTK/Firefox previews with Ollama off. GTK counts zero preview activations and rejects a replaced target. Existing visual and keyboard preview regressions pass. |
| D3 | Verified on X11 and at protocol boundaries | Both real adapter/panel version combinations omitted the new capability flags, returned a screenshot and clicked the GTK checkbox by exact name. The new adapter with the old panel returned unsupported for inspection. The old adapter with the new panel did not list the tool. Stdio tests exercise replacement and independent flags. |
| D4 | Verified in controller and protocol tests | Local activity interrupts delivery, rotates the token and invalidates evidence. Recovery asks for fresh evidence after handback. No physical takeover trial in this run. |
| P1 | Partial | GTK and Firefox ran on private D-Bus/Xvfb. A private TigerVNC session supplied two adjacent RandR outputs. Mixed per-output scaling and a physical desktop were unrun. |
| P2 | Partial | Read-only macOS AX path implemented. Rust adapter and stdio tests passed on Linux. Native Swift/AppKit, AX trust, display visibility and permission changes need a Mac. Reference input on macOS is intentionally unsupported. |
| P3 | Intentionally unsupported for current portal backend | A monitor stream and desktop-wide AT-SPI focus do not establish focused-window visibility on the granted output. Wayland feature and private portal regression checks passed. Live GNOME/KDE portal trials were unrun. |
| P4 | Intentionally unsupported | No Windows sharing backend in this checkout. Portable protocol and capability gates reviewed. No Windows native or cross-build result. |
| E1 | Verified on X11 | Real client GTK form, independent row and field state, plus German Firefox fixture and internal zero-capture/zero-inference assertions. |
| E2 | Verified on X11 | Scripted public stdio regression plus two real-agent Firefox article trials, with and without a provider. Exact visible selection and clipboard verified independently. |
| E3 | Verified in fixture and protocol tests | Recycled controls, duplicate labels, modal replacement, disabled targets, focus loss, interrupted delivery, disconnect and revocation. Visual canvas handled through the screenshot route. |
| E4 | Measured on this laptop | Workload timings, sample sizes, reply bytes and capture counts above. The real-agent samples are too small for a meaningful p95. |

## Reproduce and qualify remaining environments

The [Linux workflow](../.github/workflows/linux.yml) contains the private-bus/Xvfb setup and exact GTK, Firefox, selection, capture and input commands. For the two-output case, build the desktop executable, install TigerVNC and set `DESKTOP_MCP_TEST_BIN` to the compiled executable. Run `python3 scripts/test-x11-multi-output.py`. The virtual server rejected a 1.25× per-output transformation. To qualify physical mixed scale, start a view-only X11 share on one output, straddle the form across outputs with different scales, obscure it, switch focus, and check the sharing preflight. The panel refuses ambiguous mixed-scale layouts. For an accepted layout, verify that off-grant and obscured labels stay absent. The physical panel had no active grant during this run.

Run `cargo test --locked --features macos` and `bash scripts/test-macos.sh` on a Mac. The native permission, browser, display and stall exercises use a consented test account. [macOS qualification procedure](macos.md)

For GNOME and KDE, start a monitor-only portal share, check the semantic capability flags, focus apps on each output and obscure, resize and move them. Check the granted visual stream, end the share during a read and verify revocation. Neither compositor was running in this X11 environment. A future Windows UI Automation backend needs foreground and display attribution, mixed DPI, protected and elevated windows, and lock/revocation checks. [Platform plan](screen-observation-plan.md)

The locked desktop build, default and desktop test suites, Rust macOS feature tests, Linux X11/Wayland feature checks and ordinary desktop Clippy passed. Strict desktop Clippy with `-D warnings` also reports seven existing diagnostics on the unchanged baseline, covering constant-sized chunk iteration, function argument counts, an async test lock and redundant integer conversions.

## Cinnamon workflow regression, December 2026

Ten goal-only Codex clients used the public stdio adapter and real applications on independent 1024 × 768 private Cinnamon X11 desktops. Each case used Natural (Fast) input and a fresh home directory. The fixtures checked clipboard text, saved files, submitted fields, selection, window state or image pixels as appropriate. These are three runs of the suite with one sample per task in each run.

| Measure across ten tasks | Before repairs | Repaired, original startup preference | Repaired, accessibility enabled before app launch |
|---|---:|---:|---:|
| Passed application checks | 10/10 | 10/10 | 10/10 |
| Successful window inspections / attempts | 1/20 | 61/64 | 48/51 |
| Successful accessible clicks / attempts | 1/28 | 26/37 | 34/46 |
| Screenshot requests | 169 | 74 | 65 |
| Captures including internal checks | 276 | 110 | 104 |
| Local model calls | 0 | 0 | 0 |
| Public tool calls | 399 | 284 | 268 |
| Tool errors | 111 | 34 | 26 |
| Wall time | 672.5 s | 586.0 s | 581.7 s |
| Time inside public tool calls | 40.0 s | 42.6 s | 43.2 s |

The clients chose their own actions. Time outside the tools includes agent and network latency. The third run explicitly enabled desktop accessibility after Cinnamon finished starting. Further targeted tests qualified fixes discovered during these runs. The totals above describe those suite runs and include the failures that prompted the follow-up work.

- On the same decorated GTK window, the earlier panel could not bind any of three inspections. The repaired panel found the same named control three times in 9–15 ms.
- In Xed on a private 1920 × 1200 display, the earlier panel sent zero filename events to a focused Save As dialog at the screen edge. The repaired panel exposed its unnamed focused entry, typed through its reference and saved the requested filename with independently verified bytes. This path used zero screenshots and zero model calls. The X11 regression also covers an off-display client, a grant boundary and a reparented focus proxy.
- Nemo supplied filenames in icon view with no reliable screen position or verifiable ownership. Inspection reported partial coverage and withheld the names. After an ordinary switch to List View, the client found the file by reference and selected it. Nemo confirmed the sibling folder stayed unselected. The native test checks zero captures and zero inference calls.
- A changing insertion caret in Xed reproduced a rejected drag. After bounded resampling the original endpoint regions matched, and the text selection contained exactly the requested word. A hovered Firefox link opened its native context menu in one right-click with one pre-motion capture.
- Five fresh Firefox sessions exercised the final build through public stdio. The fixture independently verified the selected option, field contents and activation counts. Each semantic run made zero captures and zero local model calls. The median time for that portion was 1.61 seconds.
- A fresh goal-only client completed the Firefox registration task in 17 calls with zero tool errors. It filled the form using accessibility, requested one screenshot before submitting and one afterward, and submitted the requested values exactly once.
- A fresh Nemo client switched to List View, renamed and moved the intended file, and preserved the sibling file. It made 31 calls and requested six screenshots. Its two failed lookups tried different punctuation for the same context-menu item, then a coordinate click worked. The recovery instruction now directs the client to the visible item after the first miss.
- Separate stdio connections to executable images still running on this laptop returned 12, 17 or 19 tools. The current desktop adapter returned 19. Restarting a sharing panel and reconnecting a client refresh different processes.

The suite and optional Nemo test can be reproduced with the [workflow benchmark instructions](../scripts/workflow-benchmark/README.md).

## End-to-end action round trips

Three goal-only Codex clients per build ran on fresh private Cinnamon X11 desktops with accessibility enabled, Natural (Fast) input, and the same model and reasoning settings. The tasks checked the submitted fields and submission count, the intended file paths and contents, and the exact copied paragraph and editor window state.

| Workflow | Before wall time | After wall time | Before MCP calls | After MCP calls |
|---|---:|---:|---:|---:|
| Firefox registration | 52.0 s | 42.2 s | 18 | 13 |
| Nemo rename and move | 78.9 s | 71.4 s | 31 | 31 |
| Firefox copy into Xed | 64.0 s | 62.2 s | 23 | 22 |
| Total | 194.9 s | 175.8 s | 72 | 66 |

All six runs passed. Time inside MCP fell from 10.8 to 10.7 seconds. Screenshot calls went from 17 to 18 because the copy client had to recover from a drag request that omitted the required session and frame IDs. The panel dispatched no input for that invalid request. Neither build called a local model. These are individual runs with variable client and network timing.

The faster registration trace reused the field reference directly after a click. It then used `expected_focus_ref` for typing, Tab, and type-ahead without another inspection between those keys. Native tests also cover one-use evidence, a shortcut rejected when focus shifts inside the same window, a focus timeout after input, and replay without stale authority. Nemo used no focus expectations and made the same number of calls, including visual fallback for unverified icon geometry.

## Desktop sequences and observation choice

The same three goal-only cases were run again on private Cinnamon X11. The baseline uses the original standalone-tool build. The profiles use the same Codex client and model. All runs passed the independent form, file and article checks.

| Build and client effort | Total wall time | Public calls | Image replies | Inside MCP |
|---|---:|---:|---:|---:|
| Standalone tools, high | 194.9 s | 72 | 17 | 10.8 s |
| Focus evidence, high | 175.8 s | 66 | 18 | 10.7 s |
| First desktop sequence build, high | 172.8 s | 38 | 19 | 25.7 s |
| Tuned desktop sequences, high | 146.3 s | 37 | 19 | 21.1 s |
| Tuned desktop sequences, medium | 140.0 s | 38 | 21 | 19.9 s |

These are individual runs with independently chosen client actions. The high-effort comparison measured a 25% reduction from the original baseline. The medium profile was slower on the form and faster on the other two cases. Both profiles fell short of the 50% wall-time target. The early sequence client omitted a required replay key and retried after incorrect or premature launch waits. The tuned build requires the key in the tool schema, matches app names case-insensitively and waits for verified focus. Nemo still took more than eight seconds to appear in both tuned runs. In that benchmark build, the client used a Nemo-specific List View suggestion, selected the intended file and renamed it via F2. The current build reports incomplete icon geometry and lets the client choose an available view or use a screenshot.

The sequence tests verify completed-prefix receipts and replay without sending the steps twice. Document observations restrict results to verified document controls. Conditional observations fall back to one screenshot if a query has no usable controls. The delayed screenshot option allows a short redraw interval before a single capture. The last two options have native protocol coverage and are distinct from the tuned three-workflow timing totals.

A fresh high-effort form run on the final build took 34.9 seconds and seven calls. It submitted the correct values once. The client used the delayed screenshot on Submit and received the confirmation in that reply. The earlier attempt had omitted the window guard for its named action and was rejected before dispatch. The client did not select conditional observation. Only the form was rerun on this final build.

The routing audit shortened the startup instructions and put accessibility first for controls. A form rerun with the revised instructions passed in 38.6 seconds with six calls, zero rejected requests and two screenshots. The client used document inspection to discover the form and submitted by reference. It took one image before submission and one for the resulting confirmation. The previous run also used two images. This pair does not establish a reduction in screenshot use.
