#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd -P)"
scratch="$(mktemp -d)"
as_root=()
if ((EUID != 0)); then
    as_root=(sudo -n)
fi

cleanup() {
    "${as_root[@]}" rm -rf "$scratch/lean-root" "$scratch/legacy-root"
    rm -rf "$scratch"
}
trap cleanup EXIT
export PACKAGING_TEST_DIR="$scratch"
mkdir -p "$scratch/project"/{scripts,src,macos/third-party,target/linux-dev} "$scratch/bin" "$scratch/runtime/bin"
cp "$repo/scripts/"{build-linux.sh,linux-deb-preinst} "$scratch/project/scripts/"
cp -R "$repo/assets" "$repo/cinnamon" "$repo/packaging" "$scratch/project/"
cp "$repo/LICENSE" "$scratch/project/"
cp "$repo/macos/third-party/OLLAMA_LICENSE" "$scratch/project/macos/third-party/"
cd "$scratch/project"

# Compile a small executable through the regular build path. The runtime
# fixture avoids downloading upstream Ollama in every pull request.
cat > Cargo.toml <<'TOML'
[package]
name = "linux-desktop-mcp"
version = "1.0.0-alpha.1"
edition = "2021"

[features]
desktop = []
TOML
cat > src/main.rs <<'RUST'
fn main() {
    println!("linux-desktop-mcp {}", env!("DESKTOP_MCP_DEB_VERSION"));
}
RUST
cargo generate-lockfile --offline
printf 'Third-party notices fixture\n' > packaging/linux/THIRD-PARTY-NOTICES
printf '#!/bin/sh\nexit 0\n' > "$scratch/runtime/bin/ollama"
chmod +x "$scratch/runtime/bin/ollama"
architecture="$(dpkg --print-architecture)"
archive="target/linux-dev/ollama-v0.40.17-$architecture.tar.zst"
tar --zstd -cf "$archive" -C "$scratch/runtime" .
checksum="$(sha256sum "$archive")"
sed -i -E "s/ollama_sha256=[0-9a-f]{64}/ollama_sha256=${checksum%% *}/" scripts/build-linux.sh

wait_for() {
    # A cold Cargo invocation on a hosted runner can take more than 20 seconds.
    local deadline=$((SECONDS + 60))
    while ((SECONDS < deadline)); do
        [[ ! -e "$1" ]] || return 0
        sleep .05
    done
    printf 'Timed out waiting for %s\n' "$1" >&2
    return 1
}
export -f wait_for
cat > "$scratch/bin/install" <<'BASH'
#!/usr/bin/env bash
set -euo pipefail
if [[ "${DESKTOP_MCP_DEB_REVISION-}" == 1 && "$*" == *"/cargo/release/linux-desktop-mcp "* ]]; then
    touch "$PACKAGING_TEST_DIR/first-copy"
    wait_for "$PACKAGING_TEST_DIR/second-lock-blocked"
fi
exec /usr/bin/install "$@"
BASH
cat > "$scratch/bin/flock" <<'BASH'
#!/usr/bin/env bash
set -euo pipefail
if [[ "${DESKTOP_MCP_DEB_REVISION-}" == 2 && ! -e "$PACKAGING_TEST_DIR/second-lock-blocked" ]]; then
    if /usr/bin/flock -n "$@"; then
        printf 'The second build acquired the lock before the first staged its executable.\n' >&2
        exit 1
    fi
    touch "$PACKAGING_TEST_DIR/second-lock-blocked"
fi
exec /usr/bin/flock "$@"
BASH
chmod +x "$scratch/bin/"{flock,install}
export PATH="$scratch/bin:$PATH"
export SOURCE_DATE_EPOCH=1767225600
DESKTOP_MCP_DEB_REVISION=1 bash scripts/build-linux.sh &
first=$!
wait_for "$scratch/first-copy"
DESKTOP_MCP_DEB_REVISION=2 bash scripts/build-linux.sh --package
wait "$first"

version=1.0.0~alpha.1
deb1="$(realpath "target/linux-dev/linux-desktop-mcp_$version+rev1_$architecture.deb")"
deb2="$(realpath "target/linux-dev/linux-desktop-mcp_$version+rev2_$architecture.deb")"
companion="$(realpath "target/linux-dev/linux-desktop-mcp-ollama_0.40.17-1_$architecture.deb")"
dpkg --compare-versions "$(dpkg-deb -f "$deb1" Version)" lt "$(dpkg-deb -f "$deb2" Version)"
dpkg --compare-versions "$(dpkg-deb -f "$deb2" Version)" lt 1.0.0
cp "$deb2" "$scratch/first-rev2.deb"
DESKTOP_MCP_DEB_REVISION=2 bash scripts/build-linux.sh
cmp "$scratch/first-rev2.deb" "$deb2"
runtime_path="usr/lib/linux-desktop-mcp/ollama"
app_id=io.github.dhayes.LinuxDesktopMcp
dpkg-deb --extract "$companion" "$scratch/runtime-payload"
for deb in "$deb1" "$deb2"; do
    dpkg-deb --extract "$deb" "$scratch/app-payload"
    version="$(dpkg-deb -f "$deb" Version)"
    test "$("$scratch/app-payload/usr/bin/linux-desktop-mcp" --version)" = "linux-desktop-mcp $version"
    test ! -e "$scratch/app-payload/$runtime_path"
    cmp "$repo/assets/$app_id.svg" "$scratch/app-payload/usr/share/icons/hicolor/scalable/apps/$app_id.svg"
    extension=linux-desktop-mcp-overview@desktop-mcp
    for file in metadata.json extension.js; do
        cmp "$repo/cinnamon/$extension/$file" "$scratch/app-payload/usr/share/cinnamon/extensions/$extension/$file"
    done
    cmp "$repo/packaging/linux/$app_id.desktop" "$scratch/app-payload/usr/share/applications/$app_id.desktop"
    cmp "$repo/packaging/linux/$app_id.metainfo.xml" "$scratch/app-payload/usr/share/metainfo/$app_id.metainfo.xml"
    cmp packaging/linux/THIRD-PARTY-NOTICES "$scratch/app-payload/usr/share/doc/linux-desktop-mcp/THIRD-PARTY-NOTICES"
done

dpkg_in_root() {
    "${as_root[@]}" dpkg --root="$root" --log="$root/dpkg.log" --force-depends --force-script-chrootless "$@"
}

root="$scratch/lean-root"
mkdir -p "$root"
dpkg_in_root --install "$deb1"
test ! -e "$root/$runtime_path"
dpkg_in_root --install "$companion"
dpkg_in_root --install "$deb2"
"$root/$runtime_path/bin/ollama" --help

# Re-create the old combined layout and version with the same package name.
# A failed app-only upgrade must leave the working bundled runtime in place.
legacy="$scratch/legacy.deb"
dpkg-deb --raw-extract "$deb1" "$scratch/legacy"
rm "$scratch/legacy/DEBIAN/preinst"
sed -i 's/^Version: .*/&+ollama0.40.17/' "$scratch/legacy/DEBIAN/control"
cp -a "$scratch/runtime-payload/$runtime_path" "$scratch/legacy/${runtime_path%/*}/"
dpkg-deb --root-owner-group --build "$scratch/legacy" "$legacy"
root="$scratch/legacy-root"
mkdir -p "$root"
dpkg_in_root --install "$legacy"
if dpkg_in_root --install "$deb2" >"$scratch/rejected-upgrade.log" 2>&1; then
    printf 'The legacy app upgrade should have required the companion package.\n' >&2
    exit 1
fi
grep -F 'Install linux-desktop-mcp-ollama first' "$scratch/rejected-upgrade.log"
test "$("$root/usr/bin/linux-desktop-mcp" --version)" = 'linux-desktop-mcp 1.0.0~alpha.1+rev1'
test "$(dpkg-query --admindir="$root/var/lib/dpkg" -W -f='${Version}' linux-desktop-mcp)" = '1.0.0~alpha.1+rev1+ollama0.40.17'
"$root/$runtime_path/bin/ollama" --help
dpkg_in_root --install "$companion"
dpkg_in_root --install "$deb2"
"$root/$runtime_path/bin/ollama" --help
dpkg_in_root --remove linux-desktop-mcp
"$root/$runtime_path/bin/ollama" --help
dpkg_in_root --remove linux-desktop-mcp-ollama
test ! -e "$root/$runtime_path/bin/ollama"
