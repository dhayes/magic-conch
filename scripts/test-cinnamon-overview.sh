#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
work_dir="$(mktemp -d)"
export XDG_RUNTIME_DIR="$work_dir/runtime"
cleanup() {
  if command -v fusermount3 >/dev/null; then
    fusermount3 -uz "$XDG_RUNTIME_DIR/doc" 2>/dev/null || true
  fi
  # Cinnamon helpers can finish writing caches just after the private bus closes.
  for _ in {1..10}; do
    if rm -rf -- "$work_dir" 2>/dev/null; then return 0; fi
    sleep .2
  done
  rm -rf -- "$work_dir"
}
trap cleanup EXIT
export XDG_CONFIG_HOME="$work_dir/config"
export XDG_CACHE_HOME="$work_dir/cache"
export XDG_DATA_HOME="$work_dir/data"
export GSETTINGS_BACKEND=keyfile
export LIBGL_ALWAYS_SOFTWARE=1 GSK_RENDERER=cairo
export XDG_CURRENT_DESKTOP=X-Cinnamon XDG_SESSION_TYPE=x11
export LC_ALL=C.UTF-8
export DESKTOP_MCP_TEST_BIN="${DESKTOP_MCP_TEST_BIN:-${CARGO_TARGET_DIR:-"$PWD/target"}/debug/linux-desktop-mcp}"
export DESKTOP_MCP_TEST_CINNAMON=1
umask 077
mkdir -p "$XDG_RUNTIME_DIR" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_DATA_HOME/cinnamon/extensions" "$XDG_DATA_HOME/applications"

extension=linux-desktop-mcp-overview@desktop-mcp
cp -R "cinnamon/$extension" "$XDG_DATA_HOME/cinnamon/extensions/"
gsettings set org.cinnamon enabled-extensions "['$extension']"
gsettings set org.cinnamon enabled-applets "['panel1:left:0:menu@cinnamon.org:0','panel1:left:1:grouped-window-list@cinnamon.org:1']"
gsettings set org.cinnamon panels-enabled "['1:0:bottom']"
grouped_config="$XDG_CONFIG_HOME/cinnamon/spices/grouped-window-list@cinnamon.org"
mkdir -p "$grouped_config"
# Trigger the stock thumbnail chooser by clicking the app's taskbar group.
# Cinnamon fills in all other keys from the installed applet schema.
cat > "$grouped_config/1.json" <<'EOF'
{"onclick-thumbnails":{"value":true},"sort-thumbnails":{"value":false},"vertical-thumbnails":{"value":false}}
EOF
cat > "$XDG_DATA_HOME/applications/desktop-mcp-qa-editor.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=Desktop MCP QA Editor
Exec=/usr/bin/true
StartupWMClass=DesktopMcpQaEditor
EOF

# Set DESKTOP_MCP_TEST_NEMO=1 to run the optional native file-manager case.
test_case=cinnamon_overview_opens_menu_and_restores_minimized_window_over_stdio
if [[ ${DESKTOP_MCP_TEST_NEMO:-0} == 1 ]]; then
  test_case=nemo_file_items_via_stdio
fi
if [[ -n ${DESKTOP_MCP_WORKFLOW_CASE:-} ]]; then
  test_case=desktop_workflow_benchmark
  export DESKTOP_MCP_CLIENT_HOME="$HOME" HOME="$work_dir/home"
  mkdir -p "$HOME/.config/autostart"
  if [[ ${DESKTOP_MCP_WORKFLOW_SHELL:-enabled} == disabled ]]; then
    gsettings set org.cinnamon enabled-extensions "[]"
  fi
fi
export DESKTOP_MCP_TEST_CASE="$test_case"

env -u SESSION_MANAGER dbus-run-session -- xvfb-run -a -s '-screen 0 1024x768x24 +extension GLX -nolisten tcp' bash -ec '
  export DESKTOP_MCP_XVFB_DISPLAY="$DISPLAY"
  cinnamon --x11 --sm-disable &
  cinnamon_pid="$!"
  trap "kill \"$cinnamon_pid\" 2>/dev/null || true" EXIT
  # The WM atom appears before Cinnamon finishes loading its settings. Wait
  # for RUNNING so startup cannot overwrite a fixture preference set below.
  cinnamon_running() {
    [[ "$(gdbus call --session --dest org.Cinnamon --object-path /org/Cinnamon \
        --method org.Cinnamon.GetRunState 2>/dev/null)" == "(2,)" ]]
  }
  for _ in {1..60}; do
    if cinnamon_running; then break; fi
    kill -0 "$cinnamon_pid"
    sleep .25
  done
  cinnamon_running
  if (( $# )); then
    "$@" "$DESKTOP_MCP_TEST_CASE" --ignored --nocapture
  else
    cargo test --locked --features desktop --bin linux-desktop-mcp \
      "$DESKTOP_MCP_TEST_CASE" -- --ignored --nocapture
  fi
' bash "$@"
