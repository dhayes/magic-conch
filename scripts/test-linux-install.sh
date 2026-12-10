#!/usr/bin/env bash
# Run as root in a disposable Ubuntu 24.04 environment.
set -euo pipefail

if [[ $# != 1 && $# != 2 && $# != 4 ]]; then
    printf 'Usage: %s APP.deb [UPGRADE.deb [COMPANION.deb BUNDLED_APP.deb]]\n' "$0" >&2
    exit 2
fi
if [[ $EUID != 0 ]] || dpkg-query -W -f='${db:Status-Status}\n' linux-desktop-mcp 2>/dev/null | grep -Fx installed; then
    printf 'Use a clean, disposable Ubuntu 24.04 environment as root.\n' >&2
    exit 1
fi
script_dir="$(cd "$(dirname "$0")" && pwd -P)"
export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends xvfb xauth dbus-x11 openbox wmctrl python3 libglib2.0-bin

install_deb() {
    local deb
    deb=$(realpath -e "$1")
    apt-get install -y --no-install-recommends "$deb"
}

install_app() {
    local deb=$1 version notices
    test "$(dpkg-deb -f "$deb" Package)" = linux-desktop-mcp
    test "$(dpkg-deb -f "$deb" Architecture)" = "$(dpkg --print-architecture)"
    install_deb "$deb"
    version=$(dpkg-deb -f "$deb" Version)
    test "$(dpkg-query -W -f='${Version}' linux-desktop-mcp)" = "$version"
    test "$(/usr/bin/linux-desktop-mcp --version)" = "linux-desktop-mcp $version"
    test -s /usr/share/doc/linux-desktop-mcp/copyright
    test -s /usr/share/icons/hicolor/scalable/apps/io.github.dhayes.LinuxDesktopMcp.svg
    test -s /usr/share/metainfo/io.github.dhayes.LinuxDesktopMcp.metainfo.xml
    notices="$(dirname "$deb")/THIRD-PARTY-NOTICES"
    if [[ -f "$notices" ]]; then
        cmp "$notices" /usr/share/doc/linux-desktop-mcp/THIRD-PARTY-NOTICES
    fi
}

if [[ $# == 4 ]]; then
    install_deb "$3"
fi
install_app "$1"
useradd -m desktop-check
runtime=$(mktemp -d)
chown desktop-check "$runtime"

run_panel_check() {
    runuser -u desktop-check -- env XDG_RUNTIME_DIR="$runtime" XDG_SESSION_TYPE=x11 GSETTINGS_BACKEND=memory \
        PACKAGING_UPGRADE_SIGNAL="${1-}" \
        dbus-run-session -- xvfb-run -a -s '-screen 0 1024x768x24 -nolisten tcp' bash -eu -c '
            openbox >"$XDG_RUNTIME_DIR/wm.log" 2>&1 &
            timeout 125 python3 "$1"
        ' installed-panel "$script_dir/test-installed-panel.py"
}

if [[ $# == 1 ]]; then
    test ! -e /usr/lib/linux-desktop-mcp/ollama
    run_panel_check
else
    run_panel_check "$runtime/panel.upgraded" &
    panel_check=$!
    trap 'kill "$panel_check" 2>/dev/null || true' EXIT
    timeout 45 bash -c 'until test -f "$1/panel.ready"; do sleep .1; done' bash "$runtime"
    install_app "$2"
    touch "$runtime/panel.upgraded"
    wait "$panel_check"
    trap - EXIT
fi

if [[ $# == 4 ]]; then
    install_app "$4"
    runuser -u desktop-check -- python3 "$script_dir/test-installed-panel.py" --ollama
fi
apt-get remove -y linux-desktop-mcp
test ! -e /usr/bin/linux-desktop-mcp
test ! -e /usr/share/applications/io.github.dhayes.LinuxDesktopMcp.desktop
test ! -e /usr/share/icons/hicolor/scalable/apps/io.github.dhayes.LinuxDesktopMcp.svg
test ! -e /usr/share/metainfo/io.github.dhayes.LinuxDesktopMcp.metainfo.xml
if [[ $# == 4 ]]; then
    test -x /usr/lib/linux-desktop-mcp/ollama/bin/ollama
    apt-get remove -y linux-desktop-mcp-ollama
    test ! -e /usr/lib/linux-desktop-mcp/ollama/bin/ollama
fi
