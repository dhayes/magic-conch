# Using Claude Code and Codex with Linux Desktop MCP

Both clients launch the Rust executable over stdio. Fixture mode serves a bundled test image on any headless Linux machine. Desktop mode connects to the sharing panel running under the same user in a graphical Linux login. Use the registration for the mode you want.

## Try the fixture

From the repository root, build the executable and set its path for this terminal.

```sh
cargo build --locked
desktop_mcp_bin="$(realpath target/debug/linux-desktop-mcp)"
```

Choose the command for your client. For Claude Code, change into the project where you want to use the fixture before registering it.

**Claude Code**

```sh
claude mcp add --transport stdio --scope local desktop-fixture -- "$desktop_mcp_bin" --fixture
```

**Codex**

```sh
codex mcp add desktop-fixture -- "$desktop_mcp_bin" --fixture
```

Run `claude mcp get desktop-fixture` or `codex mcp get desktop-fixture` to inspect the registration. Open a new interactive client session. Ask:

> Use desktop-fixture to check status and take a screenshot. Tell me the button label, frame ID, and image dimensions.

Status should say `disconnected` with source `fixture`. The screenshot should show the **Save** button and return `fixture:test-editor` and 480 × 300 in its metadata. This exercise runs without a display or a model download. Invalid optional model settings affect requests that need inference. Correct the reported setting and restart the fixture adapter to retry inference.

For a second check, use the [fixture Ollama setup](tool-reference.md#manual-ollama-for-fixtures-and-capture-diagnostics) and ask:

> Use only describe_screen on desktop-fixture. Give the visible button label and its reported state.

The observation should contain the frame ID, visible text, controls, and uncertainty. It should contain no image. On slower machines, allow for local inference time. For Codex, set `tool_timeout_sec = 150` in the existing `[mcp_servers.desktop-fixture]` configuration table and reopen the client. Its documented default is 60 seconds. Use the corresponding live-server table for desktop mode.

## Register the live desktop

Open **Sharing → Connect an MCP client** in the running Linux panel. Select the client, copy the displayed command, and run it in your terminal. It includes the executable path, the `--desktop-mcp` argument, and the panel’s `XDG_RUNTIME_DIR`. The client needs that directory to reach the private socket. Copy the command again if the graphical login uses a different runtime directory. After moving a source build, update the registration to its new stable location. After an upgrade, reopen the panel before copying its command.

For a manual registration, use the same path that launched the panel. For a standard source build, run `desktop_mcp_bin="$(realpath target/debug/linux-desktop-mcp)"` from the repository root. For the preview package, run `desktop_mcp_bin=/usr/bin/linux-desktop-mcp`. Then run one of these commands in the same terminal.

**Claude Code** (from the intended project)

```sh
claude mcp add --env "XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:?Open a terminal in your graphical login}" --transport stdio --scope local linux-desktop -- "$desktop_mcp_bin" --desktop-mcp
```

**Codex**

```sh
codex mcp add --env "XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:?Open a terminal in your graphical login}" linux-desktop -- "$desktop_mcp_bin" --desktop-mcp
```

Call `desktop_status` before starting a new grant. The `reason` field identifies what to do next.

| Reason | What to check |
| --- | --- |
| `status_only` | Check the registered executable includes the desktop feature and the server arguments include `--desktop-mcp`. Reconnect after correcting registration. |
| `panel_not_found` | Open the panel in the same graphical login as the client when you want to share. |
| `panel_connection_refused` | Reopen the panel, then ask for status again. |
| `sharing_inactive` | The panel answered. Leave sharing off, or choose a display and start a view-only grant from the panel. |

If startup reports that an unexpected file occupies `desktop.sock`, inspect that entry before moving it aside. The panel preserves unexpected files and symlinks.

Use **Open input test window** and follow the [view-only quick start](../README.md#quick-start). In a new X11 grant, **Allow keyboard and pointer control for this session** enables the optional input exercise. On Wayland, the system picker must grant the same display, and the panel needs access to active-seat devices to start a grant. Use the panel's **Local descriptions** page if you choose to set up the optional runtime and model. The client may separately ask for approval to invoke an MCP tool. See the [Linux user guide](user-guide.md) for starting, pausing and ending a grant.

After rebuilding, reconnect the client’s MCP server so it starts a fresh adapter. On Linux, compare the client’s callable tools with `desktop_status.adapter_tools`. For example, a connection offering window inspection should list `inspect_window` in both places. The sharing panel reports the capabilities of the current desktop grant separately.

On X11, when you need sharing state and both the desktop and focused controls, start with `desktop_steps({"request_id":"initial-context","steps":[],"observe":"context"})` if the client lists `desktop_steps`. The reply combines sharing state, windows and focused controls, and the client can act on its references directly. Use window inspection to discover a control and screenshots when a decision needs pixels. After fallback, reuse a valid reference or exact label for the next accessible control. Group the next known actions with `desktop_steps` when supported, including native keyboard actions after visual input. If the focused app lacks a provider, try inspection again when focus or provider readiness changes. [Desktop sequence examples and replay behavior](tool-reference.md#group-known-desktop-actions)

## Missing Codex tools after an upgrade

Codex starts a Linux Desktop MCP adapter process for its stdio connection. Installing a new executable at the same path can leave an open conversation using the old process and tool list. The sharing panel is a separate process. Its `desktop_status` fields can show `supports_drag` and `supports_keyboard_shortcuts` even when the conversation still lacks `drag` and `press_shortcut`.

1. If needed, run `codex mcp get linux-desktop` in your project to check that the registration points to the upgraded executable with `--desktop-mcp`.
2. Quit the old Codex process. To keep the conversation, run `codex resume --last` from the same directory in your graphical login, or use `codex resume <session-id>` to select a specific conversation. If a shared background server still holds the old connection, start a standalone session with `codex resume --last --no-daemon` on versions that support that flag.
3. Use `/mcp verbose` to confirm that `linux-desktop` lists the new tools in the resumed session. Then call `desktop_status` through that session to check sharing and control before using them. If a listed tool reports that the panel is too old, quit and relaunch the sharing panel and grant access again.

In the tested Codex CLI 0.172.0-alpha.2 build, a fresh conversation also picked up the updated tools. An existing conversation kept the old list after the App Server configuration reload and a subsequent turn. If an integration exposes a refresh action, check the tool list in the affected conversation afterwards. [Codex developer commands](https://developers.openai.com/codex/cli/slash-commands) · [Upstream Codex issue](https://github.com/openai/codex/issues/20605)

## Run the same acceptance exercise with each client

Give the client its instruction **before** granting control. Ask it to wait for `linux-desktop` to report an active control session, with a short pause between checks. Use the mouse to finish setup and bring the test window to the front. Use fresh grants for independent runs.

1. **Visual run.** Ask the client to take a screenshot, click the counter once, and confirm that its value increased by exactly one. Then click the entry field, type `Stage seven verified`, and verify the line in a fresh observation. Pointer calls use the latest screenshot's frame ID and pixel coordinates. Pass the current session ID with each standalone input call.
2. **Text-only run.** Ask the client to wait until the test entry has focus, inspect the window on X11, confirm the entry has focus, and pass its reference to `type_text` to enter `Text only verified`. Check the result in the test window. Use the mouse to focus the entry, and record the screenshot and local inference counts for the exercise.
3. **Takeover run.** Ask the client to observe, then type a test line. Keep the test window focused and press a physical modifier while the observation or typing is pending. Verify that the panel gives you control, pending input stops, and you can type normally. Release the modifier, wait five seconds and verify that old input evidence is rejected and the client can act after a fresh observation. Test Ctrl+Escape separately. Repeat using a Bluetooth keyboard if available. Also check that the assistant's own keystrokes leave a normal session active.
4. **Permission and scale checks.** Deny the initial grant once, test view-only input rejection, then repeat the counter exercise at native and fractional scale. With two monitors, select the second tile and verify capture and clicks on that display. Deliberately confirm the other display once and verify that the app stays disconnected. Record the Ubuntu release, compositor, scale, keyboard type, client version and observed results.

To remove a fixture registration, run `claude mcp remove desktop-fixture --scope local` in the project where it was added, or `codex mcp remove desktop-fixture`.

## Historical headless client results · 23 November 2026

Tested the server from revision `b9bce2d` using stdio and the bundled 480 × 300 editor. Descriptions ran on the CPU with Qwen3-VL 4B and Ollama 0.40.17.

| Check | Claude Code 2.1.330 | Codex CLI 0.172.0-alpha.2 |
| --- | --- | --- |
| Register fixture and request status | Passed; client reported connected and the tool returned fixture/disconnected | Passed; registration read back and the tool returned fixture/disconnected |
| Screenshot | Original PNG bytes and frame ID reached the model-request builder | App-server tool result contained the original PNG bytes and frame ID |
| Local description | Text-only result included Save and the fixture frame ID | Text-only result included Save and the fixture frame ID |
| Desktop mode with panel unavailable | Status reported disconnected; both observation calls and all four input calls returned errors | Discovered all seven tools; same status and six errors |

The Claude test used the released CLI with a loopback service supplying scripted tool requests. It verified what the CLI included in the next model request. The Codex test registered the MCP server in a temporary profile and used its app-server tool-call API directly. Both tests used real local inference for descriptions. An earlier Codex description attempt returned HTTP 500 from Ollama; the standalone rerun passed. The cause of the first failure was undetermined.

These checks cover client transport and response handling for that revision. Use the [preview acceptance checklist](acceptance.md) for current evidence about installation, graphical permissions and input.

[Claude Code MCP reference](https://code.claude.com/docs/en/mcp) · [Codex MCP reference](https://developers.openai.com/codex/mcp/)
