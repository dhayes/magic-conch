# Capture a preview demo

Capture the running product on a clean graphical desktop, using only the built-in **Desktop input test** window or a synthetic local fixture. A private Ubuntu 24.04 Xorg VM is preferred for preview evidence. An isolated virtual X11 session can show the installed UI or tool behavior. Label the capture with its environment and distinguish it from physical desktop or client qualification.

## Capture sequence

1. Use the candidate build in a logged-in scratch account with no other windows or desktop notifications. Record the candidate revision, output of `linux-desktop-mcp --version`, OS, architecture, desktop environment, session type, display size, and client version.
2. Open **Linux Desktop MCP** with the **Sharing** tab selected. Capture a clear view of the panel before granting access, showing the selected display and the unchecked input permission.
3. Open **Open input test window**, start a view-only share, and request `desktop_status` and `screenshot` from the client. Keep the client window off the shared display or use an isolated local test driver. Verify that the displayed image is the chosen display with the test window visible.
4. Stop sharing. Start a new control grant, focus the test window, and wait for `agent_ready`. Ask for a single click on **Clicks: 0** and the sample line `Hello from Linux Desktop MCP`. Capture the test window only after independently seeing **Clicks: 1** and the exact text. Use the [supervised exercise](user-guide.md#try-optional-input-on-x11).
5. Click **Stop sharing**. Capture the panel after revocation, or end a recording with the status showing `disconnected` and the next screenshot request denied.

Use one still of the sharing panel as the README image if it explains the display and permission choices. Use a second still of the real test result only if the action passed and adds information. A short recording can use 0–10 seconds for panel and display selection, 10–25 for the view-only observation, 25–45 for the supervised action, and 45–55 for stopping. Compress pauses where useful and preserve the order of events. Caption a scripted MCP driver run as such. Include names of clients only for the steps that ran in those clients.

## Review before sharing

- Open exported PNGs or the full recording and check visually for credentials, session tokens, names, private content, terminal paths, notifications, and thumbnails. Recapture with a clean display if any appear.
- Keep the build identity and environment alongside the media and add concise alt text. Example alt text for a matching capture is “Linux Desktop MCP sharing panel with one display selected and the input permission unchecked.”
- For a social preview, use the verified sharing-panel capture and the existing app icon. Crop around the selected display and permission controls, then check that the app name and control labels are legible in a small link card.
- Use the product’s actual UI. Keep headless fixture images for fixture documentation and leave a product image out of the README when a genuine capture is unavailable.
