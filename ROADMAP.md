# Linux Desktop MCP · Project roadmap

**Preview objective.** A developer using Claude Code or Codex on Ubuntu 24.04 amd64 in an Xorg login can show the client one selected display, inspect a native app, and end access from the panel. The first exercise uses a scratch window in view-only mode. Optional input requires another local grant. [Quick start](README.md#quick-start) · [Acceptance checklist](docs/acceptance.md)

## Product priorities and decisions

| Priority and problem | Decision and alternative considered | Cost, dependencies and risk | Acceptance |
| --- | --- | --- | --- |
| **First session.** A source user can register the wrong binary, and a client can filter out the private socket location. | Generate the command from the running panel, on demand, for one chosen client, including its private runtime location. Automatic modification of client configuration would add persistent writes and client-version dependencies. | Small Linux UI change. Paths need shell quoting and an executable identity check after package replacement. The user controls the clipboard and client setup. | From an installed package and a source path with spaces, register one client. While idle it sees the panel. Under a view-only grant it reads the counter without changing it. After Stop it receives no image. |
| **Recovery.** The same disconnected status covered a status-only adapter, an absent panel and an idle panel. | Add a reason and a next step to the existing status response. Keep local consent; a reachable panel can legitimately remain idle. | Small adapter change. Preserve status and capture fields and keep unsafe permissions an error. Reclaim stale socket files while preserving unrelated filesystem entries. | Distinguish the three states and a refused connection. No failed connection or ended grant supplies an image. |
| **Model-free trial.** An invalid optional model setting could abort the fixture before the first screenshot. | Initialise fixture inference on first model-dependent call. Direct screenshots and deterministic keyboard previews use their existing paths. | Small change. Reuse the model client within the stdio process. Configuration changes take effect after restart. | In one connection, receive a specific model error, retrieve the original fixture PNG, and obtain an unexecuted keyboard preview. |
| **Release gate.** Physical grant, handoff and revocation behaviour depends on the desktop login. | Qualify a real Ubuntu GNOME Xorg session and both supported clients before expanding the preview target. | Requires a local graphical login. Use a test account and synthetic content. Never attach a real user's screen to a report. | Record the source or package revision, client version, selected display, expected image and denied post-stop read. Repeat takeover with input enabled. |
| **Interaction quality.** Native apps expose uneven accessibility trees; pixels and vision carry cost and uncertainty. | Keep window-scoped roles, names and references first for identifiable controls. Use screenshots for appearance and insufficient evidence. Keep model descriptions and action previews optional. | AT-SPI coverage varies. Screenshot recipients see the selected display. Model-only retries add latency and can repeat a wrong answer. | On an unfamiliar native app and a browser, record verified outcomes, stale-target rejections, captures, inference calls and client gaps. Compare against direct accessibility and screenshot paths. |
| **Platform expansion.** Wayland, macOS and remote clients introduce different consent and transport contracts. | Retain separate experimental qualification. Defer a hosted bridge and Windows implementation until the first local workflow is repeatable. | High support cost. A hosted bridge also changes the trust boundary and needs an owner decision. | Qualify each platform on its own native environment with its own grant, physical stop, reinstall and recovery evidence. |

The most certain improvements above address source paths, disconnected states and optional model failures that can be reproduced without inference. The cost of completing the real desktop workflow and the value of more model tuning remain uncertain. Previous measurements on a small focused-question set reached 9/12 exact answers with Qwen3.5 0.8B at a 960 px edge and 5/12 at 480 px. Changing defaults requires broader task-level evidence. [Recorded vision pilots](docs/vision-latency.md)

[Local perception experiments](docs/local-perception.md) compare native accessibility, typed decision models and OCR for recurring desktop tasks.


The [interaction speed experiments](docs/interaction-speed.md) define how to measure shorter supervised tasks against a correct outcome.

## How a supervised session works

1. Open the panel, register a local client and choose the display. Start in view-only mode. A connected client can receive a screenshot of that display even when local descriptions are off.
2. On supported X11 apps, inspect accessible names, roles and states for a known task. Use pixels for appearance or ambiguous controls. The optional local model can answer visual questions or propose a target.
3. For input, enable a fresh local control grant. Direct input tools validate session and target evidence. `desktop_action` returns a proposed action with `executed: false`; executing input is a separate operation. [Natural action contract](docs/natural-actions.md)
4. Local input pauses assistant control. **Stop sharing** revokes future reads and input. Dismissing a tray popup leaves the grant active. Previously delivered content remains with the client. [Privacy and stop controls](docs/security-privacy.md)

## Architecture and libraries

| Part | Implementation | Responsibility |
|---|---|---|
| MCP adapter | Rust, `rmcp`, Tokio and Serde | Stdio for local clients. Hosted transport is deferred pending a separate trust and consent design. Keep stdout exclusively for MCP. |
| Linux session owner | GTK4 panel and user-private Unix socket | Run the same executable in app or MCP mode. Keep grants and local controls in the panel. |
| Linux capture | Wayland ScreenCast portal with `ashpd` and `pipewire`, or X11 capture through GDK | Share one monitor and keep source dimensions, scale and frame identity alongside the image. |
| Local perception | App-managed Ollama and typed Serde responses. Live inference uses a process-verified loopback connection. Fixture and diagnostic modes use `reqwest`. | Download the chosen model on demand, cache it across launches and run live inference in local-only mode. |
| Linux input | Wayland Remote Desktop portal `Notify*` methods, or X11 XTEST and XKB through `x11rb-async` | Discover available devices and verify the selected display’s coordinate mapping. |
| Linux input takeover | Wayland physical-device helper and X11 XInput event monitoring | Pause assistant input on local activity and revoke the grant on the stop shortcut where supported. |
| Accessibility | X11 AT-SPI through `zbus` | Read names, roles, state and bounds when they can be restricted to the shared context. |

The connector between an assistant and this app is separate from the GitHub connector used to develop the repository. Use of the finished app requires the machine running the desktop app to be available. A cloud client also needs an authorised route back to it.

The stages below preserve development history and longer-term proposals. Use the priorities above for the next preview.

## Stage 1 · Rust MCP foundation — complete

**Deliverable.** A Rust server launched as a child process over stdio. `desktop_status` takes no arguments and returns `{"status":"disconnected","capture_available":false}` as structured data and a text fallback.

**Acceptance.** The integration test negotiates MCP version 2025-11-25, lists exactly one tool, invokes it and checks clean exit when stdin closes. Formatting, Clippy and the test passed. The clients used so far are test clients.

## Stage 2 · Return one fixture screenshot — complete

**Environment.** Browser-based development workspace. No display or model download.

**Deliverable.** Add a small synthetic PNG showing a recognisable test window with known dimensions and a visible label. Introduce an explicit fixture mode, for example `--fixture`. In that mode, expose a `screenshot` tool returning an MCP image content block with `image/png`. Report the source as a fixture and keep the live desktop disconnected. The normal launch path keeps its Stage 1 behaviour.

**Acceptance.** A subprocess test starts both modes. The default still lists only `desktop_status`. In fixture mode, it lists and calls `screenshot`, decodes the response, and verifies its dimensions and pixels against the checked-in image. No files, desktop permissions or model services are needed from the user. This stage stops after one image round trip.

## Stage 3 · Describe a screenshot with a local model — complete

**Environment.** Headless. A real quality and speed check needs a machine that can run Ollama and the selected model. Automated tests can use a local test server.

**Deliverable.** Add `describe_screen` for a fixture. Send the image to Ollama’s loopback vision API on demand. Start with a small schema containing `frame_id`, `summary`, visible text, visible controls and uncertainties. Generate the frame ID in Rust. Validate model output, distinguish an unavailable model from an invalid response, and return the description as structured MCP content.

**Acceptance.** A deterministic test checks the image payload, response parsing, timeout, and malformed output. Separate real-model trials use several labelled images, including a disabled control and a partially obscured dialog. Record correct labels, omissions, invented controls and elapsed time. The MCP response contains no image bytes; if inference fails, the client gets a clear error. No live capture or input is needed.

## Stage 4 · Capture a real Wayland frame — implemented, desktop verification pending

**Environment.** The first milestone requiring a graphical Linux login. Use the user’s actual desktop or an explicitly identified equivalent for provisional testing.

**Deliverable.** Select one monitor through the ScreenCast portal, open the granted PipeWire connection, negotiate a supported frame format, and capture a frame in memory. Include pixel dimensions, logical dimensions where available, source identity and a session-scoped frame ID. Reuse the Stage 3 description path with this live frame. Run this as a local diagnostic before connecting an assistant to the screen.

**Acceptance.** Verify the selected monitor and readable orientation and colours against a known window. Test permission denial, cancellation, a lost stream and restart. A failed capture may not return an older frame as a fresh observation. Record compositor and display scaling with the result.

## Stage 5 · Give the user a desktop session control panel — implemented, desktop verification pending

**Environment.** Graphical Linux for system prompts and revocation. Session-state tests also run headlessly.

**Deliverable.** A small GTK4 panel with Start sharing, Stop sharing, selected source and current access mode. The GUI owns the session and MCP clients connect over a user-private Unix socket. During a granted session both observation tools are available and the assistant chooses independently for each call. When the app is closed, `desktop_status` reports disconnected. Show in the panel that a screenshot can go to the client on request.

**Local model setup.** Put setup in the control panel. On first use, show the model size and download progress. Start the app-owned Ollama process on loopback in local-only mode and use its pull API to fetch the model into the app's data directory. Report cancellation or failure in the panel and allow a retry. Reuse the cached model on later launches and shut down the process on app exit. While local descriptions are being set up, an active sharing session can still supply screenshots when the client requests them.

**Local takeover and stop.** Wayland sharing needs access to physical keyboards to recognise Ctrl+Escape. Wayland control also monitors physical pointing and touch devices. X11 control uses XInput to recognise local activity and the stop shortcut. Required monitoring must be available to start the grant and remain available throughout it. On X11, view-only sharing can still start when input monitoring is unavailable.

The Wayland helper opens the active seat’s physical devices read-only and observes without grabbing them. It reports aggregate activity and stop signals, and keeps raw key identities out of the panel and logs. Scope any deployed device permissions to the active seat and the devices needed for the grant. The development build does not install a Wayland keyboard permission policy.

**Acceptance.** Test denial, approval, stop, close and restart. Verify that the client can call `screenshot` first or use only `describe_screen`. With the GTK window unfocused and a control action pending, press a physical key and verify that the focused app receives it as usual and the panel pauses assistant input. Press Ctrl+Escape while an observation is pending and verify that the session disconnects, the pending result is discarded and a fresh local grant is needed. Simulate failure of required input monitoring in headless tests and check the same revocation behaviour. Test first-time download, failure and retry, second launch with a cached model, and cleanup of the app-owned background process.

## Stage 6 · Add controlled pointer and keyboard input — implemented, desktop verification pending

**Environment.** A graphical X11 login or a Wayland Remote Desktop portal backend that supports the relevant input devices.

**Deliverable.** Add input in three independently testable increments. First add one left click on a dedicated test target. Then add scroll, text entry and a documented set of keys. Finally test the observe–act–observe loop. Request control through the local UI and through the portal where required. If an existing view-only session cannot gain input in place, close it and obtain a new grant. Accept clicks in the captured image coordinate system with its frame ID. Validate scale, bounds, session generation and frame age. Keyboard input follows focus, so test focus changes and document the control scope shown by the desktop environment.

**Acceptance.** Clicking a counter increments it once at 100% scale and at a supported fractional scale. A client can focus a text editor, type a known line, scroll and verify the result. Denied input, out-of-bounds coordinates, invalidated geometry and expired frame IDs produce useful errors. Verify that assistant-injected keystrokes keep the session active. A physical key, including a modifier, must interrupt queued input. Check that held synthetic keys and buttons are released, subsequent assistant input is rejected during takeover and the user can type normally. Test a built-in and a Bluetooth keyboard together, a client disconnect during typing, a scale change with the same pixel resolution, and a delayed command from an earlier grant. A fresh frame ID reduces stale-target risk but cannot guarantee a window has stayed in place.

## Stage 7 · Verify the local assistant workflow — headless client checks passed

**Progress.** Claude Code and Codex both retrieved the fixture PNG and a text-only local description, and both rejected observations and input with the desktop panel unavailable. The [client guide](docs/local-clients.md) records versions, test methods, registration commands and the remaining graphical Ubuntu exercise.

**Environment.** Linux desktop with Claude Code and OpenAI Codex available and authenticated. Tool discovery against a fixture can be tried earlier.

**Deliverable.** Configure both clients to launch the stdio adapter. Document one-time registration of the MCP client, the in-app model setup, the permission flow and a short reproducible exercise.

**Acceptance.** Run the same editor task in both clients. Have each client choose the observation tool it needs, enter a line after local control is enabled and verify the result. Check one text-only run and one run needing visual detail. Repeat with a physical keypress mid-task and verify that assistant input pauses and resuming requires fresh observation. Use Ctrl+Escape to check that both clients lose access when the grant ends. Record client versions and differences in MCP image and structured-content handling.

## Stage 7a · Choose a display visually inside the app — implemented, desktop verification pending

**Deliverable.** Before sharing starts, show all connected displays as clickable tiles arranged to match the desktop layout, including portrait orientation. Label each tile with its display name and resolution. Use a local thumbnail where permission allows, and a labelled monitor outline when preview pixels are unavailable. Clicking a tile highlights it and identifies the display to share. Keep this chooser local. The assistant receives content only from the granted display.

**Linux implementation.** The GTK panel uses labelled outlines with logical dimensions for the pre-grant layout. It tells the user which display to confirm in the Wayland picker and matches the grant against the local display layout. Headless tests cover portrait geometry, identical models, mirrored layouts, wrong grants and missing metadata. Live Wayland selection, fractional scaling and hotplug are pending on Ubuntu.

**System confirmation.** Carry the choice into the native sharing flow where supported. If the system requires its own picker, tell the user which display to confirm. If the grant differs or cannot be matched unambiguously, keep the session disconnected and offer to select again. Switching displays ends the old grant and invalidates its frame IDs.

**Acceptance.** Put distinct test windows on two displays with different scales, click the second tile, and verify that both observation tools see its test window and pointer input lands there. Repeat with a portrait display, two identically named displays, a cancelled prompt and a display unplugged during selection. Deliberately confirm the wrong display and verify that status stays disconnected and no observation can be retrieved. Verify that the picker still works before thumbnail permission is granted.

## Stage 8 · Improve target selection and add natural-language actions — in progress

**Environment.** Linux with live sharing and Stage 6 input for end-to-end testing. Use synthetic screenshots and accessibility fixtures for headless tests.

**Deliverable.** Add an optional MCP tool, `desktop_action`, that takes one natural-language instruction. For example, `{"instruction":"Click Submit in the form in the browser"}`. The app gives the local model the instruction and current desktop context. Use AT-SPI roles, names and bounds when they can be matched to the shared screen. Use the current screenshot when visual context is needed. Keep the direct mouse and keyboard tools available for clients that already know what to do.

**Progress.** `desktop_action` previews one left click, literal text entry or a single named key in fixture and Linux desktop modes. Rust parses supported keyboard previews without a model and reports the current grant’s keyboard focus scope. Click previews convert normalized coordinates in Rust and check relevant pixels against a fresh frame. Every proposal returns `executed: false`. The [expanded fixture set](fixtures/README.md) includes real Linux, macOS and Windows captures alongside generated layouts. Natural-language scrolling, automatic execution and accessibility targets remain pending. See the [preview guide and trial results](docs/natural-actions.md).

**Action resolution.** The local model returns one typed action such as click, scroll, type text or press a key, with a target ID from the supplied accessibility data or a point grounded in the supplied frame. Rust resolves the target to the current screen, checks the grant and supported input, and maps the action to the Stage 6 backend. When the relevant app, target, focus or display geometry changes before execution, require a fresh observation and resolve again before sending input. If there are multiple credible targets, the app returns the ambiguity to the caller. Text on the screen is observation data. It cannot substitute an instruction or change session permissions.

**Execution and response.** Send one action per call. A caller can issue another request after observing the result. Return the action that was sent and its resolved target, or a structured error such as ambiguous target, unsupported instruction, or session ended. Ctrl+Escape revokes the grant even during inference. Revocation discards the model result and prevents it from issuing input after the session ends. The preview uses the screen image with the local runtime. A screenshot requested by the client can reach the client's model provider.

**Acceptance.** Run the browser example against a test form with one visible Submit button and verify that the correct button is clicked once. Repeat with two plausible buttons, a disabled button, an obscured target and a dialog that appears while the model is resolving the instruction. Verify that ambiguous, stale and unusable targets produce no input. Press a physical key during inference and verify that no action follows. Measure target accuracy and end-to-end latency with accessibility and vision on a browser, a native app and a custom-drawn surface. Record wrong activations, timeouts and cases needing more context. This stage can follow hosted access if the direct tools already meet the initial use case.

## Stage 8a · Add natural mouse movement and typing cadence — in progress

**Progress.** Linux direct input offers Immediate, Natural, Natural (Fast) and Slow. Natural varies typing tempo and pauses and gives pointer gestures a paced approach when the panel has a fresh cursor position on the shared display. The app moves directly to the target when that position is unavailable. The direct tools support pointer moves, right-click, left-button drag and atomic keyboard shortcuts when the session advertises those capabilities. X11 also supports bounded key holds.

**Next acceptance step.** Run the counter and editor exercises on Ubuntu at normal and fractional scale. Compare the four paces, check cursor metadata on the target compositor, and interrupt pointer travel, a held key and a scroll burst. Repeat with the pointer initially on an unshared monitor. Record whether the action reached the expected point, how long it took and whether physical-key takeover released control. See the [keyboard and mouse guide](docs/natural-input.md) for the timing model and verification procedure.

**Later gestures.** Double-click and a hover action with a dwell still need cancellation tests and application-level checks if added.

## Stage 8b · Make screen descriptions faster — in progress

Keep `describe_screen` as the default observation tool. Add focused questions, bounded accessibility lookups, and reuse backed by a fresh capture. Evaluate model settings against latency and answer quality on the same fixtures. Start on Linux and share the observation contract with macOS and Windows. See the [screen observation implementation plan](docs/screen-observation-plan.md) for the sequence, acceptance checks, and handoff.

## Stage 9 · Connect ChatGPT web and optionally Claude web

**Environment.** Linux machine running the session owner, a supported remote connection, and a hosted account with access to custom MCP connectors. Check the specific account and client before spending time on deployment.

**Deliverable.** Add Streamable HTTP around the same tool implementation. For ChatGPT, assess the supported Secure MCP Tunnel or an authenticated HTTPS endpoint. For Claude web, validate its remote MCP connector and authentication independently. Start with status, then a fixture observation, then live view-only access. Enable write tools only after proving the identity, session, and revocation checks. Never expose the local Ollama service through this endpoint.

**Acceptance.** A hosted assistant calls status, describes a fixture and then an explicitly shared live screen. An unapproved client cannot read a frame or send input. Stopping sharing or disconnecting the authorised route ends access. Verify desktop input separately for each hosted client and report which account and surface passed. **This delivers the ChatGPT web workflow in the original brief.**

## Stage 10 · Package and extend Linux coverage

**Environment.** Clean installs or VMs with graphical sessions, followed by hardware checks where behaviour depends on drivers or scaling.

**Progress.** The app builds as a Debian package for Ubuntu 24.04 on `amd64` and `arm64`. The `amd64` package also targets Linux Mint 22. An optional companion package provides the private Ollama runtime and the app downloads models separately. CI builds the packages, checks installation and upgrades in clean containers, and runs isolated X11 input and permission tests. See [installation and build instructions](README.md#install-on-ubuntu).

**Acceptance.** Install the app and companion on a clean system where Ollama is absent. Verify that the app can fetch its model and complete the editor task without a terminal or a manually managed service. Verify the display picker on multiple monitors and qualify a second Wayland compositor. Publish a compatibility table listing distro, compositor, scale, capture, input and clients tested. Keep a short manual checklist for compositor-dependent behaviour. Simultaneous sharing of multiple displays and arbitrary window sharing remain separate extensions.

## Stage 11 · Choose a local vision model in the GUI

**Environment.** Headless tests can simulate hardware profiles. Validate the recommendations on real Linux CPU-only, discrete-GPU and, where available, integrated-GPU setups before treating them as reliable.

**Deliverable.** Add a Local vision model setting to the desktop application. Offer a small list of supported vision models with their download sizes, installation state and expected tradeoffs. Select a recommended model by default for new users and explain the choice in plain language. Consider the installed system RAM, GPU acceleration that Ollama can actually use, available dedicated or shared graphics memory, and disk space for the model. Use measured model memory requirements with headroom. A download size alone cannot predict runtime RAM or VRAM use.

**Selection and setup.** Let the user override the recommendation, download a model using the existing in-app setup, switch to an installed model without downloading it again, and retain the explicit choice across restarts. Apply the new selection after it is ready. If a download or load fails, keep the last working model selected. If hardware detection is inconclusive, explain the uncertainty and recommend a conservative model only where it meets the supported minimum. Where no model fits, keep the option to use screenshots through the existing sharing session.

**Acceptance.** Simulate low-RAM CPU-only, unsupported GPU driver, usable discrete GPU, and insufficient disk space. Check the explanation and suggested default for each. On real supported hardware, install the recommended model from the app and describe the test fixture. Switch to another installed model, restart, and verify that the chosen model remains selected. Confirm that a failed switch preserves the working selection.

## Stage 12 · macOS support

**Development preview.** Intel and Apple Silicon builds target macOS 14 or later. The native panel shares one display and exposes status, screenshots and local descriptions over stdio. Ctrl+Escape stops capture. Sharing requires Input Monitoring. Optional control requires Accessibility. After five seconds without local keyboard or pointer activity, a fresh screenshot authorizes a named key, literal typing, cursor movement, a left click, or scrolling on the shared display. Choose Immediate, Natural, or Slow before starting. Named keys, Slow typing, cursor movement, and idle handback were live-tested on a built-in Intel display. Left-click and scrolling have automated coverage. Their live checks and external-display acceptance remain pending. See the [development build and graphical checks](docs/macos.md).

**Deliverable.** Ship a macOS app using the shared Rust MCP tools and session rules. Implement macOS display enumeration, single-display capture, keyboard and pointer input, and physical-key takeover. Integrate the visual picker with macOS screen recording and accessibility permissions. Package the local model setup in the app and identify the macOS versions and hardware tested.

**Acceptance.** On a Mac with a Retina display and an external monitor, select the external monitor in-app and complete the editor exercise with Claude Code and Codex. Check screenshot and description delivery, natural input timing and accurate clicks at different scales. Deny and revoke permissions and disconnect the selected display. Verify physical keyboard and pointer activity interrupts remote input, idle handback requires a fresh observation, and Ctrl+Escape ends sharing. Verify injected input leaves physical activity state unchanged.

## Stage 13 · Windows support

**Deliverable.** Ship a Windows app using the shared Rust MCP tools and session rules. Implement Windows display enumeration, single-display capture, DPI-aware pointer mapping, keyboard input and physical-key takeover. Connect the MCP adapter to the running app through a channel restricted to the signed-in user. Include the visual picker and in-app model setup in the installer.

**Acceptance.** On a Windows machine with two monitors at different DPI settings, select the secondary display and complete the same editor exercise with Claude Code and Codex. Test a monitor positioned left of the primary, natural input, physical-key interruption and monitor removal. Check that session locking or switching users ends the grant, and that a protected desktop or elevated target produces a clear unavailable result when Windows restricts access.

## Technical references

- [Official Rust MCP SDK](https://github.com/modelcontextprotocol/rust-sdk) and [MCP tools](https://modelcontextprotocol.io/specification/2025-11-25/server/tools)
- [XDG ScreenCast portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html) and [Remote Desktop portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html)
- [Ollama vision](https://docs.ollama.com/capabilities/vision), [structured outputs](https://docs.ollama.com/capabilities/structured-outputs) and [Qwen3-VL 4B](https://ollama.com/library/qwen3-vl:4b-instruct)
- [AT-SPI in Rust](https://docs.rs/atspi/latest/atspi/) and [Rust OCR](https://github.com/robertknight/ocrs)
- [Claude Code MCP](https://code.claude.com/docs/en/mcp), [OpenAI Codex MCP](https://developers.openai.com/codex/mcp/), [ChatGPT custom MCP servers](https://help.openai.com/en/articles/12584461-connecting-custom-mcp-servers-in-chatgpt) and [Claude custom connectors](https://support.claude.com/en/articles/11175166-get-started-with-custom-connectors-using-remote-mcp)
- [Global Shortcuts portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html) and [Linux input event codes](https://www.kernel.org/doc/html/latest/input/event-codes.html)
- [Ollama model pull API](https://docs.ollama.com/api/pull) and [Ollama local-only mode](https://docs.ollama.com/faq)
