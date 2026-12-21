# Linux Desktop MCP

Share one Linux display with a local Model Context Protocol (MCP) client such as Claude Code or Codex. The GTK panel lets you choose the display, start in view-only mode, and optionally grant keyboard and pointer control for a supervised session.

**Developer preview · Ubuntu 24.04 LTS · amd64 · Xorg.** Start with the built-in test window and one trusted client running under the same graphical login. Screenshots and supported X11 accessibility inspection work with local descriptions off.

## Install on Ubuntu

Use an Ubuntu 24.04 desktop session with Xorg. At the Ubuntu login screen, select your user and choose **Ubuntu on Xorg** from the gear menu when it is available. In a terminal after logging in, confirm these print `x11` and `amd64`. [Ubuntu login session guide](https://ubuntu.com/project/docs/maintainers/test-plans/desktop-team/GDM/)

```sh
printf '%s\n' "$XDG_SESSION_TYPE"
dpkg --print-architecture
```

### Build from source

Clone [Magic Conch](https://github.com/dhayes/magic-conch) or extract a source archive. Install the GTK build dependencies, build with the desktop feature, and launch the resulting executable with `--desktop-ui`. The running panel supplies the client command for that build. [Build and launch commands](docs/development.md#build-and-test)

### Use a preview package

If you have a verified `linux-desktop-mcp-preview-ubuntu-24.04-amd64` bundle, extract it into a new directory. Verify the checksum and install the one `.deb` it contains. The alpha is intended for a clean installation. See the installation notes if you already run a development build or package. [Preview build workflow](.github/workflows/preview.yml) · [Installation notes](docs/user-guide.md#installation-and-removal)

```sh
sha256sum --check --strict SHA256SUMS && sudo apt install ./linux-desktop-mcp_*_amd64.deb
```

## Quick start

1. Launch the panel using your installed app or source build. Close unrelated windows and disable notifications on the selected display. For this exercise, leave local descriptions off and use **Open input test window** in the **Sharing** tab to open a scratch window.
2. On the **Sharing** tab, expand **Connect an MCP client**, choose Codex or Claude Code, and copy the registration command. Run it in a terminal. For Claude Code, use the directory of the project where you want desktop access. Open a new client session.
3. Before granting access, ask the client to call `linux-desktop`’s `desktop_status`. A reachable, idle panel reports `disconnected` with `reason: sharing_inactive`. If it reports another reason, follow the returned guidance or see [client setup and troubleshooting](docs/local-clients.md#register-the-live-desktop).
4. Select the display with **Desktop input test**, leave **Allow keyboard and pointer control for this session** unchecked, and click **Start sharing**. Bring the test window into view. Ask the client to take one screenshot and read the **Clicks** counter without changing it. The screenshot includes the selected display.
5. Click **Stop sharing**. Ask for status and another screenshot. Status should return to `disconnected`, and the screenshot request should return an error without an image.

For input, start a new grant from the panel. Your mouse or keyboard pauses assistant input during a control grant, and **Stop sharing** revokes access. [Supervised click and typing exercise](docs/user-guide.md#try-optional-input-on-x11) · [Client setup and troubleshooting](docs/local-clients.md)

## What the preview covers

| Environment | Scope |
| --- | --- |
| Ubuntu 24.04 amd64, Xorg | Preview target. Share one display, ask for screenshots, inspect supported X11 apps and use optional supervised input. |
| Linux Mint/Cinnamon, arm64, and other X11 setups | Development builds and existing tests. Coverage depends on the desktop, AT-SPI provider, display layout, and package architecture. |
| Wayland | Experimental monitor sharing through a ScreenCast portal. Control depends on portal support and active-seat device access. Optional keyboard input can reach the focused window on any display. |
| macOS | Separate development preview with its own setup and qualification. |
| Windows and hosted MCP | Outside the scope of this preview. |

Linux Desktop MCP uses local stdio and a user-private Unix socket. The client can receive screenshots, screen descriptions and visible accessibility metadata during a grant, including view-only sessions. Your client may keep those results or send them to its model provider. **Stop sharing** prevents future access through the grant. Use a trusted desktop account and client, and keep sensitive content out of the shared display. [Security and privacy](docs/security-privacy.md)

## Documentation and support

- [Headless fixture](docs/local-clients.md#try-the-fixture) demonstrates MCP screenshot delivery with the bundled sample image.
- [Linux user guide](docs/user-guide.md) covers optional input, local descriptions, troubleshooting and removal.
- [MCP tool reference](docs/tool-reference.md) covers capability checks, accessibility, workflow steps, live input and the headless fixture.
- [Architecture and design review](docs/architecture.md) explains which decisions belong to the agent and how the panel checks input.
- [Development](docs/development.md), [contributing](CONTRIBUTING.md), [acceptance](docs/acceptance.md), and the [roadmap](ROADMAP.md) cover builds, tests and platform qualification.
- [macOS development preview](docs/macos.md) covers the separate native panel and permission flow.
- [Bug and feedback forms](https://github.com/dhayes/magic-conch/issues/new/choose) are for ordinary issues. Use the [security policy](SECURITY.md) for a suspected vulnerability.

The headless fixture returns this synthetic test editor as a 480 × 300 PNG over MCP.

![Synthetic Test Editor image returned by fixture mode](fixtures/test-editor.png)

## Licence

The application code and documentation use the [MIT License](LICENSE). Screenshot fixtures have separate [attribution and licence terms](fixtures/README.md). The optional bundled Ollama runtime retains its [own licence](macos/third-party/OLLAMA_LICENSE).
