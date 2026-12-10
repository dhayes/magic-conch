# Developer preview acceptance

Qualify each candidate on Ubuntu Desktop 24.04 `amd64` in a local GNOME Xorg login. The preview exercise covers one display, a local stdio MCP client, model-free screenshots, and optional supervised keyboard and pointer input. Use a separate test account with synthetic content. Keep the local model off, close unrelated apps, and leave the desktop sharing panel within reach.

Record a result for each required check as **Pass**, **Fail**, or **Blocked**, with the reason for any failure or blocker. Release the tested scope only after its required checks pass. Apply the live rehearsal to source builds and installable packages that advertise live sharing. A failure of display selection, consent, input targeting, takeover, or revocation blocks the live preview. Rerun candidate checks when the source revision or artifact hash changes.

## Required candidate checks

| Check | Passing evidence |
| --- | --- |
| Source and stdio | The candidate builds with the lockfile. Default and desktop-feature tests pass. The fixture returns a 480 × 300 PNG, and a disconnected live adapter cannot capture or send input. |
| Isolated X11 | Virtual-display checks pass for capture, pointer and keyboard input, interrupted drag, keyboard layouts, held-key cleanup and the GTK/Firefox stdio workflows. The two-output case verifies accessibility stays on the shared output. |
| Exact installable artifact | The [preview workflow](../.github/workflows/preview.yml) installs the exact Ubuntu 24.04 `amd64` `.deb` in a clean runtime and verifies launcher startup, disconnected status, relaunch and removal. Record the build run, revision, package version and SHA-256. Applies when distributing a `.deb`. |
| Real graphical login | Run the live rehearsal below on the exact candidate. Keep evidence of application outcomes and post-revocation status, including the client and binary versions. |

The [Linux workflow](../.github/workflows/linux.yml) gives the full commands for isolated tests and package regression checks. Xvfb provides a real X server for synthetic tests. The live rehearsal verifies a graphical login, panel consent, physical input, the emergency shortcut and desktop lifecycle independently.

### Run the source checks

Use the [development dependencies](development.md#build-and-test) and the same stable Rust toolchain used to build the candidate. Run these commands from the candidate checkout.

```bash
rustc -Vv
cargo -V
cargo build --locked
cargo test --locked
cargo build --locked --features desktop
test -r /proc/thread-self/children
cargo test --locked --features desktop
python3 scripts/test_capture_x11.py
```

Run the [Linux workflow's isolated checks](../.github/workflows/linux.yml) on a runner with `xvfb`, `xauth`, `dbus-run-session`, `at-spi2-core`, `python3-gi`, `gir1.2-gtk-3.0`, the X11 utilities, Firefox and TigerVNC. Run each native test on a fresh display with its own session bus and a mode-0700 temporary runtime directory. For example, this exercises an actual Firefox form through the candidate adapter, including a grouped click, type and check sequence with application-side verification.

```bash
(
  set -e
  export XDG_RUNTIME_DIR="$(mktemp -d)"
  trap 'rm -rf -- "$XDG_RUNTIME_DIR"' EXIT
  export GSETTINGS_BACKEND=memory
  export DESKTOP_MCP_TEST_BIN="$(realpath "${CARGO_TARGET_DIR:-target}/debug/linux-desktop-mcp")"
  dbus-run-session -- xvfb-run -a -s '-screen 0 1024x768x24 -nolisten tcp' \
    bash -eu -c 'export DESKTOP_MCP_XVFB_DISPLAY="$DISPLAY"
      exec cargo test --locked --features desktop --bin linux-desktop-mcp \
        desktop_steps_firefox_form_over_stdio -- --ignored --nocapture'
)
```

In that private-display command, substitute `client_setup_copies_both_commands_on_virtual_display` for `desktop_steps_firefox_form_over_stdio` to exercise the Linux panel’s client selector, read the actual clipboard after each Copy action, and verify feedback for both clients.

Set `DESKTOP_MCP_FIREFOX` to the absolute path of Firefox if its executable has a different name. Keep the test environments separate from the graphical login used for the rehearsal.

### Client registration evidence

On 10 December 2026, Codex CLI/app-server 0.172.0-alpha.2 registered a source executable from the panel command generator in an isolated profile. The executable and private runtime directory both had spaces and an apostrophe in their paths. Codex read back the exact executable, the single `--desktop-mcp` argument, and the specified `XDG_RUNTIME_DIR`. With the panel closed, it discovered the adapter tools, received `reason: panel_not_found` and received no image on a screenshot request. Removing the registration restored an empty profile.

The same client also retrieved the byte-identical bundled PNG in fixture mode without networking or inference. These checks cover the command and client transport. Run the GTK clipboard check on a private display and the granted live-screen exercise below to qualify the rest of the journey.

## Rehearse in a clean graphical login

In the login screen's session picker, choose **Ubuntu on Xorg**. Open a terminal in that desktop. Confirm the machine and login before starting the app.

```bash
(
  set -eu
  . /etc/os-release
  test "$ID" = ubuntu
  test "$VERSION_ID" = 24.04
  test "$(dpkg --print-architecture)" = amd64
  test "$XDG_SESSION_TYPE" = x11
  loginctl show-session "$XDG_SESSION_ID" -p Type -p Active -p Remote -p Display
)
```

Expect an active, local X11 login whose `Display` matches the graphical session. If distributing a package, download and unpack the candidate artifact into its own directory. Verify and install that file from inside the unpacked directory.

```bash
(
  set -e
  sha256sum --check --strict SHA256SUMS
  set -- ./linux-desktop-mcp_*_amd64.deb
  test "$#" -eq 1
  test -f "$1"
  test "$(dpkg-deb -f "$1" Architecture)" = amd64
  sudo apt install "$1"
  test "$(/usr/bin/linux-desktop-mcp --version)" = \
    "linux-desktop-mcp $(dpkg-deb -f "$1" Version)"
)
```

Open **Linux Desktop MCP** from the application menu and use `/usr/bin/linux-desktop-mcp` for registration. For a source rehearsal, build the candidate with `cargo build --locked --release --features desktop`, use its absolute executable path, and launch it with `--desktop-ui`. Register one local client with `--desktop-mcp` and open a fresh interactive session in the same graphical login. Record which client and version you used. [Client registration](local-clients.md)

| Step | Exercise and expected outcome |
| --- | --- |
| 1. Disconnected | Launch the panel without starting a grant. Verify the client lists `desktop_status`, `screenshot`, `click` and `type_text`. `desktop_status` reports `disconnected` and `capture_available: false`. `screenshot` returns an error with no image. |
| 2. View-only | Choose **Open input test window**, then share the intended monitor with control unchecked. Focus the **Desktop input test** window. `desktop_status` reports `sharing`, `source: monitor` and `control_state: view_only`. `screenshot({})` returns an `image/png` and the selected monitor's native `pixel_size`. A click request for **Clicks: 0** using the fresh frame and current session ID is rejected, and the counter remains zero. |
| 3. Explicit control | Stop the view-only grant. Enable **Allow keyboard and pointer control for this session**, choose **Slow** for the takeover exercise, and start a fresh grant. Focus the test window and wait for `control_state: agent_ready`. With fresh screenshot evidence for each gesture, use `move_and_click` if supported or `click` to increment the counter and focus the test field. Use a new screenshot with the entry focused and `type_text` to enter `preview verified`. Verify **Clicks: 1** and the exact text in the test window. Pass the current `session_id` for each input call. |
| 4. Physical takeover and handback | Clear the test field, let control return, and ask the client to type a longer synthetic line. Move the physical mouse or hold Shift while typing is in progress. Confirm the panel reports local control (`user_active`), the remaining text stops arriving, and sharing remains readable. Release the key or mouse button and wait for `agent_ready`. Confirm the session ID changed. A request with the previous session ID and evidence is rejected without changing the field. Confirm a new observation permits the next action. |
| 5. Revoke | With a control grant active, press physical **Ctrl+Escape**. Confirm `disconnected`, no screenshot and no further input. Repeat with **Stop sharing**. Start another grant, lock the graphical login, then unlock. Verify that sharing stayed ended until the operator explicitly started a new grant. |
| 6. Relaunch | Close the regular panel window while sharing, then verify the client cannot capture or send input. Reopen from the same entry point, confirm the panel is disconnected, and start a new view-only grant to check that the client can capture again. Stop sharing. If rehearsing a package, remove it and verify the launcher and executable are gone. |

On a two-monitor desktop, put different synthetic labels on both screens. In the view-only check, confirm that the image includes the chosen monitor's label and no pixels from the other monitor. Use the automated two-output check as additional evidence and record the live output count. For any control request with uncertain delivery, check the test window before retrying.

Record the source revision, workflow run or source build command, artifact hash if applicable, date, OS and architecture, desktop session, output count and scale, binary and client versions, and each check's observed result. Store tool status and dispatch evidence with the corresponding observed application result. Keep any captured images limited to the synthetic desktop.

## Separate qualification

Rehearse the same core checks on any additional platform before adding it to the preview scope. Ubuntu Wayland needs a real compositor and portal for monitor confirmation, cancellation, capture and revocation. Exercise physical input monitoring and the separate keyboard grant before describing control there. Linux Mint Cinnamon needs its own launcher, lock and tray checks. Ubuntu `arm64` needs native graphical evidence in addition to package CI. Follow the [macOS development preview checks](macos.md#verify-on-a-mac) for macOS. Qualify the optional model and runtime separately, with real installation, inference and process cleanup evidence, before including them in a distributed preview.
