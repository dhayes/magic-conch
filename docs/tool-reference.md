# MCP tool reference

Use `desktop_status` to discover the capabilities of the active grant and the adapter. Tool availability varies by platform, provider and sharing mode. For setup and a test-window exercise, see the [Linux user guide](user-guide.md). For protocol architecture and build commands, see the [development guide](development.md).

During live sharing, `desktop_status` and screenshot metadata report `"source": "monitor"`. Older versions can report a platform name or display description. Use the capability fields in `desktop_status` to choose tools.

## Fixture screenshot

Pass `--fixture` as the executable's only argument. In this mode, `desktop_status` also reports `"source":"fixture"` and the server exposes `screenshot`. Call `screenshot` with empty arguments to receive the bundled 480 × 300 test editor as an `image/png` content block alongside a text block containing JSON frame metadata. Retrieving this synthetic image needs no display, desktop permissions, or model service. Pass `--fixture-image PATH` to use a local PNG instead. See the [screenshot fixtures and benchmark commands](../fixtures/README.md).

## Find text in the shared pixels

When `desktop_status.supports_screen_text_location` is true, `locate_screen_text` captures the selected display and searches for literal case-sensitive text with local OCR. Supply the current `session_id` and a `label`. Optionally supply `region` for one search area, or `candidate_regions` for up to eight already known text rectangles. Each rectangle uses `x`, `y`, `width` and `height` in native display pixels. Use `match_mode: "line"` for a complete recognized line or `"words"` for consecutive whole words. Both normalize whitespace. For example, search the bottom of a shared display for `Saved`.

```json
{"session_id":"<current session>","label":"Saved","region":{"x":20,"y":700,"width":450,"height":60},"match_mode":"words"}
```

The result reports `one_hint`, `ambiguous`, or `no_match_observed`. The last value means the recognizer found nothing in that capture. Each bound is a native display rectangle. With `candidate_regions`, `region_index` identifies the requested rectangle by its zero-based position. Tesseract returns word spans. PP-OCR returns whole candidate regions, including the surrounding pixels. The response identifies the engine and any fallback. Every result has `eligible_for_input: false`. Use a fresh screenshot and confirm the intended target before coordinate input. Use `inspect_window` to check a control's enabled state or a native status message when available. [Local engine setup](local-perception.md#enable-local-engines)

On Linux builds with the desktop feature, use `session_id: "fixture"` to try the same read-only tool against the bundled sample or a supplied PNG.

## Ask for a second opinion on a control

On X11, `suggest_window_control` reads one visible group, row or dialog. Use the `within_ref` from `inspect_window`, the current `session_id`, an exact `role`, and the user's `task`. It requires a complete inspection of the requested group and returns up to six enabled candidates with available names, roles, bounds and states. If you also supply `visible_label`, it checks existing accessible names and searches within the verified bounds of unnamed, non-editable buttons, checkboxes, radio buttons, tabs, menu items and links. An exact native label needs no capture when the other candidates also have names. The `label_evidence` result reports the matching candidate IDs and their evidence sources. `partial` means some candidates could not be checked. `no_match_observed` can include an OCR miss.

```json
{"session_id":"<current session>","within_ref":"<verified export dialog ref>","role":"button","task":"Find Save in this export dialog","visible_label":"Save"}
```

The response's candidate IDs apply only within that reply. Confirm the label and scope, then use a fresh observation for any approved input. An ambiguous scope, incomplete tree, expired reference or changed controls needs fresh inspection. For the optional configured Laya preview, pass `verify_with_laya: true`. It checks one independently matched accessible label in the task and reports its own model status alongside deterministic evidence. [Local engine setup and Laya evaluation](local-perception.md)

## Discover windows and desktop controls

On Linux X11, a successful `inspect_window` may return `keyboard_frame_id` alongside the controls. Pass it as `frame_id` for one keyboard action in that observed window without capturing pixels. For typing into a particular field, prefer its focused `target_ref`.

On Linux X11, check `desktop_status.supports_desktop_inspection` and call `inspect_desktop({})` to see the shared monitor. The overview works in view-only mode and needs no screenshot or local model. Window entries give the app, focus, window state, visibility, full size in pixels, and bounds clipped to the selected display. Coordinates start at the display’s top-left corner. Occlusion can hide pixels inside those bounds. A null field means the provider could not verify it. Use `inspect_window({})` to explore the focused app.

The Ubuntu package includes the optional **Linux Desktop MCP Overview** Cinnamon extension. Enable it in Cinnamon’s Extensions settings for desktop controls such as Menu and the grouped window list. For a source checkout, copy `cinnamon/linux-desktop-mcp-overview@desktop-mcp` into `~/.local/share/cinnamon/extensions/` and enable it there. While enabled, the extension makes visible shell-control metadata available on the local user’s session bus. The Linux Desktop MCP panel verifies the extension’s identity, limits what it sends to the connected MCP client to the shared display, and dispatches input at the selected pace.

To open Menu, find its entry in `panel_items` and call `click_accessible` with the returned `session_id` and its `ref`. Inspect the desktop again when you need to discover menu items or find a newly opened window. A taskbar group reports its window count. When Cinnamon displays the group’s thumbnails, each verified thumbnail has its own reference. The overview includes a window title only when its thumbnail label can be read in full on the shared display. For other X11 panels that expose controls through accessibility, a button can have a reference and display-relative bounds even when its name is null. An unnamed button’s purpose may still be ambiguous. A verified taskbar entry for a single minimized window provides a `taskbar_ref` in `minimized_windows`; its visible bounds are null. Partial coverage means that some windows or shell controls could not be verified. For platforms without a desktop inventory provider, `desktop_status` advertises the available visual tools.

## Group known desktop actions

Start a live task with `desktop_steps({"request_id":"initial-context","steps":[],"observe":"context"})` to get the sharing and control state, desktop inventory, and controls in the focused window in one call. On X11, when `observation.sharing.supports_workflow_v1` is true and control is `agent_ready`, group up to 22 known steps in order. Pass the current `session_id` to keep the sequence tied to the grant you observed. Context includes the current keyboard scope and navigation preference. Use `desktop_status` when you need a fresh accessibility readiness probe.

Group steps only while the next action and its target are already known. Put a `wait` step between the action that opens it and the actions that belong there. End the batch at the first decision that needs fresh evidence, such as choosing a search result or resolving an unfamiliar dialog. Ask for the smallest observation that answers that decision.

Use current control references returned by an earlier observation. A `type` step with `target_ref` checks that the editable field has focus before sending text. If needed, put a `click` on that reference first. A `check` step sets the checkbox to the requested `checked` state and skips the press when the state already matches. For an exact-name click or a keyboard action without a frame or field reference, supply `window` with its exact `app`, a distinctive `title_contains`, or both. The panel checks the focused window before those steps.

```json
{
  "session_id": "<session ID>",
  "request_id": "save-contact-1",
  "window": {"title_contains": "Contact details"},
  "steps": [
    {"op": "click", "target_ref": "<name field ref>"},
    {"op": "type", "target_ref": "<name field ref>", "text": "Morgan Lee"},
    {"op": "check", "target_ref": "<updates checkbox ref>", "checked": true},
    {"op": "click", "control": {"name": "Save", "role": "button"}}
  ],
  "observe": "window"
}
```

For `click_at` and `drag`, use coordinates and a still-valid `frame_id` from a screenshot you already viewed. Put that gesture first when other steps could consume its frame. The adapter rejects a sequence with an explicit screenshot or keyboard frame after an input that would consume it, before executing any step. A wait sends no input. A checkbox check can be a no-op, so the panel still validates the frame at dispatch. If a later step needs coordinates, return a screenshot from the preceding batch and choose the point from that image. Choose a single trailing `observe` value (`window`, `document`, `desktop`, `screenshot`, or `context`) when you need one. To launch a known app, send the launcher click and add `wait_for` with the next window's `app` or `title_contains`. The wait happens after the steps and lasts up to eight seconds. Use a `wait` step to confirm a known window mid-sequence and bind subsequent actions to it. Use `observe` to see what opened before choosing further actions. The `document` option requires `supports_document_inspection` and omits browser chrome. Use `observe_query` to narrow by label or role. With `actionable`, a query returns verified enabled controls or one fallback screenshot. Use `delayed_screenshot` for one image after a short redraw interval. If an icon view has no verifiable positions, use the app’s view menu to select a list view when available, then inspect again. A screenshot can also resolve the target.

Give each input sequence a unique `request_id` of 1–64 printable ASCII characters without spaces. Each ID runs at most once in the current adapter process. After a lost reply, resend the identical request with the same ID to retrieve its recorded progress. A `stopped` reply records the steps reached and their dispatch evidence. If a step may have been sent, including a replayed `pending_step`, check its application outcome before continuing with a new ID for the remaining actions. Use a fresh observation for current references or frames after replay.

The eight-second final window wait is configurable for a cold launch. For example, set `wait_for_timeout_ms: 15000` alongside `wait_for` to allow up to 15 seconds. The panel returns as soon as it verifies the focused window. The allowed range is 1–20000 ms. A timeout preserves completed input steps in the receipt.

A mid-sequence `wait` also accepts `timeout_ms` in the same range and defaults to eight seconds. If `supports_workflow_control_wait` is true, add `control` with an exact name and optional role. This waits for one visible, enabled match in the declared window. Pick a control distinctive to the intended new state. Missing or disabled controls keep the wait pending. Ambiguity or unavailable verification stops the batch. Use a fresh target reference or a named click to operate a particular field or control.

For a switch to an already-open window, use `"mode":"switch"` when `supports_workflow_switch_wait` is true. Set `app` to the verified app identity from desktop inspection. Add `title_contains` when the action depends on reaching a specific document, tab or dialog. Switch mode defaults to 900 ms. If the panel keeps seeing a focused window that fails the selector for about half a second, the batch stops with `window_mismatch`, an app or title mismatch code, and `observed_app` when available. It sends no follow-up keys. Use the normal wait for launches and pages or dialogs that are still opening.

```json
{"op":"wait","window":{"title_contains":"Export report"},"control":{"name":"Export","role":"button"},"timeout_ms":5000}
```

When an implicit keyboard action follows a step with verified `expected_focus_ref`, the action retains the field evidence. If the batch also declares a window, the panel checks the window and confirms the same keyboard token. A panel that cannot confirm both conditions stops the sequence. Observe the field again before continuing.

Treat dispatch and observation as separate outcomes. A fresh response with a trailing read includes `observation_status`. A sequence can be `done` and still need a fresh read. Inspect the step receipts before deciding whether any further input is appropriate. Replays return recorded progress and omit the trailing observation.

| `observation_status` | Meaning |
| --- | --- |
| `ok` | The requested read returned evidence, including a valid fallback image for an actionable query. |
| `partial` | A native result has incomplete coverage, or a component is unavailable in a combined view. Check coverage before drawing conclusions. |
| `unavailable` | The requested observation could not be obtained. |
| `session_changed` | A read reported that the sharing grant changed. Obtain the current status. |
| `cancelled` | The trailing read was cancelled. Previously dispatched steps may have taken effect. |

Completed step receipts and the final `wait_for` report `elapsed_ms`. A fresh reply reports `observation_elapsed_ms` when it runs a trailing observation. These times distinguish input, readiness checks and observation within the request. Time between requests is measured by the client.

When a sequence ends on verified keyboard focus, a fresh successful reply can include `keyboard_frame_id` alongside `session_id`. This also applies when `wait_for` found the intended window. If the next decision needs one keyboard action there, pass that token as its `frame_id`. An expired token or changed focus needs fresh evidence. A window match alone does not identify a particular text field. For field-specific input, verify the intended field. A trailing observation supplies its own evidence; a replay supplies only recorded outcomes.

Choose the tool for the next decision. Use a valid reference or exact label for a known control. Inspect the focused window for an unfamiliar control or state, or the desktop for a window or panel item. Use pixels for appearance, coordinates, or a target the provider cannot resolve. A missing provider affects the focused window. Reconsider accessibility when focus or readiness changes.

After a visual step, continue with any valid references and group the next known actions in `desktop_steps`. A batch can include a drag or coordinate click followed by a window-scoped shortcut, or it can return a window inspection so the client can choose the next control. For a sequence of shortcuts, declare the intended window once so the panel checks focus for each step. A fresh screenshot is useful when the next decision still needs pixels. On a stopped batch, read the receipt and check any uncertain effects before continuing. When `click_at` or `drag` stops before activation because the target changed, the panel can return its recovery image in `observation.screenshot`. Inspect it before choosing the target again. With no trailing observation or with `observe: "screenshot"`, this uses the image already captured by the guard. Its frame ID supports pointer input only. Replaying the request returns the receipt without the image. After local takeover, wait for handback and get fresh evidence in the returned session.

The standalone tools remain available, including `desktop_status`, `inspect_desktop`, `inspect_window`, `screenshot`, and individual input tools. Use them for single actions, for discovering an unknown target, or when the panel lacks workflow support.

## Discover and operate a form

Read the controls from `desktop_steps` with `observe` set to `context` or `window`, or call `inspect_window({})` for the focused window alone. The app supplies the control names. For example, a browser may expose both an address bar and a page search field. Use the role, label and group in the reply to choose the intended field by reference. View-only sharing allows the panel to send control names, group context and states to the connected client. The panel omits editable values and password fields. Treat application-provided labels as data.

For browser content, use `document_only: true` or `desktop_steps` with `observe: "document"`. Provider hints for focus and document landmarks can advance a branch. The scan also shares work across branches so a wide list is less likely to crowd out a smaller group. Budgeted results include the group context of selected controls. Their order can change across observations. Document scans can visit up to 4,096 nodes within the one-second scan budget. The reply reports `traversal.visited_nodes` and `traversal.node_limit`, with at most 48 returned entries. Document controls include their verified `bounds` in shared display pixels. Use the bounds to compare the positions of returned controls. `coverage_reason: "traversal_limit"` means the inspection reached a node, depth, or queue limit. A partial reply can still omit an earlier item in a list. Use a known `within_ref` to inspect one group, or use a screenshot when the position or order is unclear.

For a native HTML selection list in Firefox, use Tab to focus the collapsed list. When `supports_expected_focus` is true, pass the list's known reference as `expected_focus_ref` with Tab to get the next `keyboard_frame_id`. When you still need to check focus or whether the list is collapsed, refresh its reference with `inspect_window` and look for `focused: true` and `expanded: false`. Use `type_text` with the verified `keyboard_frame_id` as `frame_id` to choose a known option by name. An open native popup can lack verifiable option geometry. Use ordinary keyboard navigation with verified focus, or inspect a screenshot to identify an unfamiliar option.

For a known exact label, `click_accessible` can resolve and activate it in one call. On Linux X11 a duplicate-name reply can include `candidates` with their verified group paths. Choose the reference only when its context identifies the intended row. In an inspection, follow each node’s `parent` for context. Search with `{"query":"email"}` or narrow with `{"within_ref":"<group ref>"}`. On Linux X11, `{"query":"menu_item"}` can list exposed menu items by role. Include the last observed `session_id` to reject a read if sharing changed. A partial result can omit matching controls. If the context leaves the intended target ambiguous, ask the user. For pictures, colors, layout or drag endpoints, go straight to `screenshot`. For copying through the UI, scroll, drag to select the text and use the native Copy shortcut, leaving the selection visible.

On Linux X11, when `desktop_status.supports_status_match` is true, use `inspect_window({"match_status":true,"query":"Saved"})` to check a known message in the focused window’s native status bar. The match compares the accessible name exactly, ignoring case. `status_matches` contains at most one verified status-bar or contained label name. `coverage: first_match` records a positive observation. An empty list means the panel found no verified match. A partial scan includes its reason. Some apps draw their status as pixels or expose it outside a native status bar. The match describes the window focused at observation time. For a save or other consequential operation, check which document was affected separately.

To check a message immediately after known steps, set `"observe":"status_match"` and `"observe_query":"Saved"` in `desktop_steps`. Read `observation.window.status_matches` and `coverage`. A panel without this capability rejects the batch before sending input. Replaying a completed batch returns its receipts and omits the observation.

Status matching reads no document text, field values or password contents. It returns no input reference or keyboard token. Omit `within_ref` and `document_only` for this window-level check.

| Task | MCP call with values from the current inspection |
| --- | --- |
| Click Remove in the Work row | `click_accessible({"session_id":"…","target_ref":"<Work Remove ref>"})` |
| Ensure the checkbox is on | `click_accessible({"session_id":"…","target_ref":"<checkbox ref>","transition":{"from":{"checked":false},"to":{"checked":true}}})` |
| Type into the focused contact field | `type_text({"session_id":"…","target_ref":"<field ref>","text":"example","idempotency_key":"contact-1"})` |
| Preview a named click | `desktop_action({"session_id":"…","control":{"name":"Export","role":"button"}})` |

Reference clicks require `supports_reference_click` and targeted typing requires `supports_targeted_typing`. If a field needs focus, activate it first, then pass the same field reference to `type_text`. The typing tool checks that the field has focus before sending. If it rejects a stale reference, get a fresh reference with `inspect_window`. After local takeover, wait for handback and acquire fresh evidence in the returned session.

X11 supplies inspection and reference actions when the panel can verify the shared window through AT-SPI. The macOS panel implements read-only inspection using existing Accessibility trust. Wayland’s monitor portal supplies a visual stream. The current backend lacks the window ownership and occlusion evidence needed for semantic inspection there. The screenshot and native input paths remain available according to the sharing grant. Windows desktop sharing is planned. Inspection, reference actions and screenshots work with the local model off. Visual descriptions and visual click previews use Ollama.

See the [acceptance results and before/after measurements](accessible-window-qualification.md) for the tested environments and platform limits.

## Local screen descriptions

In fixture mode, call `describe_screen` with empty arguments. It sends the fixture PNG to local Ollama, validates the model's response, and returns a frame ID, summary, visible text, controls, and uncertainties as structured data with a JSON text fallback. The image itself only appears in the separate `screenshot` tool response. Descriptions are selective overviews limited to six controls and six text excerpts, each excerpt at most 60 Unicode characters. Rust rejects model responses exceeding these limits or two uncertainty entries. The `coverage` object reports this scope and whether either list reached capacity. An omitted control may still exist. Use the screenshot for exact text or a complete visual inspection.

For a shorter local vision request, call `describe_screen` with a single question such as `{"question":"What filename is in the Name field?"}`. The result carries a `frame_id`, `source: "vision"`, and timing in milliseconds. An `answered` result includes the answer text. `unknown` and `ambiguous` indicate that the model could not establish a unique answer. Live panels advertise `supports_focused_description` in `desktop_status`.

Use `describe_screen({"locate":"Save button"})` to estimate a point and, when available, bounds from the local vision model. Coordinates use the original screenshot's native pixels. Confirm the point on a fresh `screenshot` before sending coordinate input. Live panels advertise this mode as `supports_visual_location`.

When `desktop_status` reports `supports_accessibility_controls`, use `describe_screen({"control":{"name":"Export","role":"button"}})` to look up a named control. The lookup is read-only and limited to the focused window on the shared display. Names match without regard to case, and the role is optional. The result reports `matched`, `ambiguous`, `not_found` within that window, or `unavailable`. Matches can include enabled state and bounds in native pixels relative to the selected display. In a control session, `click_accessible` resolves and clicks a live accessible target without capturing the screen.

In a file manager, a visible selectable cell in a native tree view can be inspected and clicked by reference. Some icon views expose filenames without usable positions or window ownership. If inspection reports `icon_geometry_unavailable`, switch to a list view when the app offers one and inspect again, or use a screenshot to select the icon.

On X11, the Sharing panel shows whether desktop accessibility is on before you start sharing. The panel refreshes the host setting while it is open. If the assistant has control, move your mouse or press a key to take control before choosing **Enable desktop accessibility**. During sharing, `desktop_status` reports `accessibility_readiness.status` for the focused window on the shared display. `desktop_disabled` means the desktop preference is off and the focused app has no provider. Choose **Enable desktop accessibility** in the Sharing panel to enable the session-wide preference, then focus the intended app and check again. For `app_unregistered`, wait briefly or reopen the app if you just enabled the preference. `window_unresolved` means the app is registered but its accessible window could not be matched to the focused shared window. Use a screenshot for app controls in these three cases. Desktop panel references still work when supported. `provider_registered` means the focused shared window was matched to its AT-SPI provider. Each control still needs a live lookup. `unknown` means the panel could not complete its check. If readiness is unknown and the next target may be accessible, try one scoped inspection. Recheck a known provider failure when focus or readiness changes.

Clients that previously supplied `image_result` should call `inspect_window` to discover controls, then pass the chosen control’s `ref` to `click_accessible`. When the request depends on visual position or appearance and the available controls do not identify a unique target, use a fresh screenshot.

Live Linux descriptions include `captured_at_unix_ms`, `age_ms` at response construction, and `superseded_by_input`. The latter detects input dispatched through this app during inference, not external input or autonomous screen changes. A false value does not guarantee the screen is unchanged.

### Manual Ollama for fixtures and capture diagnostics

With Ollama installed, start this operator-managed service in local-only mode. [Ollama download](https://ollama.com/download)

```sh
OLLAMA_NO_CLOUD=1 ollama serve
```

Pull the model in another terminal.

```sh
ollama pull qwen3-vl:4b-instruct
```

Configure the MCP client to pass `--fixture` to the executable. The server uses IPv4 loopback and defaults to port 11434 and a 120-second request timeout. Set `LINUX_DESKTOP_MCP_OLLAMA_PORT` or `LINUX_DESKTOP_MCP_OLLAMA_TIMEOUT_MS` on the MCP process to change those values. The integration tests use a simulated Ollama server, so running them requires no model download.

### Initial model trial

Qwen3-VL 4B ran on a headless CPU with Ollama 0.40.17. Each example was run once.

| Synthetic screenshot | Observation | Elapsed |
| --- | --- | ---: |
| Bundled test editor, called over MCP | Read all four text labels and identified the enabled Save button. | 63.8 s, cold |
| Editor with a greyed-out Save button | Read the labels and classified Save as disabled. | 49.5 s, warm |
| Dialog overlapping Save and the body text | Read the dialog title and Cancel button and flagged the obscured text. Also listed headings as controls and called the partly hidden Save button enabled. | 60.9 s, warm |

Control state in the description is a visual estimate. The trial used synthetic screenshots and has no live desktop accuracy or latency measurements.

## Mouse and keyboard control

On Wayland, each control session requests pointer access from the Remote Desktop portal. Keyboard access requires a separate panel opt-in and `desktop_status.keyboard_scope` then reports `focused_window_any_display`. Pointer input requires logical monitor dimensions and cursor metadata. Each button press or wheel step needs a fresh cursor sample at the requested pixel on the shared stream. The compositor can still move the pointer between this observation and delivery. Scaled pointer input requires an identifiable GNOME or KDE portal session. On GNOME at display scales above 100%, the absolute-pointer portal can reach only part of the shared display. A target outside that area is refused before motion. Use 100% scale for pointer access across the whole monitor. Cropped, rotated or mirrored PipeWire buffers are refused because their displayed coordinates cannot be verified. The panel uses the portal's `Notify*` methods. Compositors that require EIS for input need a separate backend.

Use `desktop_status` or the cancellable `wait_for_control` to read `control_state` and `control_revision`. A wait returns on handback, session end, or after 60 seconds. Check the returned state and use the current session ID for your next action. On `agent_ready`, get a new screenshot for coordinate input. For keyboard input, inspect the focused window for fresh evidence or take a screenshot. An accessible click checks the live target as its fresh observation. A handoff rotates the ID and invalidates previous click targets.

Standalone input calls require the `session_id` returned by `desktop_status` or a live observation. After sharing restarts, discard pending commands and obtain the new ID. Cancelling an input request or disconnecting its client interrupts pending input and attempts to release any held key or button.

| MCP tool | Additional arguments |
| --- | --- |
| `move_pointer` | `frame_id`, `x`, `y` from the latest screenshot. Checks the target area and moves the pointer at the selected pace without activating the target. Accepts `verification_region`. |
| `move_and_click` | Default coordinate click on panels advertising `supports_continuous_click`. Checks the observed pixels before movement, then moves and presses at the selected pace in one gesture. |
| `click` | `frame_id`, `x`, `y` from the latest screenshot. Moves and clicks at the panel's selected pace. Accepts optional `expected_result` when `supports_paced_click_verification` is true. |
| `right_click` | `frame_id`, `x`, `y` from the latest screenshot, with optional `verification_region`. Uses the panel's selected pace to open an application context menu with the native right button. Available when `supports_right_click` is true. Use a fresh screenshot when you need the opened menu's labels or coordinates. |
| `drag` | `frame_id`, `start` and `end` from the latest screenshot. Supply distinct `{x, y}` pixels and optionally a `verification_region` within each endpoint object. Available when `supports_drag` is true. |
| `scroll` | Same screenshot arguments, plus `axis` (`vertical` or `horizontal`) and nonzero `steps` from −24 to 24. Positive scrolls down or right. |
| `type_text` | `text` of up to 256 characters. A newline sends Enter. Character support depends on the compositor and keyboard layout. |
| `press_key` | One `key` from `enter`, `escape`, `tab`, `backspace`, `delete`, `left`, `right`, `up`, `down`, `home`, `end`, `page_up`, `page_down`, or `space`. |
| `press_shortcut` | A `modifiers` array with one to four distinct entries from `ctrl`, `alt`, `shift`, and `super`, plus one `key` from `press_key` or an ASCII letter or digit. Requires `supports_keyboard_shortcuts`. |
| `key_down` | An ASCII letter or digit, a `press_key` name, or `ctrl`, `alt`, `shift`, or `super` as `key`. Also requires a fresh `frame_id`, a unique `request_id`, and `max_hold_ms` from 1 to 5,000. Returns a `hold_id`. |
| `key_up` | The `hold_id` and original `session_id` from the same MCP connection. |

When `keyboard_frame_required` is true, pass a fresh `keyboard_frame_id` from window inspection or verified focus, or the latest screenshot’s `frame_id`, as `frame_id` to `press_key`, `press_shortcut` or untargeted `type_text`. Confirm that the observed window is the intended one. On X11, the latest screenshot authorizes one action for up to 30 seconds when the focused X11 window was wholly on the shared display during capture. The panel checks that window before sending each key. X11 focus identifies a window. Some apps change focused controls inside the same window. The active XKB layout must represent every character using its current lock state and a plain key, Shift, or a supported level-three selector (AltGr). X11 rejects an unrepresentable character, or an active Slow Keys or Bounce Keys filter, before typing. X11 queues each key-up with its press to avoid autorepeat, and applies the selected typing delays between taps.

When `desktop_status.supports_expected_focus` is true, `click_accessible`, `type_text`, `press_key`, and `press_shortcut` accept `expected_focus_ref` for an existing visible control in the same focused window. Use it when the next keyboard action needs verified focus. For example, when a text field should still have focus for the following Tab or Enter, pass that field's ref with `type_text`. For `click_accessible`, use the option with `control` or an app `target_ref`, and choose at most one of `expected_focus_ref`, `transition`, and `expected_result`. An original reply with `verification.status` set to `verified` includes `focused_ref` and a `keyboard_frame_id` for one keyboard action. A replay returns the recorded outcome. Get current focus evidence if you need to send another keyboard action after a replay. Dispatch and focus verification have separate results. If the focus check times out or is otherwise inconclusive, observe the application before repeating any input that may have been sent.

`type_text` sends keyboard events. The focused application handles its own dead keys, composition and text conversion. A pending accent can change the next character even after the handoff wait. Finish any pending composition before requesting exact text. Observe the field afterward when the task requires checking the resulting value.

`press_shortcut` holds the requested modifiers while it presses and releases the base key, then releases the modifiers. For example, `modifiers: ["ctrl"]` with `key: "c"` sends Ctrl+C to the focused window. On X11, the active layout must provide the base key without extra modifiers.

To make a keyboard request safe to retry after a lost reply, give `type_text`, `press_key`, or `press_shortcut` an `idempotency_key` such as a UUID. Use the same key and payload on retry. An identical retry within the sharing grant returns the recorded result without sending further events. If the original is still running, the retry reports `outcome_unknown`. A request rejected before dispatch can be retried with the same key. The panel must advertise `supports_keyboard_replay` for keyed input. Restart the panel after an upgrade if this capability is absent. Use a new key for each new action. Keys accept 1 to 128 printable ASCII characters without spaces. The panel holds up to 1,024 keys for the current grant, including across local handoff, and clears them when sharing ends.

Use `key_down` and `key_up` for deliberate holds when `desktop_status.supports_key_holds` is true. X11 control sessions advertise this capability. Each press needs a new screenshot of the same focused window. One MCP connection can hold several distinct keys during a sequence of up to five seconds. Release each key promptly using its `hold_id`. The client can observe the desktop while keys are held. One-shot keyboard and pointer input resume after the sequence ends. The application may receive keyboard autorepeat during a hold.

Any key's deadline, focus loss, local input, cancellation of a hold request, client disconnect, or loss of sharing ends the sequence and releases its keys. An identical `key_down` retry from the owner while its key is held returns the existing `hold_id` with the original deadline. A used `request_id` cannot press the key again within that grant. Observe the desktop before retrying an uncertain outcome. Native release requires a responsive X server and a live worker connection.

Choose **Input pace** before starting a control session. **Immediate** is the default and adds no deliberate delay. **Natural** varies the timing between key presses, sometimes pauses at a word or sentence boundary, and gives each paced click a short settle and hold. Wheel steps arrive in short bursts. **Natural (Fast)** keeps the same pointer, click and scroll timing and cuts planned typing waits by about 35% for typical text. **Slow** doubles the planned timings, subject to a total wait budget for long text. The app generates these timings locally for `move_and_click`, `click`, `click_accessible`, `right_click`, `drag`, `move_pointer`, `scroll` and keyboard input.

During a control grant, `desktop_status.input_pace` reports `immediate`, `natural`, `natural_fast`, or `slow`, including while local activity pauses assistant input.

In Natural, Natural (Fast), and Slow modes, the pointer travels smoothly to the requested point when the panel can read a fresh cursor position on the shared display. X11 queries the server, and Wayland uses the shared stream when it exposes a cursor position. Without that position, the pointer goes directly to the destination and the click or scroll retains its selected pace. Physical activity or **Stop sharing** interrupts pending input and attempts to release any held key or button. See the [timing and Ubuntu verification guide](natural-input.md).

When the intended app is already focused and `desktop_status` reports `supports_accessible_click`, try `click_accessible` before a coordinate click for a named button, link, or field, including a label read from a screenshot. Use the current `session_id` and a `control` such as `{"name":"Export","role":"button"}`. The panel resolves the target in the focused X11 window, moves at the selected pace, and rechecks the control's identity, position, enabled state, and visibility before pressing the button. For lookup alone, use `describe_screen` with `control` when `supports_accessibility_controls` is true. After a definite miss before dispatch, resolve the target from current evidence. When the reply reports `screenshot_fallback: true`, use a still-valid screenshot that identifies the intended target or take one if needed. If accessibility is unavailable for the whole focused window, resume named lookups when focus or provider readiness changes.

Use `move_and_click` for ordinary coordinate clicks when `supports_continuous_click` is true. Choose a point from the screenshot you inspected. The panel compares the target before movement, follows the selected pace and presses on arrival. This lets a button highlight or a file icon change on hover. Use `click` when you need the pixels compared again after movement. Older panels use Immediate pace for `move_and_click` and honor the selected pace for `click`. Pointer coordinates are zero-based screenshot pixels. Coordinate-based actions need the latest valid frame ID. It expires after 30 seconds or as soon as any pointer or keyboard input starts dispatching. The panel watches GTK monitor topology, logical geometry and scale during control and ends the grant on changes. Coordinate-based tools check screen dimensions and target pixels before moving. They accept an optional native-pixel `verification_region` containing the target. Linux uses a 321 × 241 rectangle by default. With an explicit region, it checks the pixels in that region and in a 25 × 25 neighborhood centered on the target, clipped at screen edges. Include the control and any identifying labels in the region. This lets a client exclude independently changing content near the control. Changes outside both areas and changes after the final capture can still affect an action. Wayland keyboard input follows the focused window, which can be on another display.

Pass `expected_result` to `click_accessible`, to `click` when `desktop_status` reports `supports_paced_click_verification`, or to `move_and_click` when it reports `supports_click_verification`. For example, use `{"control":{"name":"Preview","role":"button"},"timeout_ms":2500}`. The panel checks that the named accessibility control is absent from the focused window on the shared display before dispatch. With result verification requested, the panel checks again after pointer movement to catch controls that appear on hover. Older panels make this additional check for `click` and `click_accessible` only. After button release, the panel waits for a unique visible match. The optional timeout applies to that final lookup and accepts 100–5000 ms, with a default of 2500 ms. The reply reports `input_dispatch` separately from `verification.status` and includes control evidence on `verified`. A timeout, interruption or unavailable lookup can follow a dispatched click. Observe the desktop before retrying.

Input tools return `sent` when the backend acknowledges all events, `rejected_before_dispatch` when dispatch never started, or `outcome_unknown` when delivery may have happened. After `sent`, continue when the next action independently checks the intended target. Reserve extra observations for discovery, required fresh evidence, or an application outcome the task needs to check. When `fresh_observation_required` is true, an accessible click or targeted typing still checks its live target, and a fresh `keyboard_frame_id` supplies evidence for the next key. Reuse the current session ID and capabilities while sharing is stable.

On Linux, `not_activated` means the panel stopped before sending the button press or wheel event. The pointer may already have moved, as reported by `pointer_motion`. Linux keyboard and scroll replies report `key_events_confirmed` or `scroll_steps_confirmed` and flag uncertainty about the interrupted event in `input_event_outcome_unknown`. If the panel acknowledgement is lost or an older panel omits its count, the count is `null`. The adapter reports `unknown` for motion or activation when the available evidence cannot establish delivery. An unknown outcome can mean that a button already activated or that only part of a string was typed. Observe the application before retrying. If the panel stopped the session, start sharing again first.

For `drag`, the panel checks both target areas in one capture before pointer motion and again before pressing. If the only difference resembles a blinking caret away from both endpoints, the panel briefly samples again. It requires the pixels to match the observed frame exactly before proceeding. It keeps the native left button pressed during travel and verifies arrival before releasing. The reply reports the press in `input_dispatch`, held motion in `drag_motion`, arrival in `drag_end_verified`, and release in `drag_release`. A `drag_interrupted` reply can follow part of the gesture when the press and release were acknowledged. Use a fresh screenshot to check the resulting selection or position before another action.

When target verification rejects a pointer action, inspect the returned `recovery_frame` image or take one screenshot if the reply has no recovery frame. If the same target is still clear and activation did not occur, use that frame for one pointer retry. Recovery frames carry `keyboard_eligible: false`. For keyboard input, inspect the focused window for new keyboard evidence or take a standard screenshot. If a failure persists after fresh observation and correction, report the blocker.

### Graphical input checks

To verify on Ubuntu, open **Open input test window** from the panel, start a control session and ask the assistant for a screenshot. Click the counter and confirm it increments once at normal and fractional scaling. With **Natural (Fast)** selected and the cursor far from the counter, ask for a coordinate click and check for `move_and_click` and visible pointer travel. Repeat with **Natural** and check that a hover highlight still receives one button press. Click the text field, type a line, and verify it in a fresh screenshot. Try scrolling in an editor or browser. Press a physical key while an action is pending, and confirm input pauses, screenshots remain available and the focused window receives the key. Then test Ctrl+Escape and verify capture stops. Also check that cancelling the portal prompt leaves the session disconnected. Repeat takeover using both a built-in and a Bluetooth keyboard. During a control session change display scale while keeping the pixel resolution fixed and verify that the old session can no longer click. These live checks require a graphical Ubuntu session.

Also try the same frame ID twice on a dialog-opening button. Expect the second click to be rejected before dispatch. On Wayland with two monitors, share A and move focus with a physical mouse click to a scratch text field on B. Call `type_text` with a short test word and check which field received it. Verify the panel explains this scope before granting control.

## Natural-language actions

The experimental `desktop_action` tool previews one left click, literal text entry or one named key from a natural-language instruction. Each preview has `executed: false`. Use `Type "Sample text"` or `Press Enter` for keyboard previews without a screenshot or a model. Before any later keyboard input, confirm the destination described by `focus_scope`. Named control previews can use accessibility. Visual click instructions use the selected vision model to locate a target on the shared display. See [natural-language action previews](natural-actions.md) for arguments and trial results.
