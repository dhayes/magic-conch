# Linux user guide

Start with the [installation and view-only quick start](../README.md#install-on-ubuntu). For a first run, use a scratch desktop on Ubuntu 24.04 `amd64` with Xorg, a single trusted local client, and the built-in **Desktop input test** window. Keep private content off the selected display, including notifications and the client window. [Security and privacy](security-privacy.md)

## Installation and removal

An uploaded preview bundle contains one application package, a SHA-256 manifest, build information and dependency notices. It uses the same package name as earlier development builds. Debian considers an earlier plain `0.1.0` package newer than `0.1.0~alpha.1`. Use a clean Ubuntu 24.04 VM or machine with the target package uninstalled, or [run a build from source](development.md#build-and-test) at a separate path. Quit any existing sharing panel before launching another build. [Preview install](../README.md#install-on-ubuntu)

To see the installed and displayed versions, run these commands in the terminal.

```sh
dpkg-query -W linux-desktop-mcp
/usr/bin/linux-desktop-mcp --version
```

To remove the app, stop sharing, quit the panel and use `sudo apt remove linux-desktop-mcp`. Remove the client registration with `claude mcp remove linux-desktop --scope local` in the original project, or `codex mcp remove linux-desktop`. The separately installed `linux-desktop-mcp-ollama` companion can be removed with `sudo apt remove linux-desktop-mcp-ollama` if present.

## Try optional input on X11

1. Open **Desktop input test** from the panel’s **Open input test window** button if the window is closed. End any view-only grant with **Stop sharing**.
2. Back in **Sharing**, select the same display, check **Allow keyboard and pointer control for this session**, leave **Input pace** on **Immediate**, and click **Start sharing**.
3. Send the prompt below, then focus **Desktop input test** and leave your mouse and keyboard idle for five seconds. Use a newly opened test window if you need to reset the counter.

   > Give me time to focus Desktop input test. Wait for linux-desktop to report agent_ready and confirm the test window has focus. Work only in that window. Inspect the window or use a fresh screenshot, click the counter once, then focus the test text field and type “Hello from Linux Desktop MCP”. Verify the counter shows 1 and the field contains that exact line. Stop if you cannot verify the target.

4. Move your mouse or press a key to pause assistant input. To end the grant, click **Stop sharing**. **Ctrl+Escape** also ends an X11 control grant. Confirm the client reports `disconnected` and a fresh screenshot request fails.

Use the current `session_id` and freshly observed targets after handback. If an input result is uncertain, check what happened in the test window before sending it again. See the [tool reference](tool-reference.md#mouse-and-keyboard-control) for input evidence, dispatch results and replay.

## Desktop sharing panel

Use the application menu after installing the package. Source builds require the GTK and platform dependencies listed under [Development](development.md#build-and-test).

The panel adds a tray icon on Ubuntu Desktop with AppIndicators and on Linux Mint Cinnamon with the XApp Status Applet. On Cinnamon, left-click the icon to open sharing controls beside the tray on X11, or right-click for the status menu. On desktops that open the indicator menu first, choose **Open Sharing Controls**. The popup gives you the same display selection, sharing permissions, input settings, and local description controls as the launcher window. Press Escape or click away to dismiss it while sharing continues. Choose **Stop Sharing** to end access or **Quit** to exit. Closing the regular launcher window also ends sharing and exits.

On X11, select a display tile and click **Start sharing**. The panel is the approval prompt. Sharing defaults to view-only. Select **Allow keyboard and pointer control for this session** before starting to enable input through XTEST and XKB. A control grant requires XInput 2.2 or later to monitor the X server's local keyboard and pointer. If monitoring is unavailable, the panel reports the failure and you can start a view-only grant. Click **Stop sharing** or close the regular launcher window to revoke access. A display layout change, login lock, inactive login, or suspend also ends the grant.

**Emulate human navigation** is on by default. It asks clients to use visible controls, menus, pointer gestures and keyboard shortcuts for ordinary desktop tasks. Turn it off to allow a client to choose a more efficient method within the current grant. The panel remembers the choice, and a connected client can read changes by calling `desktop_status` again. The setting controls client guidance independently of input pace and sharing permissions.

### Cinnamon qualification exercise

To check navigation guidance, open a local test page with several paragraphs in Firefox. With **Emulate human navigation** checked and control granted, ask the connected client to copy the last paragraph. Look for scrolling, text selection and Copy in the trace, and paste into a blank editor to check the result. Developer Tools should stay closed. Uncheck the setting during sharing and call `desktop_status` again. Check that `emulate_human_navigation` is false and `navigation_guidance` now allows an efficient route.

To verify on Cinnamon, put a distinct test window on each monitor, share one display, and request a screenshot. Check that the result shows the chosen display at its native size. In view-only mode, check that status reports `view_only` and input is rejected. With control enabled, open **Open input test window**, focus it, wait for handback, and take a screenshot before each action. Verify pointer movement, clicking, two-axis scrolling, typing, and rejection after switching windows. During a slow action, move the mouse to test takeover, then press **Ctrl+Escape** to stop sharing. Check that locking the login and changing the display layout end the grant. Start a new grant and verify that it has a new session ID.

### Wayland development builds

On Wayland, click a display tile under **Display to share**, choose **Start sharing**, then confirm the same display in the system prompt. The tiles show the desktop arrangement and logical dimensions without requesting a preview. When two tiles overlap, the panel lists the displays as individual buttons. If the portal grants another display or returns insufficient information to identify it, the panel closes the grant before making it available to the assistant. To switch displays, stop sharing and choose another tile. Sharing starts in view-only mode. Choose **Allow pointer control for this session** to enable pointer input. **Also allow typing into the focused window on any display** grants keyboard access separately. The assistant can call either `screenshot` or `describe_screen` during the session. Press **Ctrl+Escape** or click **Stop sharing** to end capture and control. Other physical keyboard, mouse and touchpad activity gives you immediate priority while the screen remains shared.

In a control session, the panel shows when you have control. Once all keys and buttons are released and five seconds pass without physical activity, the assistant can take a fresh screenshot and send a new action. Interrupted actions are cancelled. X11 watches input from the local X server and excludes events from its XTEST devices. Wayland view-only sharing needs read access to the active seat’s physical keyboards for Ctrl+Escape. Control additionally monitors physical pointing and touch devices. A stationary touch holds control until release. The Wayland development build does not install a keyboard permission policy. Loss of input monitoring, a locked or inactive login session, and sleep end the grant. The panel uses systemd-logind to verify the active session.

## Optional local descriptions

Enable **Use local model for screen descriptions** in the panel to use visual `describe_screen` and click previews in `desktop_action`. Choose Qwen3-VL 2B (1.9 GB), 4B (3.3 GB), or 8B (6.2 GB), then click **Set up local descriptions** if the model is missing. The panel remembers the last successfully loaded model. A failed switch keeps that model available. Live sharing uses a separate Ollama process started by the panel from the bundled executable or PATH. Models are cached in the app's data directory. Turning descriptions off cancels pending inference and stops the private process. The description uses a preview with a longest side of up to 960 pixels. `screenshot` returns a full-resolution PNG up to the MCP transport limit. If the image exceeds the limit, try a lower resolution or use `describe_screen`. The private runtime needs readable procfs to identify its worker sockets and clean up child processes.

The preview application package ships without Ollama. The private live runtime disables Ollama request-body logging. The explicit [fixture and capture diagnostics](development.md#one-frame-wayland-diagnostic) use a separately configured model service when requested. Use non-sensitive content and a trusted model service for those diagnostics.

## Troubleshooting

| Symptom | What to check |
| --- | --- |
| `desktop_status` reports `disconnected` | Open **Linux Desktop MCP** in the same graphical login as the client. Check that the panel shows an active grant and registration points to the executable built with `--features desktop` and passes `--desktop-mcp`. |
| The client shows a tool is missing after an update | Restart the panel and reconnect the client's stdio adapter. Compare the client tool list with `desktop_status.adapter_tools`. [Client troubleshooting](local-clients.md#missing-codex-tools-after-an-upgrade) |
| The assistant cannot send input | Confirm you started a control grant, the intended window has focus and `control_state` reports `agent_ready`. Wait for handback after physical activity and acquire fresh evidence. |
| Window inspection has no controls | On X11, check the focused app's accessibility readiness. Use a screenshot when the window lacks a verifiable provider. [Accessibility readiness](tool-reference.md#local-screen-descriptions) |
| Local descriptions fail | Verify there is a compatible Ollama executable on PATH or installed through the optional companion. Screenshots are available while model setup is off. |
| A Wayland grant fails before sharing begins | Confirm the same display in the portal picker and check the panel's portal and device-access message. Try the [Xorg preview setup](../README.md#install-on-ubuntu) for the documented first-run path. |

On Sway with `xdg-desktop-portal-wlr`, a second screenshot of a still monitor can time out after 15 seconds if no fresh PipeWire frame arrives. If this happens, request another screenshot and let a window on the shared display redraw during capture.

For a Linux session that stalls, quit the panel and start it with `LINUX_DESKTOP_MCP_TRACE=1 linux-desktop-mcp --desktop-ui`. The panel writes each request and its timing stages to standard error. Request IDs link nested accessibility, capture, input verification and shell work. Wall-clock timestamps align events with the client trace, and elapsed durations use a monotonic clock. Trace entries contain no screenshot pixels, typed text, or control labels. See the [desktop workflow benchmark](../scripts/workflow-benchmark/README.md) to record client and panel timings together on isolated test desktops.
