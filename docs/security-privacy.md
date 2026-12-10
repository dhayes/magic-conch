# Security and privacy

Use the preview with a trusted MCP client that you start on the same machine and under the same graphical Linux account as the sharing panel. Start with view-only sharing and use a test desktop or test account with synthetic content. Turn off notification previews and close windows that contain private data before sharing a display.

## Local access

The MCP client starts the adapter and talks to it over stdin and stdout. For live Linux sharing, the adapter and panel use a Unix socket in the account's private `XDG_RUNTIME_DIR`. Both sides check that the connected process has the same user ID. The panel grants access to the chosen display and requires a separate local action to enable input. Programs running as the same user are in the trust boundary, and an X11 server can grant other connected X11 programs broad screen and input access independently of this panel. Keep the adapter and socket out of remote relays and shared-service setups.

During an approved input session, detected local activity interrupts or pauses assistant control. Choose **Stop sharing** to revoke capture and control. Closing the regular launcher window or choosing **Quit** from the tray also ends sharing. Hiding the tray popup, pressing Escape in that popup, or clicking away leaves the session active. On X11, **Ctrl+Escape** stops a control grant. For an X11 view-only grant, use **Stop sharing**, close the regular launcher window, or choose **Quit**. On Wayland, the stop shortcut requires the active keyboard monitor.

After stopping, call `desktop_status` from the client connected to the live panel and check for `status: disconnected` and `capture_available: false`. Revocation applies to future access. The MCP client may retain screenshots and other data it has already received.

## Data the client can receive

| Feature | Data that may be disclosed |
| --- | --- |
| `screenshot` and visual fallback | PNG pixels from the shared display, including visible notifications, plus frame and session metadata. |
| Accessibility and desktop inspection | Window titles, selected or focused states, control names, accessible text and geometry. View-only sharing can expose these details. |
| Screen description and visual grounding | Text derived from screen pixels. A tool that requests visual fallback may also return an image. |
| Input | Text and target details supplied by the client travel to the adapter and panel. An approved action can change desktop state or submit data through an open application. |

An MCP client can include replies and input arguments in remote model requests, conversation history, or logs. Check the client and provider's settings before sharing sensitive content. Verify input requests against your intent. Text in a page, application, or screenshot can contain instructions written by someone else.

## Local models and diagnostics

With descriptions enabled, the Linux panel starts a private Ollama runtime on IPv4 loopback, disables its cloud features and request-body debug logging, and verifies the recipient of live model requests. Model setup may download weights, which are cached in the app's data directory under `XDG_DATA_HOME` or `~/.local/share`. Use a trusted Ollama installation. The Ollama service you start for fixture and capture diagnostics is configured independently and receives any images passed to those diagnostics. [Ollama's local-only settings](https://docs.ollama.com/faq#how-do-i-disable-ollamas-cloud-features)

`LINUX_DESKTOP_MCP_TRACE=1` emits tool timing, request identifiers and stage names to the panel's stderr. Its trace entries omit screenshot pixels, typed text and control labels. Client logs, benchmark recordings, exported capture PNGs and terminal output can contain those details. Keep rehearsal output outside the source tree and share only redacted evidence from a test session. Report sensitive issues through the private route in the [security policy](../SECURITY.md).
