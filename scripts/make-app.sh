#!/usr/bin/env bash
# Assemble caffeinate2.app, the menu bar app as a bundle, from built binaries:
#   <out>/caffeinate2.app/Contents/Info.plist          LSUIElement, com.randomblock1.caffeinate2
#   <out>/caffeinate2.app/Contents/PkgInfo
#   <out>/caffeinate2.app/Contents/MacOS/caffeinate2-tray   the bundle's executable
#   <out>/caffeinate2.app/Contents/MacOS/caff, caffeinate2, caffeinate2-helper
#   <out>/caffeinate2.app/Contents/Resources/caffeinate2.icns   from the tray's cup icon
#   <out>/caffeinate2.app/Contents/Resources/completions/      caff's zsh, bash and fish completions
#   <out>/caffeinate2.app/Contents/Resources/man/man1/        caff(1), caff-status(1), ...
# All four binaries sit together in Contents/MacOS: caff and the tray find caffeinate2-helper (to
# install it) and caffeinate2-tray (for a launch agent) next to themselves. Run from the bundle,
# the tray registers itself for Start at Login with SMAppService. The bundle is signed ad hoc
# (codesign -s -), each nested binary first.
#
# CFBundleShortVersionString is the version in crates/caffeinate2/Cargo.toml (a release candidate
# of X.Y.Z says X.Y.Z, as its binaries do). Build first, the tray on its own (see check-links.sh):
#   cargo build --release --locked -p caffeinate2 -p caffeinate2-helper
#   cargo build --release --locked -p caffeinate2-tray
#
# Usage: scripts/make-app.sh [bin dir] [out dir]   (default target/release and dist; from any
#        directory; needs jq, sips, iconutil, codesign)
set -euo pipefail

cd "$(dirname "$0")/.."

bindir="${1:-target/release}"
out="${2:-dist}"

version="$(cargo metadata --locked --no-deps --format-version 1 |
    jq -r '.packages[] | select(.name == "caffeinate2") | .version')"
if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "make-app: cannot read the version of crates/caffeinate2 (got '$version')" >&2
    exit 1
fi

bins=(caffeinate2-tray caff caffeinate2 caffeinate2-helper)
for bin in "${bins[@]}"; do
    if [ ! -f "$bindir/$bin" ]; then
        echo "make-app: missing $bindir/$bin; build it first" >&2
        exit 1
    fi
done

app="$out/caffeinate2.app"
mkdir -p "$out"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
for bin in "${bins[@]}"; do
    install -m 0755 "$bindir/$bin" "$app/Contents/MacOS/$bin"
done
printf 'APPL????' >"$app/Contents/PkgInfo"

cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>caffeinate2</string>
	<key>CFBundleExecutable</key>
	<string>caffeinate2-tray</string>
	<key>CFBundleIconFile</key>
	<string>caffeinate2</string>
	<key>CFBundleIdentifier</key>
	<string>com.randomblock1.caffeinate2</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>caffeinate2</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>$version</string>
	<key>CFBundleVersion</key>
	<string>$version</string>
	<key>LSApplicationCategoryType</key>
	<string>public.app-category.utilities</string>
	<key>LSMinimumSystemVersion</key>
	<string>15.0</string>
	<key>LSUIElement</key>
	<true/>
	<key>NSHumanReadableCopyright</key>
	<string>MIT License</string>
</dict>
</plist>
EOF
plutil -lint -s "$app/Contents/Info.plist"

# The icon: the filled cup the menu bar shows, at every size an .icns holds, rendered from its SVG.
iconset="$(mktemp -d)/caffeinate2.iconset"
trap 'rm -rf "$(dirname "$iconset")"' EXIT
mkdir -p "$iconset"
svg=crates/caffeinate2-tray/icons/cup-filled.svg
for size in 16 32 128 256 512; do
    sips -s format png -z "$size" "$size" "$svg" --out "$iconset/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -s format png -z "$double" "$double" "$svg" \
        --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns -o "$app/Contents/Resources/caffeinate2.icns" "$iconset"

# Generated from caff's clap definition (xtask), so they match the binary.
cargo run --quiet --locked -p xtask -- assets "$app/Contents/Resources"

# Fixed modes whatever the umask, as the tarball carries them.
find "$app" -type d -exec chmod 0755 {} +
find "$app" -type f ! -path "$app/Contents/MacOS/*" -exec chmod 0644 {} +

# Nested code first, then the bundle, which seals Info.plist and Resources.
for bin in caff caffeinate2 caffeinate2-helper; do
    codesign --force --sign - --timestamp=none "$app/Contents/MacOS/$bin"
done
codesign --force --sign - --timestamp=none "$app"
codesign --verify --strict --deep "$app"

echo "make-app: $app ($version)"
