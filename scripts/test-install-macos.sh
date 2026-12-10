#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd -P)"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
export DESKTOP_MCP_INSTALL_DIR="$scratch/Applications"
app=Desktop-MCP-Share.app
installed="$DESKTOP_MCP_INSTALL_DIR/$app"
previous="$DESKTOP_MCP_INSTALL_DIR/.desktop-mcp-previous/$app"
command_relative=Contents/MacOS/linux-desktop-mcp

make_archive() {
    local version="$1"
    local bundle="$scratch/$version/$app"
    mkdir -p "$bundle/Contents/MacOS"
    cat > "$bundle/Contents/Info.plist" <<'PLIST'
<plist version="1.0"><dict>
    <key>CFBundleExecutable</key><string>DesktopMCPShare</string>
    <key>CFBundleIdentifier</key><string>org.desktopmcp.installerfixture</string>
    <key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
PLIST
    printf '#include <stdio.h>\nint main(void) { puts("%s"); }\n' "$version" > "$scratch/fixture.c"
    xcrun clang "$scratch/fixture.c" -o "$bundle/$command_relative"
    cp "$bundle/$command_relative" "$bundle/Contents/MacOS/DesktopMCPShare"
    codesign --force --sign - "$bundle/$command_relative"
    codesign --force --sign - "$bundle"
    ditto -c -k --sequesterRsrc --keepParent "$bundle" "$scratch/$version.zip"
}

make_archive before
make_archive after
make_archive third

installer="$repo/scripts/install-macos.sh"
bash "$installer" "$scratch/before.zip"
test "$("$installed/$command_relative")" = before

ditto -x -k "$scratch/after.zip" "$scratch/tampered"
printf 'Tampered Info.plist\n' > "$scratch/tampered/$app/Contents/Info.plist"
ditto -c -k --sequesterRsrc --keepParent "$scratch/tampered/$app" "$scratch/tampered.zip"
if bash "$installer" "$scratch/tampered.zip"; then
    printf 'The installer accepted a tampered app.\n' >&2
    exit 1
fi
test "$("$installed/$command_relative")" = before

lock="$DESKTOP_MCP_INSTALL_DIR/.desktop-mcp-install.lock"
shlock -p "$$" -f "$lock"
if bash "$installer" "$scratch/after.zip"; then
    printf 'A second installer used the same installation directory.\n' >&2
    exit 1
fi
read -r lock_owner < "$lock"
test "$lock_owner" = "$$"
test "$("$installed/$command_relative")" = before
rm "$lock"

export PACKAGING_TEST_XCRUN="$(command -v xcrun)"
export PACKAGING_TEST_DITTO="$(command -v ditto)"
export PACKAGING_TEST_SHLOCK="$(command -v shlock)"
mkdir "$scratch/bin" "$scratch/retry-bin"
# Force the first acquisition to fail after SIGKILL regardless of whether
# the real lock and its replacement would have shared a timestamp second.
cat > "$scratch/retry-bin/shlock" <<'BASH'
#!/usr/bin/env bash
set -euo pipefail
if [[ -n "${SHLOCK_RETRY_MARKER:-}" && ! -e "$SHLOCK_RETRY_MARKER" ]]; then
    touch "$SHLOCK_RETRY_MARKER"
    exit 1
fi
exec "$PACKAGING_TEST_SHLOCK" "$@"
BASH
cat > "$scratch/bin/ditto" <<'BASH'
#!/usr/bin/env bash
set -euo pipefail
"$PACKAGING_TEST_DITTO" "$@"
if [[ "$1" == -x && "$INSTALL_INTERRUPTION" == after-extraction ]]; then
    kill -TERM "$PPID"
fi
BASH
# Wrap the compiled helper so the real filesystem exchange can be interrupted
# deterministically while running the normal installer.
cat > "$scratch/bin/xcrun" <<'BASH'
#!/usr/bin/env bash
set -euo pipefail
"$PACKAGING_TEST_XCRUN" "$@"
output="${!#}"
mv "$output" "$output.real"
cat > "$output" <<'WRAPPER'
#!/usr/bin/env bash
set -euo pipefail
destination="${!#}"
installed="$DESKTOP_MCP_INSTALL_DIR/Desktop-MCP-Share.app"
phase=backup
if [[ "$destination" == "$installed" ]]; then
    phase=publication
fi
if [[ "$INSTALL_INTERRUPTION" == "before-$phase" ]]; then
    kill -TERM "$PPID"
    exit 0
fi
"$0.real" "$@"
if [[ "$INSTALL_INTERRUPTION" == "after-$phase" ]]; then
    kill -"${INSTALL_SIGNAL:-TERM}" "$PPID"
fi
WRAPPER
chmod +x "$output"
BASH
chmod +x "$scratch/bin/"{ditto,xcrun} "$scratch/retry-bin/shlock"

for point in after-extraction before-publication after-publication before-backup after-backup; do
    for recovery in rollback retry; do
        bash "$installer" "$scratch/before.zip" >/dev/null
        bash "$installer" "$scratch/after.zip" >/dev/null
        test "$("$previous/$command_relative")" = before
        signal=TERM
        expected_status=143
        if [[ "$point/$recovery" == after-publication/retry ]]; then
            signal=KILL
            expected_status=137
        fi
        status=0
        PATH="$scratch/bin:$PATH" INSTALL_SIGNAL="$signal" INSTALL_INTERRUPTION="$point" \
            bash "$installer" "$scratch/third.zip" || status=$?
        test "$status" = "$expected_status"
        case "$point" in
            after-extraction|before-publication) current=after; predecessor=before ;;
            *) current=third; predecessor=after ;;
        esac
        test "$("$installed/$command_relative")" = "$current"
        codesign --verify --deep --strict "$installed"
        if [[ "$recovery" == rollback ]]; then
            bash "$installer" --rollback >/dev/null
            test "$("$installed/$command_relative")" = "$predecessor"
            test "$("$previous/$command_relative")" = "$current"
        else
            if [[ "$signal" == KILL ]]; then
                test -f "$lock"
                SHLOCK_RETRY_MARKER="$scratch/shlock-retry" PATH="$scratch/retry-bin:$PATH" \
                    bash "$installer" "$scratch/third.zip" >/dev/null
                test -f "$scratch/shlock-retry"
            else
                bash "$installer" "$scratch/third.zip" >/dev/null
            fi
            test "$("$installed/$command_relative")" = third
            test "$("$previous/$command_relative")" = after
        fi
        codesign --verify --deep --strict "$previous"
        test ! -e "$lock"
        test ! -e "$DESKTOP_MCP_INSTALL_DIR/.desktop-mcp-pending-upgrade"
    done
done

bash "$installer" "$scratch/third.zip" >/dev/null
test "$("$installed/$command_relative")" = third
test "$("$previous/$command_relative")" = after
