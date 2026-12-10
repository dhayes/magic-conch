#!/usr/bin/env bash
set -euo pipefail

if [[ "$#" != 1 || -z "$1" ]]; then
    printf 'Usage: bash scripts/install-macos.sh ARCHIVE.zip | --rollback\n' >&2
    exit 2
fi

if [[ "$(uname -s)" != Darwin ]]; then
    printf 'Run this script from a macOS session.\n' >&2
    exit 1
fi

script_dir="$(cd "$(dirname "$0")" && pwd -P)"
install_dir="${DESKTOP_MCP_INSTALL_DIR:-$HOME/Applications}"
app=Desktop-MCP-Share.app
installed="$install_dir/$app"
previous_dir="$install_dir/.desktop-mcp-previous"
previous="$previous_dir/$app"
pending="$install_dir/.desktop-mcp-pending-upgrade"
lock="$install_dir/.desktop-mcp-install.lock"
stage=""

mkdir -p "$install_dir"
if ! shlock -p "$$" -f "$lock"; then
    # shlock compares whole-second change times. A stale lock created this
    # second can be reclaimed on the next.
    sleep 1
    if ! shlock -p "$$" -f "$lock"; then
        printf 'Another Desktop MCP installer is using %s.\n' "$install_dir" >&2
        exit 1
    fi
fi

cleanup() {
    if [[ -n "$stage" ]]; then
        rm -rf "$stage"
    fi
    rm -f "$lock"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

stage="$(mktemp -d "$install_dir/.desktop-mcp-install.XXXXXX")"
swap="$stage/swap-bundles"
xcrun --sdk macosx clang -Wall -Wextra -Werror "$script_dir/swap-macos-build.c" -o "$swap"

verify_app() {
    local bundle="$1"
    local executable binary
    for executable in DesktopMCPShare linux-desktop-mcp; do
        binary="$bundle/Contents/MacOS/$executable"
        test -x "$binary" || return 1
        lipo "$binary" -verify_arch "$(uname -m)" || return 1
    done
    codesign --verify --deep --strict "$bundle"
}

publish() {
    if [[ -e "$2" || -L "$2" ]]; then
        "$swap" "$1" "$2"
    else
        "$swap" --first-install "$1" "$2"
    fi
}

bundle_id() {
    stat -f '%d:%i' "$1"
}

# After the app exchange the old install occupies the candidate's slot until
# it is published as the backup. Directory identities survive both exchanges.
finish_pending_upgrade() {
    [[ -d "$pending" ]] || return 0
    local old new current retired
    read -r old new < "$pending/identities"
    current="$(bundle_id "$installed")"
    if [[ "$current" == "$new" ]]; then
        if [[ -d "$pending/$app" && "$(bundle_id "$pending/$app")" == "$old" ]]; then
            mkdir -p "$previous_dir"
            publish "$pending/$app" "$previous"
        elif [[ ! -d "$previous" || "$(bundle_id "$previous")" != "$old" ]]; then
            printf 'Could not identify the previous app for the interrupted upgrade.\n' >&2
            return 1
        fi
    elif [[ "$current" != "$old" ]]; then
        printf 'The installed app changed outside the interrupted upgrade.\n' >&2
        return 1
    fi
    # Retire the whole transaction atomically before deleting its contents.
    retired="$(mktemp -d "$stage/retired.XXXXXX")"
    mv "$pending" "$retired/transaction"
}

finish_pending_upgrade
if [[ "$1" == --rollback ]]; then
    if [[ ! -d "$previous" ]]; then
        printf 'No previous app at %s.\n' "$previous" >&2
        exit 1
    fi
    verify_app "$previous"
    publish "$previous" "$installed"
else
    ditto -x -k "$1" "$stage/extracted"
    candidate="$stage/extracted/$app"
    verify_app "$candidate"

    if [[ ! -e "$installed" && ! -L "$installed" ]]; then
        publish "$candidate" "$installed"
    # A verified app's signed main executable seals its nested code and
    # resources. Reinstalling the same build must preserve its predecessor.
    elif ! cmp -s "$candidate/Contents/MacOS/DesktopMCPShare" "$installed/Contents/MacOS/DesktopMCPShare" ||
        ! verify_app "$installed"; then
        mkdir "$stage/transaction"
        mv "$candidate" "$stage/transaction/$app"
        old="$(bundle_id "$installed")"
        new="$(bundle_id "$stage/transaction/$app")"
        printf '%s %s\n' "$old" "$new" > "$stage/transaction/identities"
        mv "$stage/transaction" "$pending"
        publish "$pending/$app" "$installed"
        finish_pending_upgrade
    fi
fi

printf 'Installed app: %s\n' "$installed"
if [[ -d "$previous" ]]; then
    printf 'Previous app: %s\n' "$previous"
fi
