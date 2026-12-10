# Development

Build from the repository root with the Rust toolchain used by [preview CI](../.github/workflows/preview.yml). Use a regular user account for builds and launches. The preview targets Ubuntu 24.04 on `amd64` in an Xorg session. Record release verification with the [acceptance checklist](acceptance.md).

## Build and test

Install rustup using the [official setup instructions](https://rustup.rs/). Open a new terminal so `rustup` and `cargo` are on your path. To work from a source archive, extract it and open a terminal in its root. To use Git, first install it and clone the repository.

```sh
sudo apt install git
git clone https://github.com/dhayes/magic-conch.git
cd magic-conch
```

Install the preview toolchain.

```sh
rustup toolchain install 1.100.1 --profile minimal --component rustfmt --component clippy
```

### Desktop build on Ubuntu 24.04

From the repository root, install the native dependencies and build the GTK app.

```sh
sudo apt update
sudo apt install build-essential pkg-config libclang-dev libgtk-4-dev libpipewire-0.3-dev \
  libspa-0.2-dev librsvg2-common python3-gi gir1.2-gtk-3.0
cargo +1.100.1 build --locked --features desktop
```

Run the panel in a graphical login. Keep this process open and run the client from the same login in a separate terminal.

```sh
target/debug/linux-desktop-mcp --desktop-ui
```

Open **Sharing → Connect an MCP client** for a command using this build and its graphical login’s runtime directory. The installed package uses `/usr/bin/linux-desktop-mcp`. [Quick start](../README.md#quick-start)

Run the desktop test suite with `cargo +1.100.1 test --locked --features desktop`. See the [Linux workflow](../.github/workflows/linux.yml) for isolated X11, private portal, accessibility and packaging tests.

### Headless MCP build

```sh
cargo +1.100.1 build --locked
cargo +1.100.1 test --locked
```

The integration tests launch the executable, negotiate MCP sessions, and verify tool discovery, responses and shutdown. Use the [fixture registration](local-clients.md#try-the-fixture) to try the protocol without a graphical login or an Ollama service.

### Where the desktop code lives

The Rust entry point in `src/main.rs` selects the adapter, panel or diagnostic mode. The Linux panel and its Unix-socket bridge live under `src/desktop`. Native capture and input use the `src/x11` and `src/wayland` backends. The macOS panel lives in `macos/` and has its own Rust feature and build scripts. [Architecture](../ROADMAP.md#architecture-and-libraries)

## Build a Debian package

With the development dependencies above, install the packaging tools and build the app.

```sh
sudo apt install dpkg-dev desktop-file-utils appstream
RUSTUP_TOOLCHAIN=1.100.1 bash scripts/build-linux.sh
```

To also build the optional `linux-desktop-mcp-ollama` companion, install `curl` and `zstd` and run `bash scripts/build-linux.sh --package`. The companion downloads roughly 1.5 GB and checks the archive's SHA-256 before extraction. Both builds print their verified `.deb` paths under `target/linux-dev`. [Ollama release assets](https://github.com/ollama/ollama/releases/expanded_assets/v0.40.17)

The existing Linux build workflow produces development packages for Ubuntu 24.04 on amd64 and arm64. The amd64 development package also targets Mint 22. The developer preview has a narrower Ubuntu 24.04 amd64 Xorg target. Use the historical development artifacts only when you intend to test those builds. [Linux workflow runs](https://github.com/dhayes/linux-desktop-mcp/actions/workflows/linux.yml) · [Preview workflow](../.github/workflows/preview.yml)

For an existing version that contains `+ollama`, install the companion in its own `apt install` command before upgrading the app so Debian can transfer ownership of the runtime. Later app upgrades leave the companion installed. To reinstall the same version, use `sudo apt install --reinstall ./linux-desktop-mcp_VERSION_ARCH.deb` with the actual filename.

A full clone assigns app packages a revision from the commit history. Set `DESKTOP_MCP_DEB_REVISION` to an increasing positive integer when distributing packages from source archives, shallow clones, or independent branches. A build without a numbered revision gets a local timestamp and sorts below numbered revisions.

## One-frame Wayland diagnostic

Run from a terminal inside a graphical Wayland login with PipeWire and an XDG ScreenCast portal backend, such as a standard Ubuntu GNOME session. `echo "$XDG_SESSION_TYPE"` should print `wayland`. On Ubuntu, install the native build dependencies and build the optional diagnostic.

```sh
sudo apt install pkg-config libclang-dev libpipewire-0.3-dev libspa-0.2-dev
cargo build --locked --features wayland
```

Open a scratch window before capturing a frame.

```sh
target/debug/linux-desktop-mcp --capture-wayland > frame.png
```

Choose one monitor in the system's sharing prompt. The diagnostic reads one CPU-readable frame through the portal's PipeWire connection and closes the session. It prints the frame ID, node ID, portal stream ID when available, and pixel and logical sizes to stderr. The PNG goes to stdout, and the shell redirection saves it. If you cancel, the diagnostic exits with an error and emits no PNG data. The shell may leave an empty output file.

Use `--describe` to pass the captured frame to an operator-managed [Ollama service](tool-reference.md#manual-ollama-for-fixtures-and-capture-diagnostics).

```sh
target/debug/linux-desktop-mcp --capture-wayland --describe
```

This mode outputs JSON containing capture metadata and the description. It closes the capture session before contacting Ollama. The existing stdio MCP modes continue to use their fixture or disconnected state.

### Desktop checks

1. Cancel the sharing prompt. Check that the command exits with an error and emits no image.
2. Run again, approve one monitor, and open the PNG. Confirm it shows the selected display with readable text, correct colours and orientation.
3. Repeat at your usual display scale. Compare the reported pixel and logical sizes and check that each run produces a fresh frame ID. Try closing screen sharing while starting capture if your desktop offers that control.
4. With Ollama running, try `--describe` on a harmless test window and confirm the JSON refers to the selected screen.

Headless tests exercise frame conversion and PNG encoding. Qualify the portal prompt and the live stream in the target graphical session.

## One-frame X11 diagnostic

From a terminal in an X11 login such as Linux Mint Cinnamon, install
`python3-gi` and `gir1.2-gtk-3.0` if needed. Build with the optional X11
feature, list the displays, and select a monitor by its zero-based index.

```sh
cargo build --locked --features x11
target/debug/linux-desktop-mcp --list-x11-monitors
target/debug/linux-desktop-mcp --capture-x11 0 > frame.png
```

Open `frame.png` and verify it contains the chosen display. The command
writes PNG bytes to stdout and frame metadata to stderr. Add `--describe`
after the monitor index for JSON containing the local Ollama description
and metadata. Get a fresh monitor list after changing your display layout.

This diagnostic uses the permissions of your X11 login and runs only when
invoked locally.
To test just the capture helper without a Rust build, run
`/usr/bin/python3 scripts/capture-x11.py --list-monitors` or
`/usr/bin/python3 scripts/capture-x11.py --monitor 0 > frame.png`.
