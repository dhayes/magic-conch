#!/usr/bin/env bash
set -euo pipefail

case "${1-}" in
    ""|--package) [[ "$#" -le 1 ]] || exit 2 ;;
    *) echo "Usage: bash scripts/build-linux.sh [--package]" >&2; exit 2 ;;
esac

if [[ "$(uname -s)" != Linux ]]; then
    echo 'Build the package on Ubuntu 24.04 or Linux Mint 22.' >&2
    exit 1
fi
architecture=$(dpkg --print-architecture)
case "$architecture" in
    amd64) ollama_sha256=1df9d6228bac5a22e420b242708c0d10e5b886db97bab99d446a41760f4e79af ;;
    arm64) ollama_sha256=0ec632480057cef6300459d1fa7dbbb3fc188b9a7d56cd0b0a72d05927d90ecc ;;
    *) echo "Unsupported Linux architecture: $architecture" >&2; exit 1 ;;
esac

repo_dir="$(cd "$(dirname "$0")/.." && pwd -P)"
build_dir="$repo_dir/target/linux-dev"
package_name=linux-desktop-mcp
app_id=io.github.dhayes.LinuxDesktopMcp
cd "$repo_dir"
package_id=$(cargo pkgid --locked)
version=${package_id##*#}
version=${version##*@}
if [[ ! "$version" =~ ^[0-9][0-9A-Za-z.+~:-]*$ ]]; then
    echo 'Could not determine the package version.' >&2
    exit 1
fi
# Debian's tilde sorts the prerelease before the corresponding final version.
semver_without_metadata=${version%%+*}
if [[ "$semver_without_metadata" == *-* ]]; then
    version=${version/-/\~}
fi
if [[ -n "${SOURCE_DATE_EPOCH-}" && ! "$SOURCE_DATE_EPOCH" =~ ^[0-9]+$ ]]; then
    echo 'Expected SOURCE_DATE_EPOCH in whole seconds since the Unix epoch.' >&2
    exit 1
fi

# On main, every descendant commit has a strictly greater reachable-commit count.
# A full clone makes this stable across machines and repeat builds of the same commit.
revision=${DESKTOP_MCP_DEB_REVISION-}
if [[ -z "$revision" ]] && [[ "$(git rev-parse --show-toplevel 2>/dev/null || true)" == "$repo_dir" ]] &&
    [[ "$(git rev-parse --is-shallow-repository)" == false ]]; then
    revision=$(git rev-list --count HEAD)
fi
if [[ -n "$revision" ]]; then
    [[ "$revision" =~ ^[1-9][0-9]*$ ]] || { echo 'Expected a positive decimal Debian revision.' >&2; exit 1; }
    version="$version+rev$revision"
else
    # Source archives have no ordering within the upstream history. Distinguish
    # local builds while keeping them below the first numbered release revision.
    version="$version+rev0.local$(date -u +%Y%m%d%H%M%S%N)"
fi
dpkg --validate-version "$version"

mkdir -p "$build_dir"
stage="$(mktemp -d "$build_dir/build.XXXXXX")"
trap 'rm -rf -- "$stage"' EXIT
build_deb() {
    local payload=$1 output=$2
    if [[ -n "${SOURCE_DATE_EPOCH-}" ]]; then
        find "$payload" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +
    fi
    dpkg-deb --root-owner-group --threads-max=2 -Zzstd -z3 --build "$payload" "$output"
}
package="$stage/package"
app_dir="$package/usr/lib/$package_name"
binary="$app_dir/$package_name"
launcher="usr/share/applications/$app_id.desktop"
metainfo="usr/share/metainfo/$app_id.metainfo.xml"
icon="usr/share/icons/hicolor/scalable/apps/$app_id.svg"
# Cargo releases its lock before returning. Hold a separate lock until this
# invocation has copied the executable into its private staging directory.
(
    flock 9
    DESKTOP_MCP_DEB_VERSION="$version" cargo build --locked --release --features desktop --target-dir "$build_dir/cargo"
    install -Dm755 "$build_dir/cargo/release/$package_name" "$binary"
) 9>>"$build_dir/.cargo-build.lock"
test "$("$binary" --version)" = "$package_name $version"
install -d "$package/usr/bin" "$package/DEBIAN" "$stage/debian"
extension_id=linux-desktop-mcp-overview@desktop-mcp
extension_dir="usr/share/cinnamon/extensions/$extension_id"
for file in metadata.json extension.js; do
    install -Dm644 "cinnamon/$extension_id/$file" "$package/$extension_dir/$file"
done
install -Dm644 LICENSE "$package/usr/share/doc/$package_name/copyright"
if [[ -f packaging/linux/THIRD-PARTY-NOTICES ]]; then
    install -Dm644 packaging/linux/THIRD-PARTY-NOTICES \
        "$package/usr/share/doc/$package_name/THIRD-PARTY-NOTICES"
fi
install -Dm644 "packaging/linux/$app_id.desktop" "$package/$launcher"
install -Dm644 "packaging/linux/$app_id.metainfo.xml" "$package/$metainfo"
install -Dm644 "assets/$app_id.svg" "$package/$icon"
ln -s "../lib/$package_name/$package_name" "$package/usr/bin/$package_name"

printf 'Source: %s\n\nPackage: %s\nArchitecture: any\n' \
    "$package_name" "$package_name" > "$stage/debian/control"
dependencies=$(cd "$stage" && dpkg-shlibdeps -O -e"$binary")
dependencies=${dependencies#shlibs:Depends=}
test -n "$dependencies"

cat > "$package/DEBIAN/control" <<CONTROL
Package: $package_name
Version: $version
Architecture: $architecture
Section: utils
Priority: optional
Maintainer: Linux Desktop MCP maintainers
Installed-Size: $(du --apparent-size -sk "$package" | cut -f1)
Homepage: https://github.com/dhayes/linux-desktop-mcp
Depends: $dependencies, python3-gi, gir1.2-gtk-3.0, librsvg2-common
Recommends: xdg-desktop-portal
Description: Share a Linux display with a local MCP client
 A GTK sharing panel and a local MCP server for Wayland and X11.
CONTROL
install -m 755 scripts/linux-deb-preinst "$package/DEBIAN/preinst"

output="${package_name}_${version}_${architecture}.deb"
build_deb "$package" "$stage/$output"
test "$(dpkg-deb -f "$stage/$output" Version)" = "$version"
dpkg-deb --extract "$stage/$output" "$stage/extracted"
test "$("$stage/extracted/usr/bin/$package_name" --version)" = "$package_name $version"
cmp "assets/$app_id.svg" "$stage/extracted/$icon"
if command -v desktop-file-validate >/dev/null; then
    desktop-file-validate "$stage/extracted/$launcher"
fi
if command -v appstreamcli >/dev/null; then
    appstreamcli validate-tree --no-net "$stage/extracted"
fi

if [[ "${1-}" == --package ]]; then
    ollama_version=0.40.17
    runtime_version="$ollama_version-1"
    asset="ollama-linux-$architecture.tar.zst"
    archive="$build_dir/ollama-v$ollama_version-$architecture.tar.zst"
    verify_ollama() {
        printf '%s  %s\n' "$ollama_sha256" "$1" | sha256sum --check --status
    }
    if [[ ! -f "$archive" ]] || ! verify_ollama "$archive"; then
        curl --fail --location --show-error --silent --retry 3 \
            "https://github.com/ollama/ollama/releases/download/v$ollama_version/$asset" \
            --output "$stage/$asset"
        if ! verify_ollama "$stage/$asset"; then
            echo "Checksum mismatch for Ollama v$ollama_version ($architecture)." >&2
            exit 1
        fi
        mv -f "$stage/$asset" "$archive"
    fi
    runtime_name="$package_name-ollama"
    runtime_package="$stage/runtime"
    runtime_path="usr/lib/$package_name/ollama"
    mkdir -p "$runtime_package/$runtime_path" "$runtime_package/DEBIAN"
    tar --zstd -xf "$archive" -C "$runtime_package/$runtime_path" --no-same-owner
    install -Dm644 macos/third-party/OLLAMA_LICENSE \
        "$runtime_package/usr/share/doc/$runtime_name/OLLAMA_LICENSE"
    # Older +ollama app builds own the same runtime files. Keep them usable
    # during the one-time transfer of ownership by allowing co-installation.
    cat > "$runtime_package/DEBIAN/control" <<CONTROL
Package: $runtime_name
Version: $runtime_version
Architecture: $architecture
Section: utils
Priority: optional
Maintainer: Linux Desktop MCP maintainers
Replaces: $package_name
Description: Private Ollama runtime for Linux Desktop MCP
 Provides the local runtime used for screen descriptions and action previews.
CONTROL
    runtime_output="${runtime_name}_${runtime_version}_${architecture}.deb"
    build_deb "$runtime_package" "$stage/$runtime_output"
    dpkg-deb --extract "$stage/$runtime_output" "$stage/extracted"
    "$stage/extracted/$runtime_path/bin/ollama" --help >/dev/null
    mv -f "$stage/$runtime_output" "$build_dir/$runtime_output"
    printf 'Verified Ollama companion package: %s\n' "$build_dir/$runtime_output"
fi
mv -f "$stage/$output" "$build_dir/$output"
printf 'Verified package: %s\n' "$build_dir/$output"
