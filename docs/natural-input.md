# Natural keyboard and mouse input

Linux direct input can pace pointer movement, clicks, drags, scrolls and typing so a person watching the desktop can follow the action. Pointer metadata availability, visible movement and takeover latency still need verification on Ubuntu.

## What the user and calling agent control

Before granting control, choose **Input pace** in the panel. **Immediate** is the default and adds no deliberate waits. **Natural** uses the sampled timings below. **Natural (Fast)** uses the same pointer, click and scroll timing and cuts planned typing waits by about 35% for typical text. **Slow** stretches the Natural timings by a factor of two, subject to the per-action time budget. Stop and start a new control session to change the pace.

The calling agent requests one semantic action, such as a click at a screenshot point or six downward wheel steps. `desktop_status.input_pace` reports the control grant's active setting. When the panel advertises `supports_continuous_click`, use `move_and_click` for a coordinate click at the selected pace. Rust plans delivery on the desktop without calling a model. The agent chooses whether it needs a screenshot or description. A natural-language `desktop_action` request still returns a preview and sends no input.

![Illustrated pointer trajectory with equal-time markers and a typing timeline distinguishing key holds, ordinary gaps and a sentence pause](natural-input-trace.png)

*Illustrative traces calculated from the proposed settings. The pointer dots mark equal time intervals, so wider spacing means faster motion. The gold interval before the G is extra sentence-boundary time. Neither trace is a recording of a person.*

## Keyboard

Use three clocks. **Hold** is the time from key-down to key-up. **Gap** runs from that release to the next press. **Boundary pause** adds time before the next word or sentence. In the serial text dispatcher the press-to-press interval is `hold[i] + gap[i+1] + boundary[i+1]`. There is no gap before the first press or after the final release.

Sample a tempo multiplier once per text action so the characters in a phrase share a rhythm. Then sample a hold for each character and a gap between characters. For the table below, a bounded log-normal uses the stated median of the underlying distribution, the stated standard deviation in log space, and truncation at the stated limits. Truncation avoids accumulating identical samples at the minimum or maximum. All times are milliseconds.

| Quantity | Natural starting value | Purpose |
| --- | --- | --- |
| Phrase tempo multiplier | Log-normal, median 1.0, log SD 0.10, range 0.85–1.20 | Introduces a shared faster or slower rhythm for this request. |
| Key hold | Log-normal, median 60 × tempo, log SD 0.22, range 30–100 | Keeps the press and release distinct. |
| Ordinary gap | Log-normal, median 100 × tempo, log SD 0.35, range 30–200 | Varies successive key-down intervals. |
| Word boundary | 20% chance of extra time drawn from a truncated exponential with underlying mean 60 and maximum 150 | Most word transitions carry straight on. |
| Sentence boundary or newline | 60% chance of extra time drawn from a truncated exponential with underlying mean 110 and maximum 240 | Some transitions get a more noticeable pause. |

Apply the boundary once, before the next non-separator character. Treat spaces, commas, colons and semicolons as weak boundaries and sentence-ending punctuation and newlines as strong ones. A run such as a period followed by a space qualifies only for the strongest boundary. Preserve and type the separators themselves. For `Ready. Go`, one sample released the space at 963 ms, waited an ordinary 71 ms plus an extra 112 ms, and pressed G at 1,146 ms.

**Natural (Fast)** uses the same draws and retains 45% of the part of each hold and inter-key wait above 30 ms. This preserves the minimum delay and the shared tempo and boundary probabilities.

A simple exponential for *every* interarrival would put its highest density at zero and discard the shared rhythm. Empirical free-text data found that a three-parameter log-logistic fit best across three datasets, with log-normal also fitting reasonably well. Real typists also overlap keypresses. Use bounded log-normal holds and gaps as a practical approximation for the serial input dispatcher. Physical finger assignments would require reliable knowledge of the active layout. [Timing-distribution study](https://doi.org/10.1016/j.heliyon.2021.e08413) · [Large typing study](https://userinterfaces.aalto.fi/136Mkeystrokes/)

**Text and named keys.** The app validates the entire input before dispatch, including the 256-Unicode-scalar limit and control-character rules. A newline sends Enter. A named key gets one down/up pair and its own hold, with no word pause. The configured hold limits are 100 ms for Natural, 62 ms for Natural (Fast), and 200 ms for Slow. Check for unintended repeats with the user's keyboard repeat settings during live testing. Wayland keyboard delivery follows focus and can reach another display. X11 validates that the focused window matches the latest screenshot and lies wholly on the shared display.

## Pointer movement and clicks

1. **Establish the start and end.** Use the current session, selected display and logical coordinates. A Wayland control grant keeps one cursor-metadata subscription on the selected stream. It accepts a position-only update when the same cursor ID already has a verified visible shape. The update can arrive independently of the image pixels. An origin is usable only with a matching display geometry and a monotonic timestamp no more than 100 ms old. Without an origin, move directly to the target. For standalone moves, clicks and scrolls, wait up to 750 ms for the exact target pixel with a timestamp at or after the last move. At the portal boundary the destination lies a quarter of the way inside the target pixel to account for how GNOME and KDE quantize cursor positions. On scaled GNOME monitors, Mutter consumes stream-pixel coordinates while the portal checks them against logical dimensions. When those limits cover only part of the monitor, the panel moves directly to reachable destinations and refuses other targets before sending motion. Use 100% display scale to address the entire monitor. Missing, stale, or mismatched evidence prevents activation. Confirm this behaviour on the target compositor. [ScreenCast cursor modes](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html) · [PipeWire cursor metadata](https://docs.pipewire.org/structspa__meta__cursor.html) · [Portal pointer coordinates](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html)
2. **Choose a travel time.** Measure distance `D` in logical pixels. Direct pointer tools accept a coordinate, so use `85 + 11 × sqrt(D)` ms. Apply a bounded log-normal multiplier (median 1, log SD 0.08, range 0.85–1.20) and bound Natural travel to 100–800 ms. The coefficients are calibration choices. A future action with trustworthy target bounds could use `95 + 85 × log2(1 + D/W)` ms, where `W` is twice the minimum clearance from the aim point to a target edge, floored at one logical pixel. [Pointing-time research](https://goldberg.berkeley.edu/pubs/Fitts-IEEE-T-HMS-2015.pdf)
3. **Choose a path once per gesture.** Below 32 logical pixels use a straight path. Otherwise start with a cubic Bézier whose control points lie one-third and two-thirds along the chord. Give them a shallow, usually same-side bend, with lateral offsets bounded by the smaller of 5% of distance and 20 logical pixels. For subtle jitter, draw three lateral offsets in [−1, 1], interpolate between them with a bounded smoothstep, and apply the result in the chord-normal direction. Limit amplitude to the smaller of 1.5 logical pixels and 0.3% of distance. Multiply by the envelope `16q²(1−q)²`, which brings displacement and its slope to zero at both ends. Sample these offsets once so the curve stays the same if the update rate changes. Reduce the bend or use a straight path wherever the perturbed curve would leave the granted rectangle.
4. **Move according to elapsed time.** For normalized time `u` from zero to one, use `q = 10u³ − 15u⁴ + 6u⁵` as progress along the curve. This gives a gradual start, a faster middle and a gradual stop. The curve controls geometry. The time law controls progress. Evaluate at roughly 60 updates per second where the backend can sustain it. On a late wake or slow acknowledgement, evaluate at the current time and skip obsolete intermediate points. Always deliver the exact final point. This use of smooth point-to-point motion is inspired by minimum-jerk reaching models. [Movement study](https://pubmed.ncbi.nlm.nih.gov/4020415/)
5. **Settle, press, release.** On arrival, sample a settle time (log-normal median 45, log SD 0.25, range 20–80 ms) and a button hold (median 70, log SD 0.20, range 40–110 ms). Keep the pointer stationary through the click. For a 600-unit coordinate move the central travel estimate is about 354 ms. With a 45 ms settle and 70 ms hold the click finishes at about 469 ms, before backend overhead.

During control, physical pointer movement or keyboard activity interrupts the pending action independently of streamed cursor metadata.

A long approach can trigger a hover menu or tooltip. Coordinate input verifies the referenced screenshot's selected region before movement. Ordinary `move_and_click` and `right_click` press on arrival, allowing hover feedback. The guarded `click` and `scroll` compare the region again before their first activation. If the region changes, the pointer can already be in place. Inspect a fresh screenshot there before retrying, including when a control only changed its hover appearance. A paced scroll compares the region before the first step because later steps are expected to change the pixels. Cancellation and session revocation remain active throughout travel, pauses and delivery. Changes outside the region or after the final capture can still affect the action.

## Scroll and other gestures

| Gesture | Delivery contract |
| --- | --- |
| Discrete wheel | In Immediate mode Wayland sends the requested count in one portal event. X11 sends one native button press and release per tick. At other paces, move to the requested location, then emit the exact signed count on the requested axis. One step produces one tick. For multiple steps, use the fewest bursts that hold at most six unit ticks each, distributing ticks as evenly as possible. For six ticks use gaps of 65, 45, 40, 55 and 85 ms. For three to five ticks interpolate this pattern from first gap to last. For two ticks use one 60 ms gap. Scale the gaps together by a bounded log-normal multiplier (median 1, log SD 0.10, range 0.85–1.20). Between bursts use a log-normal pause (median 125, log SD 0.22, range 90–180 ms). The last tick ends the action. Applications decide how far each tick scrolls. |
| Move | `move_pointer` uses the selected pace to travel to the requested point with the button up. |
| Secondary click | `right_click` verifies the target and presses and releases the native right button at the selected pace. |
| Drag or selection | `drag` verifies both endpoints, approaches the start and holds the native left button during travel. It verifies arrival before release. Interruption attempts to release the button and can leave a partial selection or drop. |
| Shortcut | `press_shortcut` presses the requested modifiers, taps the base key once and releases the modifiers in reverse order. Cancellation attempts to release any keys the app may have pressed. |

Check `desktop_status` for gesture capabilities and use the [MCP input tool requirements](tool-reference.md#mouse-and-keyboard-control).

A future hover action should keep the button up and make its dwell interruptible. A double-click should settle once and send exactly two down/up pairs at the same point within the desktop’s double-click interval and distance tolerance. Cap Slow timing to preserve recognition and reject before the first press if backend timing cannot meet those limits. Future drag variants can accept a button or a constrained track, account for the application drag threshold where known, and follow a prescribed path with lateral jitter disabled for sliders and similar controls.

Keep the existing wheel contract at 1–24 steps in either direction. Touchpad-style scrolling would require a separate continuous-delta contract with an explicit end of gesture. The portal already distinguishes discrete wheel and continuous axis events. [RemoteDesktop axis methods](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html)

## Rust implementation and handback

Keep the existing controller, action validation, input slot, event sink and session lease. Split planning from dispatch so a plan can be tested without a GUI or model.

| Part | Responsibility |
| --- | --- |
| Panel and controller | Store the user's pace on the grant. Resolve the approved action and capture the validated geometry, target and optional cursor observation. A preview ends before dispatch. |
| Planner in the input module | Convert the validated action into a bounded schedule. Keep keyboard holds/gaps, a parametric pointer trajectory, and exact discrete scroll steps. Use a per-action random seed supplied by the runtime and a fixed seed in tests. Sampling is complete before the first event. Neither the seed nor the plan needs to be sent through MCP. |
| Dispatcher | Use a monotonic clock, check the active lease before each non-cleanup event, and watch for revocation, the client disconnecting, and deadlines during every wait and send. Serialize portal sends. Coalesce overdue pointer waypoints only. Preserve the order and minimum durations of key, button and scroll events even under delayed acknowledgements. |
| Platform sink | Deliver events. The Wayland preflight supplies available cursor metadata for the granted stream. X11 queries the X server and sends native input through XTEST. The macOS preview uses native input from its own sharing panel. A Windows backend needs its own coordinate transforms and native event sink. |

The [input dispatcher](../src/input.rs) uses Tokio's monotonic clock. The [keyboard timing sampler](../src/input/timing.rs) and [pointer planner](../src/input/pointer.rs) can use fixed seeds in tests. The [session controller](../src/desktop.rs) checks the active grant, and the [Wayland sink](../src/wayland/control.rs) sends events to the portal.

**Budget.** The dispatcher has a 15-second dispatch budget plus planned pacing, a two-second per-event timeout and a 150-second input IPC timeout. Give the planner a 100-second maximum for deliberate waits per action, reserving headroom for delivery and cleanup. If a draw exceeds the cap, keep semantic timing thresholds and minimum holds/gaps, then scale the time above those minima proportionally to fit. Reject before dispatch if even the minimum valid plan cannot fit. Once input starts, a timeout stops the plan. This avoids speeding through the remaining characters to catch up.

**Ownership.** Consume the pointer frame at first dispatch, including when the first event is a move. The active action keeps its private geometry and grant token. Revocation, geometry changes and client disconnect take priority over pending work. Physical activity cancels pending input even during a hold or settle. Ctrl+Escape ends sharing. Attempt to release held or possibly-held synthetic inputs before closing the grant, with bounded cleanup. Preserve `rejected_before_dispatch`, `sent` and `outcome_unknown`. An acknowledgement can be lost after a key took effect. A stop detected after movement but before button-down can still leave a visible hover effect. The caller observes the result before retrying an uncertain action. A `sent` result means the backend acknowledged the events. Verifying the application outcome is a separate observation. Releasing a pressed button may itself complete a click or drop.

On X11, keyboard rhythm uses the sampled hold as a pause after the tap. The backend queues key-up before waiting for the press acknowledgement so a delayed reply or fast autorepeat cannot lengthen the intended key hold. Slow Keys and Bounce Keys are checked before preparing and dispatching keyboard input. They retain the user’s settings.

## Verification

A scratch simulation of the proposed keyboard schedule used 1,000 seeds and 256 characters (repetitions of `Sample text. `, truncated to length). The reference sampled tempo first, then the eligible boundary, gap and hold for each character. Natural duration was **39.1 / 43.0 / 47.4 seconds** at the 10th, 50th and 90th percentiles. Slow was **78.2 / 86.1 / 94.8 seconds**. A run of the current planner on the same sample text across 1,000 seeds found median waits of **43.1 seconds** for Natural and **27.8 seconds** for Natural (Fast), a 35.4% reduction. These are planned waits with zero backend overhead. A separate constructed worst-case schedule compressed to 100 seconds while retaining all 256 presses and releases.

The following cases can be checked without a display, using a recording event sink and a virtual clock.

| Area | Checks |
| --- | --- |
| Keyboard | Check exact key order, Unicode, newlines and named keys. Compare fixed seeds at both paces, exercise the 256-character limit and interrupt a hold or an inter-key gap. |
| Pointer | Check metadata freshness, coordinate scaling, portrait layouts, display edges and exact endpoints. Delay acknowledgements to verify that obsolete intermediate moves can be skipped. Stop during travel or settle and check that no button-down follows. |
| Click and scroll | Verify a single press/release pair and wheel totals for both axes and directions. Simulate a lost acknowledgement or disconnect between ticks. Check the emitted events and whether the result reports uncertain delivery. |

### Ubuntu acceptance run

1. Open the panel's input test window. Start with Immediate, request a screenshot, and use `click` on the counter. Repeat in new Natural, Natural (Fast), and Slow grants. Check `desktop_status.input_pace`, take a fresh screenshot for each pointer action, and check that each click increments the counter exactly once.
2. With Natural (Fast) selected, start the pointer far from the button on the shared display and watch the approach using `move_and_click`. Inspect the hover highlight and confirm a single activation. Repeat `click` at fractional scale and close to a display edge. Move the physical pointer to a second, unshared display and retry. Direct placement is the expected fallback when the shared stream supplies no usable origin.
3. Type a fixed short line with punctuation and a newline into the test field. Repeat with Slow, checking the exact text and watching for key repeat. Scroll in an editor with a multi-step request and check direction and visible progress. Application scroll distance per tick can vary.
4. Press a physical key during a long move, while a line is being typed, and during a multi-step scroll. Check that sharing continues, subsequent agent input stops and no agent key or button remains held. A click release or a scroll prefix may already have affected the application. Use a fresh observation before retrying an uncertain action.

Record the compositor, scale, input pace, observed pointer behaviour and delivery outcomes alongside timing measurements. Use synthetic text in the test window. The physical-key watcher discards key identities.
