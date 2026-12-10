# macOS development preview

The preview shares one display at a time with a local Claude Code or Codex session. It exposes `desktop_status`, `inspect_window`, `screenshot`, `describe_screen`, and opt-in `press_key`, `type_text`, `move_pointer`, `click`, and `scroll`. Start and stop sharing from the macOS panel. Each MCP client process has its own panel and sharing session. One panel at a time can hold the account’s keyboard and pointer control grant. Other panels can continue sharing view-only. The control lease uses a private, persistent lock file under `~/Library/Application Support/org.desktopmcp`. Closing the grant or exiting the process releases the lock. Leave the file in place while panels are running.

## Build and install

Use an Intel or Apple Silicon Mac running macOS 14 or later, Xcode or the Command Line Tools with a macOS 14 or later SDK, and a current stable Rust toolchain. Run the build from the repository root. It creates an ad hoc–signed `Desktop-MCP-Share.app` containing the panel and the MCP server. With `--package`, the build verifies and bundles the pinned Ollama runtime, then creates a ZIP and checks the executables and app signature after extraction. GitHub Actions runs the same packaging command for Intel and Apple Silicon.

Close any MCP client sessions using the preview before installing or upgrading. Run the installer from the repository root with the architecture-matching ZIP from the build or from GitHub Actions. The installer verifies the complete app and publishes it atomically at `~/Applications/Desktop-MCP-Share.app`.

```sh
bash scripts/build-macos.sh --package
bash scripts/install-macos.sh "target/macos-dev/Desktop-MCP-macOS-$(uname -m).zip"
```

An upgrade keeps the previous app at `~/Applications/.desktop-mcp-previous/Desktop-MCP-Share.app`. To roll back, close the client sessions and run the same installer with `--rollback`. It verifies the backup before switching bundles at the registered path.

```sh
bash scripts/install-macos.sh --rollback
```

These are development packages. Public distribution requires Developer ID signing and notarization. [Apple’s distribution guide](https://developer.apple.com/documentation/xcode/packaging-mac-software-for-distribution)

## Register the client

Use the server inside the installed app. Its `--macos-mcp` flag finds the panel in the same bundle. To use the build directly, set the path to the app under `target/macos-dev`. Existing registrations can still pass an explicit panel path.

```sh
desktop_mcp_bin="$HOME/Applications/Desktop-MCP-Share.app/Contents/MacOS/linux-desktop-mcp"
claude mcp add --transport stdio --scope local macos-desktop -- "$desktop_mcp_bin" --macos-mcp
codex mcp add macos-desktop -- "$desktop_mcp_bin" --macos-mcp
```

Run the Claude command from the project where you intend to use it. Open a new interactive client session and ask it to call `desktop_status` on `macos-desktop`. The server launches the panel on the first tool call. Check the client timeout settings if you plan to run descriptions on a slower machine. See the [client configuration guide](local-clients.md) for details.

Select a display using the arrangement map or the display menu, then click **Start Sharing**. The map shows display positions and proportions without capturing screen contents. If macOS asks for recording permission, open **System Settings → Privacy & Security → Screen & System Audio Recording** and allow the app named in the prompt. Also allow **Input Monitoring** for keyboard takeover. Sharing is refused until the keyboard watcher is available. The MCP client starts the panel executable directly, so macOS may attribute either request to the client or its terminal. Check which app appears in System Settings and record that name when testing. Relaunch the client if macOS requests a restart of the app. A rebuilt development bundle can require a renewed permission grant. [Apple’s screen recording settings guide](https://support.apple.com/guide/mac-help/control-access-screen-system-audio-recording-mchld6aa7d23/mac)

Press **Ctrl+Escape** in any app or click **Stop Sharing** to end the session. Ordinary typing and pointer activity leave the display shared. `desktop_status` reports `keyboard_idle: true` after five seconds without keyboard activity and after all keys pressed during the session are released. It reports `input_idle: true` once the keyboard and pointer are both idle. Pointer movement, clicks, drags and scrolling reset the timer, and held buttons keep the pointer active until released. The panel omits `input_idle` if the pointer listener is unavailable.

The watcher reads HID keyboard reports without taking exclusive ownership. It keeps currently held keys and the time of the last change in memory and reports only whether the keyboard is idle. Virtual HID keyboards count as keyboard activity. The watcher covers standard keyboard and keypad keys and modifiers. Keyboard connection changes, monitoring errors, and loss of Input Monitoring permission revoke the session. Readiness is checked before every observation and every 250 ms while sharing. Sleep, an inactive login or screen lock ends either sharing mode. A fresh local Start Sharing action creates a new session ID. The Rust adapter rejects an in-flight description if that grant ended or changed.

A passive Core Graphics listener observes pointer events in the login session without collecting coordinates. It counts hardware events and events posted by other apps as activity. The panel identifies its own cursor movement using the event source process ID and a per-process marker. [Apple’s event tap documentation](https://developer.apple.com/documentation/coregraphics/cgeventtaplocation/cgsessioneventtap)

## Screenshot and describe

Use `screenshot` to send the selected display’s full-resolution PNG and frame metadata through MCP to the client. This is the default on Macs without GPU acceleration for Ollama, including Intel Macs. The sharing panel remembers the **Use local model for screen descriptions** checkbox across launches. When it is off, `desktop_status` reports `local_descriptions_enabled: false` and `describe_screen` directs the client to `screenshot`.

With the checkbox on, `describe_screen` sends a preview up to 960 pixels on its longest side to Ollama on loopback and returns the model’s written observation. Click **Set Up Local Descriptions** to download the selected model. The panel starts its own Ollama service with cloud inference and request-body logging disabled. The packaged app includes Ollama, shows download progress, and lets you cancel and retry. Each panel can read installed models from `~/Library/Application Support/org.desktopmcp/models`. One temporary worker at a time writes downloads there. Another panel waiting for the same model rechecks the inventory after the download completes. Panels continue using their current working model during setup.

A full `screenshot` reports `pointer_eligible` and `keyboard_eligible` for that frame. Keyboard eligibility requires matching Accessibility evidence around capture. A missing or slow Accessibility response can leave the frame eligible for pointer input. Each complete focus lookup has a 250 ms budget. The existing `input_eligible` field indicates that the frame can be used for at least one operation. Calling `describe_screen` leaves that screenshot available for input for the rest of its usual validity period.

The panel displays the processor, RAM, detected graphics, and GPU acceleration availability for local models. **Recommended for this machine** selects Qwen3-VL 4B (3.3 GB download) on Intel Macs with at least 32 GiB of RAM. On Apple Silicon it selects 4B from 16 GiB and 8B (6.2 GB) from 32 GiB. Macs below those thresholds use 2B (1.9 GB). The model menu displays download sizes. A candidate becomes active and is saved after a pixel-free load check succeeds. If setup fails, descriptions keep using the previous working model. [Ollama for macOS](https://docs.ollama.com/macos) · [Qwen3-VL model sizes](https://ollama.com/library/qwen3-vl/tags)

To add another model to the menu, set `DESKTOP_MCP_OLLAMA_MODEL` in the MCP client's environment to a local Ollama vision model that supports structured output. An invalid default leaves the built-in choices available. Start a new client session to pick up an environment change. The Rust adapter uses the loaded panel selection and its private port, with a 120-second request timeout. A build created without `--package` can use an existing Ollama executable. Models in the default Ollama store or an external `OLLAMA_MODELS` directory need separate setup in the app-managed store. To reuse a local-only model, close all panels and stop writers to the source store before copying its complete manifests and referenced blobs into the app-managed store. Keep that store private to this app while it is running.

Set Up Local Descriptions starts a private Ollama service for that panel. The adapter checks that the exact connected loopback socket belongs to the expected process and account before submitting screen pixels. The sharing panel leaves other Ollama services running. A lifetime pipe and a dedicated process group stop its private service and the workers in that group if the panel closes or crashes. Existing installations can also use the [manual Ollama setup](tool-reference.md#manual-ollama-for-fixtures-and-capture-diagnostics).

## Optional keyboard and pointer input

Sharing defaults to view-only. Select **Allow keyboard and pointer input** before starting and grant Accessibility permission when macOS prompts. This selection applies to a single session. Choose the **Input pace** before starting. **Immediate** sends text and moves the cursor without added delay. **Natural** varies typing delays at word and sentence boundaries and eases the cursor toward its target. **Natural (Fast)** uses the same pointer timing and reduces the sampled delay between characters by 35%. **Slow** doubles the Natural timings.

Keyboard input requires the focused Accessibility window and focused control to lie entirely within the shared display. Move a window that straddles displays fully onto the selected display before typing. Focus the target and leave the keyboard and pointer alone for five seconds. When `desktop_status` reports `control_enabled: true`, take a screenshot and check `keyboard_eligible` before passing its session and frame IDs to `press_key` or `type_text`. An input-eligible screenshot authorizes one action for up to 30 seconds. A display that exceeds the full-resolution capture or transport limit can still be described using a bounded native preview. Before posting a key or character, the panel checks that the focused window and control still match the identities it read through macOS Accessibility during the screenshot. Keyboard input requires the app to expose both identities. After partial typing or scrolling the tool reports confirmed counts, whether the current dispatch is uncertain, and whether to observe before retrying. Check the result with a new screenshot before retrying.

Use `move_pointer` or `click` with the latest valid screenshot’s session and frame IDs and its zero-based `x` and `y` pixel coordinates. Pointer input is available while the sharing panel has focus. Use it to focus the app you want to control, then take a standard screenshot before typing. The cursor moves on the shared display. A cursor on another display moves directly to the target. Local activity interrupts in-progress movement. The click tool uses the panel's selected pace and rechecks an area up to 321 × 241 pixels around the target after moving the cursor. Pass a `verification_region` to include additional identifying labels. [Apple’s display coordinate documentation](https://developer.apple.com/documentation/coregraphics/cgdisplaybounds(_:))

If the target pixels change, the response reports the pointer movement and that activation was withheld. Inspect the returned `recovery_frame` PNG, or take one screenshot if the reply contains no image. A recovery frame authorizes one pointer action for up to 30 seconds from capture. Confirm the intended target before retrying.

Use `scroll` with the same coordinates and verification options, an `axis` of `vertical` or `horizontal`, and `steps` from −24 to 24 excluding zero. Positive steps scroll down or right. Natural and Slow post one step at a time, and local input cancels the remaining steps. Check a fresh screenshot before retrying after an interruption. [Apple’s Quartz scroll event documentation](https://developer.apple.com/documentation/coregraphics/cgeventcreatescrollwheelevent)

Cancelling an MCP input call stops queued steps. A step already posted to Quartz may still take effect. Take a fresh screenshot before retrying cancelled input.

## Inspect a window during view-only sharing

`inspect_window({})` reads named controls and states with native Accessibility (AX). Control names and states can reach the client during view-only sharing. The panel checks the existing Accessibility trust setting without prompting. `desktop_status.window_inspection_trusted` reports that permission. Input Monitoring and Screen Recording are still required to start sharing. Clicks and keyboard input require the panel’s separate input grant and screenshot evidence.

Focus the target app on the selected display. Use `{"query":"share"}` to search names or `{"within_ref":"<returned ref>"}` to narrow a group. References last up to 30 seconds. The panel compares the focused AX window against onscreen Quartz window geometry and checks candidate controls with AX hit testing. An overlapping window, unverifiable relationship, or slow provider can yield partial coverage or an unavailable response. Use a screenshot for visual content. AX inspection works with local descriptions off.

Live AX qualification is pending on an interactive macOS session with TCC permissions. Build with `bash scripts/build-macos.sh`, run `bash scripts/test-macos.sh`, and run `python3 macos/tests/packaged_panel.py target/macos-dev/Desktop-MCP-Share.app` for pre-grant checks. For the live exercise:

1. Set local descriptions off and share a display view-only. With AX permission denied, inspect the focused app and verify a single visual fallback instruction, zero returned nodes, and no permission prompt.
2. With the panel trusted in System Settings, run `target/macos-tests/inspection-form` and focus its window on the shared display. Inspect the window and refresh “Share updates” by reference. Cycle the checkbox through off, on, and mixed and repeat the inspection after each change. Focus “Contact email” and verify the focus state. Verify every response omits the fixture’s three `PRIVATE-` markers. Open `fixtures/semantic-form.html` in Safari or Firefox and inspect its labeled form controls.
3. Move the form to a second display, obscure a control with another window, change the focused window, and stop sharing during inspection in separate runs. Verify scoped results and that stale references cannot read the previous window. Withdraw AX permission and verify the next read includes no labels.
4. Stop the fixture provider temporarily during an inspection and verify the request returns unavailable within the panel's bounded lookup budget. Restore the provider and repeat the query.

## Verify on a Mac

1. In a new client session, call `desktop_status`. The panel should appear and the tool should report `disconnected`. Call `screenshot` and verify it returns an error.
2. Deny Screen Recording once and verify that starting sharing fails. Grant permission, relaunch if needed, and select a display. Open a sample document on that display. Verify that `desktop_status` reports an active session and `screenshot` returns the sample document and the expected pixel size.
3. With an external display connected, arrange it above or to the left of the built-in display in System Settings. Verify the map matches the arrangement and selection stays in sync between the map and menu. Put a different document on each display and share each display separately. Verify both selectors are disabled while sharing and the screenshot only contains the selected display. Disconnect the shared external display and check that capture stops and the picker refreshes.
4. Test **Stop Sharing** and close the panel in separate runs. Verify that subsequent observations return an error. Start again and verify that the sharing session ID changes. Revoke Screen Recording while sharing and check that no further screenshot returns.
5. Verify the local model checkbox defaults to off on Intel and on when Apple Silicon has a Metal device. With the checkbox off, call `desktop_status` and `screenshot`, then verify that `describe_screen` directs the client to `screenshot`. Enable the checkbox and run **Set Up Local Descriptions** with the selected model absent. Verify progress, cancellation, and retry. When the model is ready, call `describe_screen` and verify text describes the selected display. Change models and verify that the next description uses the new choice. Turn off local descriptions and verify that the panel stops the Ollama process it started. Repeat against an existing Ollama service and verify that it stays running. Relaunch to verify that the checkbox setting persists.
6. With no external Ollama service running, set up local descriptions from two clients. Verify both can describe the screen. Terminate one client and verify its panel and Ollama process exit while the other client can still describe the screen.
7. Deny Input Monitoring and verify that sharing cannot start. Grant it, relaunch if requested, and share again. Focus a scratch editor and hold a letter. Confirm the editor receives input, capture stays active, and `desktop_status` reports `keyboard_idle: false` while the key is held and for five seconds after release. After five seconds, check that it returns `true`. Press Ctrl+Escape and verify capture stops. Repeat with each Ctrl key and a Bluetooth keyboard. Try the shortcut during a pending description and verify that the old grant's result is discarded.
8. Connect or remove a keyboard while sharing, and revoke Input Monitoring in a separate run. Verify observations are rejected and a new local grant is required. In a controlled test app, post a Quartz synthetic key event while sharing and confirm it leaves `keyboard_idle` unchanged. Input from a virtual HID device counts toward keyboard activity.
9. While sharing and with `input_idle: true`, move the trackpad, scroll, and hold a mouse button in separate runs. `keyboard_idle` should stay true while `input_idle` changes to false. Hold the button for more than five seconds. Verify `input_idle` stays false until five seconds after release and that screenshots remain available throughout.
10. In a scratch editor, verify `press_key` fails during view-only sharing. Enable keyboard input, focus the editor, wait for idle, and take a screenshot. Call `press_key` with its IDs and verify that Enter inserts a newline. Retry with the same frame and verify rejection. Take another screenshot, use the trackpad, then wait for idle and verify the earlier frame is rejected. Repeat after changing the focused app and after revoking Accessibility permission.
11. Verify `type_text` in the scratch editor using a sentence with accented text, emoji, and a line break. Repeat with each pace. Move the trackpad while Slow typing is underway and check that the tool stops before posting further characters. In a scratch app with two text fields, have the app move focus to the second field after the first character. Check that the tool reports one posted character and the second field stays empty.
12. Request a cursor movement to a point in the screenshot at each pace. Confirm the cursor visibly reaches the target and requests beyond the image edges fail. Move the trackpad during Slow movement and verify the cursor stays under your control. Repeat with the cursor starting on a second display.
13. Click a control in a scratch app. Verify the correct control receives a single left click, even when the scratch app was in the background. Change the control after a screenshot and verify the next click is rejected. During a Slow click, move the trackpad and verify the button press is never posted.
14. Scroll a scratch document vertically and horizontally with positive and negative steps. Confirm each action scrolls the intended view. Interrupt a Slow scroll with the trackpad and verify that the remaining steps stop.

## Development checks

Run `cargo test --locked --features macos`, `bash scripts/test-macos.sh`, and `bash scripts/build-macos.sh --package`. The native policy checks cover the stop shortcut, held keys across keyboards, pointer movement and held buttons, the five-second timer, stale input across grants, keyboard errors, and keyboard replacement. They need no monitoring permission and do not generate input.

On Intel macOS 14.7.7, Codex connected to the view-only preview and received a 2880 × 1800 live display screenshot on 2026-11-23. Use the graphical checks above to verify permission prompts and external-display handling on the target Mac.

To uninstall, remove the registration with `claude mcp remove macos-desktop --scope local` in the project where you added it, or `codex mcp remove macos-desktop`. Then move `Desktop-MCP-Share.app` to the Trash. The backup under `~/Applications/.desktop-mcp-previous` can also be moved to the Trash.
