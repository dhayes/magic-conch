# Changelog

## 0.1.0-alpha.1 (unreleased)

First supervised developer preview candidate for Ubuntu 24.04 LTS on amd64 in an Xorg login.

- Share one display from the Linux GTK panel, with view-only access by default and optional session-scoped pointer and keyboard input.
- The Linux panel remembers the **Emulate human navigation** preference. Connected clients can read the preference in `desktop_status`.
- Connect Claude Code or Codex over local stdio. Retrieve a monitor screenshot or inspect supported X11 controls while local descriptions are off.
- Pause assistant input with local physical input and end the grant from the panel. Use the built-in **Desktop input test** window to try a supervised click and typing exercise.
- Coordinate clicks with an explicit verification region check that region and a minimum area around the destination. Animation outside that area can continue.
- Build a preview Debian package with a checksum manifest. The preview package contains the app. Local vision models require a separately installed Ollama runtime and an in-panel model download.
- Document installation, client setup, security boundaries, troubleshooting and acceptance checks. Wayland and macOS remain separate development paths. Windows and hosted MCP are outside this preview.
- For accessible clicks, inspect the window and select a control by reference or name and role. Clients that sent the former `image_result` argument should use those selectors or a screenshot-based coordinate click.

[Quick start](README.md#quick-start) · [Acceptance checklist](docs/acceptance.md) · [Security and privacy](docs/security-privacy.md)
