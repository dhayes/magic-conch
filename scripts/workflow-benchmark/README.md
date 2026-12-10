# Desktop workflow benchmark

Each goal in `cases.json` runs in a new private Cinnamon session with a real MCP client and real applications. An Applications window contains shortcuts to the seeded documents and apps. The client gets the goal and the instruction to use the desktop UI. It has no fixture answers, references, or coordinates. Files, clipboard contents, submitted HTTP form values, X11 application classes, and window states provide independent checks.

## Run

Use an X11 Linux host with Cinnamon 6.6, the desktop build dependencies, Xvfb, xauth, D-Bus, xprop, Python 3 with PyGObject/GTK 3, Xlib, Pillow and Cairo. The workflows require Firefox, Xed, Nemo, GNOME Calculator, Xviewer, File Roller, Xreader and Drawing. A signed-in Codex CLI must be on PATH. The remote client uses its own model service; the panel's local model is off. Firefox uses loopback-only synthetic content. The agent runs with a read-only shell sandbox and the shell tool disabled.

1. Run `cargo build --locked --features desktop`.
2. Run `cargo test --locked --features desktop --bin linux-desktop-mcp --no-run` and note the unit-test executable path Cargo prints.
3. Run `scripts/workflow-benchmark/run-suite.sh /absolute/path/to/unit-test-executable /absolute/path/to/new-results`. Set `DESKTOP_MCP_TEST_BIN` if the desktop adapter is outside the standard Cargo target directory. Optional trailing case IDs select specific fixtures. The runner preserves previous outputs and refuses to overwrite a case directory.
4. Run `python3 scripts/workflow-benchmark/summarize.py /absolute/path/to/new-results` and open `report.md`.

The test opens a virtual X11 grant through the real sharing controller and socket. It uses Natural (Fast) input. The first eight cases have the packaged Cinnamon extension enabled. The last two model a desktop without the extension. Each case has a 180-second agent budget. A timeout produces a result from the actual application state. A setup failure produces a harness error and should be rerun in a separate output directory. The script runs every requested fixture even after an individual workflow fails; check the report for application outcomes.

For a second run with the desktop accessibility preference explicitly enabled before applications start, set `DESKTOP_MCP_WORKFLOW_ENABLE_ACCESSIBILITY=1` on the suite command. This uses the panel’s enable operation inside the private session bus. The normal run preserves the starting preference. Each result records which setup was requested.

## Evidence

- `mcp.jsonl` records public request arguments, start and end times, replies, payload sizes and screenshot references. Typed text is represented by length. Screenshots, labels and client messages can still contain fixture content. Run only on the isolated desktop.
- `panel.log` records timing spans from the sharing process with request IDs, wall-clock timestamps and monotonic elapsed times. The capture counter includes internal verification as well as requested screenshots. The inference counter records local model calls.
- `events.jsonl` records client tool and message events with timestamps. `result.json` records the independent application outcomes; `apps.log` and `agent.stderr` preserve diagnostics.
- `summary.json` contains per-call timing and overlapping panel stages. `report.md` compares the ten outcomes. Each result separates time inside MCP, time spent waiting for local control during those calls, and gaps between calls. Startup and exit are excluded from the gaps. A missing handoff trace is reported as unavailable. Times between requests can include model/network latency and tool-result handling.

## Reproduce the Xed Save As regression

Use a private Cinnamon X11 desktop at 1920 × 1200 with the Linux Desktop MCP panel running. Share that display with keyboard input enabled and leave the local model off. Create an empty temporary directory and run the following in it to place Xed near the left edge, where Cinnamon can draw the dialog frame partly outside the X root.

```sh
printf 'Xed save check\n' > before
xed --standalone --geometry=650x500+168+168 "$PWD/before"
```

1. With Xed focused, obtain a frame with `screenshot` and call `press_shortcut` with `modifiers: ["ctrl", "shift"]` and `key: "s"` to open Save As.
2. With the filename selected, obtain a fresh frame and call `type_text` with `text: "verified-name"`. Obtain another frame and call `press_key` with `key: "enter"`. Pass the current `session_id` and the corresponding `frame_id` on each input call. Record the three dispatch results. The name must be entered by the MCP client.
3. In the temporary directory, run `cmp before verified-name`. Success requires an actual file under the requested name and identical contents. Accepting the default filename does not satisfy this check.

For the semantic comparison, obtain keyboard evidence from `inspect_window({})` for the shortcut and the final Enter. Use the existing focused editable filename field’s `target_ref` for `type_text`. If typing returns verified focus evidence for that field, reuse its `keyboard_frame_id` for Enter. GTK may identify the field by role and focus alone. On a registered Xed provider this exercises the save workflow with zero screenshots. Use a fresh filename for the second run and verify the resulting file with `cmp`.

To inspect the placement, run `xwininfo -frame` on the dialog before typing. The reproduced case had a focused 1 × 1 GTK proxy, a dialog client starting at x = 0, and a Cinnamon frame starting at x = −10. The isolated `x11_control_on_virtual_display` regression constructs this hierarchy deterministically and checks delivered key input as well as refusal when the client or visible frame crosses a grant boundary.

## File manager accessibility

With Nemo, Cinnamon and the desktop adapter installed, run the isolated native file selection check from the repository root.

```bash
cargo build --locked --features desktop --bin linux-desktop-mcp
DESKTOP_MCP_TEST_NEMO=1 bash scripts/test-cinnamon-overview.sh
```

The check creates a file and a folder on a private display, inspects the default icon view, switches to List View with ordinary keyboard input and clicks the file by reference. It checks Nemo’s selection independently and requires zero captures and local model calls.
