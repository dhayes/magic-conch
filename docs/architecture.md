# Architecture and design review

Magic Conch is a local desktop instrument for an agent. It should answer three questions reliably. What can this session see and do? Which observation supports this action? What did the system actually dispatch or verify?

The agent decides which application to use, which result meets the user's goal, how to handle ambiguity, and whether another attempt is appropriate. The desktop owns consent, coordinate conversion, live checks, ordering, cancellation, native cleanup and the evidence in a receipt. Its results can contain untrusted application or web content. A label never grants permission.

## What changed and why

At revision `35f3c07`, tool registration, client guidance and operation selection were coupled in `main.rs`. Linux `desktop.rs` combined the sharing grant, panel protocol, capture, status, input, result encoding and an extensive inline test suite. A lot of the underlying safeguards were useful. The problem was having to reconstruct their order and authority from several places.

Three examples shaped the redesign.

- A window match could replace the preceding step's more precise field evidence. A user working in the same app can move focus between fields. Both constraints must survive when both are requested.
- A scan could spend its limited time in a large sibling collection and then use a different rule to truncate its output. Favouring one browser layout is unreliable when a provider omits landmarks or wraps a small group several levels deep.
- A correct deterministic refusal could lose benchmark credit solely because it skipped the classifier. That rewards extra inference without improving the answer.

The revision keeps the existing binary, transports, names and tool parameters. It changes the ranking of truncated results, rejects known-invalid sequences earlier, shortens guidance, makes visual metadata consistent and adds a separate trailing observation status. These changes matter to callers that depended on prose, ordering or partially executing an invalid batch.

## A request through the system

1. `main.rs` selects the mode and manages process lifetime. `tools.rs` builds the supported tool groups for that mode. A fixture exposes reads and previews. Registering a live operation makes it discoverable. Authority still comes from the live grant.
2. On Linux, `desktop/adapter.rs` handles version compatibility, model preflight and screenshot wire limits. `desktop/bridge.rs` frames the local exchange. `desktop/requests.rs` selects the delivery rules. A read can be abandoned. An input interrupted after submission needs a receipt that preserves uncertainty.
3. `desktop.rs` owns the generation, session ID, physical handoff and per-session state. A lease follows revocation. `ObservationStamp` records generation, session and input revision for work spanning an asynchronous boundary. A control change or local input can invalidate work even while the backend remains alive. Slow status probes run outside the sharing mutex.
4. `desktop/frames.rs` publishes an input screenshot only after delivery and a currency check. A description may finish after input and report supersession. A preview checks currency starting before classification. Neither creates input authority. A recovery image can authorize a new pointer operation when eligible and deliberately carries no keyboard focus.
5. `desktop/execution.rs` takes a bounded snapshot of input evidence under the state lock. Planning borrows the action. Cancellable preparation precedes native dispatch. `input.rs` checks each relevant event, handles timing and release, and records partial progress. At activation, recheck the selected target and any expected absence so a hover effect cannot count as a click result. The receipt separates movement, activation, event counts and optional postconditions.
6. `desktop/workflow/steps.rs` validates the whole request and chooses guards. `workflow.rs` records progress and stops on an unmet condition. `workflow/observation.rs` performs an optional trailing read. The history stores step receipts and pending work. Replay omits fresh frames and current evidence. A process restart ends this replay scope.

The macOS path uses the same distinction between read evidence and input receipts. `macos/input.rs` owns one admission check for the five gestures, typed pointer phases and partial counts. The Swift panel remains responsible for permissions, Accessibility identities and Quartz delivery. Linux and macOS do not share an abstract desktop object.

## Choosing evidence

| Need | Source and boundary |
| --- | --- |
| Identify a named control or verify a state | Inspect a scoped accessible tree or use an exact control lookup. Preserve ancestry, disabled state and incomplete coverage. Re-resolve a reference before dispatch. |
| Locate a label without a reliable accessible name | Run a bounded OCR query on a region or eligible unnamed candidates. Keep each engine's bounds and source. Editable controls are excluded from candidate-label scanning. A user-requested pixel search can still see sensitive text. |
| Judge an icon, canvas, overlap or visual appearance | Use a screenshot. A model description or approximate location can inform the decision. A current input frame remains necessary for coordinate input. |
| Carry out an already known sequence | Use explicit steps, expected focus, state transitions and bounded waits. End the batch at the first decision that requires interpretation. |
| Determine whether the task succeeded | Inspect a relevant postcondition. A sent event, an unchanged screenshot or an unrelated visible change cannot establish the application's intent. |

### Bounded discovery

`desktop/accessibility/inspection.rs` uses a single bounded queue. Sibling branches take turns. Each branch divides its turns among its own children, so a single-child wrapper has no effect. This matters even with two long lists. Giving every item in a list the same cost based on its width let a 48-item list take the entire response ahead of a 49-item list. The two lists now interleave. The queue keeps the earliest turns and breaks ties in provider order. The same priority follows a verified candidate into result selection.

Known routes to focus or document content can advance a branch. Entering a visible document requests its extents to start lazy geometry loading. Each control still needs its own bounds and hit checks. Selection favours focus and actionable controls, includes required ancestors together, and restores traversal order for the response. The 48-entry budget and incomplete-coverage diagnostics remain.

Scheduling cannot infer relevance. A broad table may be the important content. A known group or query is better evidence than a global ranking. Virtualized rows can be absent from the native tree. No ordering can manufacture reliable identities for those rows.

### Local perception

`desktop/perception/ocr.rs` validates regions, crops and translates hits for both literal search and control suggestions. One bounded PP-OCR request can load weights once for several independent crops. Per-crop Tesseract fallback remains useful when model weights are absent or a crop has no hit. The worker is disposable, keeping cancellation and memory lifetime simple. Persistent workers would need isolation, version changes and explicit cleanup.

Native names, OCR hits and an optional Laya opinion remain separate. The optional language filter is conservative and language-dependent. It can abstain incorrectly. The application never dispatches by model rank. Candidate IDs have meaning inside one response only.

## Alternatives considered

| Option | Benefit | Cost and decision |
| --- | --- | --- |
| Expose only screenshots and low-level events | Very small implementation and broad application support | Every client would have to reproduce coordinate checks, ambiguity handling and focus races. Retain native reference and state operations. |
| Let a built-in planner choose the next tool and retry automatically | Fewer round trips on familiar tasks | Requires inferring success from open-ended UI changes. A second click can reverse a toggle or repeat a submission. Retain bounded, caller-selected waits, checks and guarded batches instead. |
| Give every platform one comprehensive backend trait | A common mock and one nominal API | AT-SPI references, portal input and macOS focus have different authorities and lifetimes. A large trait would need many unsupported methods. Share result conventions and small pure algorithms. Keep the differences explicit. |
| Replace the panel protocol and version every operation now | One typed wire model with fewer compatibility branches | Forces coordinated upgrades of installed panels and clients. Keep translation at the boundary. Remove legacy paths only with a documented minimum supported panel and migration tests. |
| Introduce a permanent inference service | Amortizes repeated model initialization | Additional residency and cancellation costs. Batch crops within one request first. Measure real workloads before extending worker lifetime. |

## Acceptance and remaining work

The compatibility contract is observable through `tools/list`, real fixture calls, scripted panel exchanges and native integration tests. Tests vary sibling widths, depth and order, exercise unavailable providers, track invalidated frames, and distinguish refusal from an uninvoked model. Real application fixtures remain useful for native behavior. Their labels, menus and action trajectories should stay out of the general decision policy.

1. **Qualification before unattended use.** Exercise the same event sequence with a local takeover, client disappearance, permission change and a lost reply. Correlate the receipt with actual application state. Test multi-monitor scale and focus transitions on hardware. Existing tests alone cannot qualify unattended use.
2. **Reduce the remaining dispatch complexity.** The Linux action coordinator still connects several cancellable native operations. Separate more code only where it establishes an independently testable condition. Keep one owner for native dispatch, release and post-dispatch uncertainty.
3. **Broaden provider evidence.** Add held-out virtualized tables, sparse accessibility trees, custom canvases, right-to-left layouts and multiple identical labels in different windows. Report both false activation and abstention. Track missing observations separately from incorrect dispatch.
4. **Consolidate wire types incrementally.** Capability flags, status fields and recovery compatibility still use JSON in several places. Introduce a typed boundary when changing the next protocol message and test it against the oldest supported panel. Avoid a second parallel state model.

See the [tool reference](tool-reference.md) for the client contract and [development guide](development.md) for builds and qualification.
