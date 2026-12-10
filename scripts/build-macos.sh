#!/usr/bin/env bash
set -euo pipefail

case "${1-}" in
    ""|--package) [[ "$#" -le 1 ]] || exit 2 ;;
    *) echo "Usage: bash scripts/build-macos.sh [--package]" >&2; exit 2 ;;
esac

if [[ "$(uname -s)" != Darwin ]]; then
    echo "Run this script from a macOS session." >&2
    exit 1
fi

build_arch="$(uname -m)"
case "$build_arch" in
    arm64) rust_target=aarch64-apple-darwin ;;
    x86_64) rust_target=x86_64-apple-darwin ;;
    *) echo "Unsupported macOS architecture: $build_arch" >&2; exit 1 ;;
esac

repo_dir="$(cd "$(dirname "$0")/.." && pwd -P)"
build_dir="$repo_dir/target/macos-dev"
bundle_name=Desktop-MCP-Share.app
bundle="$build_dir/$bundle_name"
export MACOSX_DEPLOYMENT_TARGET=14.0

cd "$repo_dir"
cargo build --locked --release --features macos --target "$rust_target" --target-dir "$build_dir/cargo"

stage="$(mktemp -d "$build_dir/build.XXXXXX")"
staged_bundle="$stage/$bundle_name"
publish_lock="$build_dir/.publish-lock"
publish_locked=false
replaced=false
installed_first=false
published=false
swap="$stage/swap-bundles"

cleanup() {
    if [[ "$publish_locked" == true ]]; then
        if [[ "$published" == false && "$replaced" == true ]]; then
            if ! "$swap" "$staged_bundle" "$bundle"; then
                printf 'Previous verified app kept at %s\n' "$staged_bundle" >&2
                rm -f "$publish_lock"
                return
            fi
        elif [[ "$published" == false && "$installed_first" == true ]]; then
            mv "$bundle" "$staged_bundle" || printf 'Verified app remains at %s\n' "$bundle" >&2
        fi
        rm -f "$publish_lock"
    fi
    rm -rf "$stage"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

share_panel="$staged_bundle/Contents/MacOS/DesktopMCPShare"
server="$staged_bundle/Contents/MacOS/linux-desktop-mcp"
mkdir -p "$staged_bundle/Contents/MacOS" "$staged_bundle/Contents/Resources"
install -m 644 LICENSE "$staged_bundle/Contents/Resources/LICENSE"
cat > "$staged_bundle/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>DesktopMCPShare</string>
    <key>CFBundleIdentifier</key>
    <string>org.desktopmcp.sharepanel</string>
    <key>CFBundleName</key>
    <string>Desktop MCP Share</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSMinimumSystemVersion</key>
    <string>14.0</string>
    <key>NSAppTransportSecurity</key>
    <dict>
        <key>NSExceptionDomains</key>
        <dict>
            <key>127.0.0.1</key>
            <dict>
                <key>NSExceptionAllowsInsecureHTTPLoads</key>
                <true/>
            </dict>
        </dict>
    </dict>
</dict>
</plist>
PLIST

xcrun --sdk macosx swiftc -parse-as-library -target "$build_arch-apple-macosx14.0" \
    -import-objc-header macos/ProcessIdentity.h \
    -O macos/LocalModelSetup.swift macos/PanelReply.swift macos/PanelReplyWriter.swift macos/SharePanel.swift \
    macos/KeyboardTakeover.swift macos/PointerActivity.swift macos/PanelState.swift \
    macos/KeyboardControl.swift macos/PointerControl.swift macos/WindowInspection.swift -o "$share_panel"
install -m 755 "$build_dir/cargo/$rust_target/release/linux-desktop-mcp" "$server"

if [[ "${1-}" == --package ]]; then
    ollama_version=0.40.17
    ollama_sha256=4b9db20d077c5a1e52fb4a6f2e6791f76ae945fd07c9b1a5647c82e927826653
    ollama_archive="$build_dir/ollama-v$ollama_version-darwin.tgz"
    verify_ollama_archive() {
        printf '%s  %s\n' "$ollama_sha256" "$1" | shasum -a 256 --check --status
    }
    if [[ ! -f "$ollama_archive" ]] || ! verify_ollama_archive "$ollama_archive"; then
        curl --fail --location --show-error --silent --retry 3 \
            "https://github.com/ollama/ollama/releases/download/v$ollama_version/ollama-darwin.tgz" \
            --output "$stage/ollama.tgz"
        if ! verify_ollama_archive "$stage/ollama.tgz"; then
            echo "Checksum mismatch for Ollama v$ollama_version." >&2
            exit 1
        fi
        mv -f "$stage/ollama.tgz" "$ollama_archive"
    fi
    runtime="$staged_bundle/Contents/Resources/Ollama"
    mkdir -p "$runtime"
    tar -xzf "$ollama_archive" -C "$runtime"
    install -m 644 macos/third-party/OLLAMA_LICENSE "$runtime/OLLAMA_LICENSE"
fi

plutil -lint "$staged_bundle/Contents/Info.plist"
codesign --force --sign - "$server"
codesign --force --sign - "$staged_bundle"
codesign --verify --deep --strict "$staged_bundle"

if [[ "${1-}" == --package ]]; then
    archive="Desktop-MCP-macOS-$build_arch.zip"
    ditto -c -k --sequesterRsrc --keepParent "$staged_bundle" "$stage/$archive"
    ditto -x -k "$stage/$archive" "$stage/extracted"
    extracted="$stage/extracted/$bundle_name"
    for executable in linux-desktop-mcp DesktopMCPShare; do
        binary="$extracted/Contents/MacOS/$executable"
        test -x "$binary"
        lipo "$binary" -verify_arch "$build_arch"
    done
    codesign --verify --deep --strict "$extracted"
    runtime="$extracted/Contents/Resources/Ollama"
    for executable in ollama llama-server; do
        test -x "$runtime/$executable"
        lipo "$runtime/$executable" -verify_arch "$build_arch"
        codesign --verify --strict --all-architectures "$runtime/$executable"
    done
    # The Metal libraries carry their upstream signatures in extended attributes.
    for metal_library in "$runtime"/mlx_metal_v*/mlx.metallib; do
        codesign --verify --strict "$metal_library"
    done
    "$runtime/ollama" --help >/dev/null
    "$runtime/llama-server" --version
fi

xcrun --sdk macosx clang -Wall -Wextra -Werror scripts/swap-macos-build.c -o "$swap"
if ! shlock -p "$$" -f "$publish_lock"; then
    printf 'Could not lock %s to publish the build.\n' "$build_dir" >&2
    exit 1
fi
publish_locked=true
if [[ -e "$bundle" || -L "$bundle" ]]; then
    "$swap" "$staged_bundle" "$bundle"
    replaced=true
else
    mv "$staged_bundle" "$bundle"
    installed_first=true
fi
if [[ "${1-}" == --package ]]; then
    mv -f "$stage/$archive" "$build_dir/"
fi
published=true

printf 'MCP server: %s\nSharing panel: %s\n' \
    "$bundle/Contents/MacOS/linux-desktop-mcp" "$bundle/Contents/MacOS/DesktopMCPShare"
if [[ "${1-}" == --package ]]; then
    printf 'Verified archive: %s\n' "$build_dir/$archive"
fi
