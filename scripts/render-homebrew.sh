#!/usr/bin/env bash
# Render the Homebrew formula and cask for one release, laid out as the tap holds them:
#   <out>/Formula/caffeinate2.rb      the CLI: caffeinate2, caff, the helper (libexec),
#                                     completions and man pages
#   <out>/Casks/caffeinate2-app.rb    caffeinate2.app, the menu bar app
# Both install from the one release tarball, caffeinate2-v<version>-aarch64-apple-darwin.tar.gz
# (scripts/package-release.sh), so they share its sha256. Fails if a placeholder is left or a
# rendered file is not valid Ruby (when ruby is on PATH).
#
# Usage: scripts/render-homebrew.sh <X.Y.Z> <sha256 | file.sha256> <out dir>   (from any directory)
set -euo pipefail

version="${1:?usage: render-homebrew.sh <X.Y.Z> <sha256 | file.sha256> <out dir>}"
sha256="${2:?usage: render-homebrew.sh <X.Y.Z> <sha256 | file.sha256> <out dir>}"
out="${3:?usage: render-homebrew.sh <X.Y.Z> <sha256 | file.sha256> <out dir>}"

here="$(cd "$(dirname "$0")/.." && pwd)"

# Only a release is rendered; candidates (X.Y.Z-rc.N) never reach the tap.
if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "render-homebrew: $version is not X.Y.Z" >&2
    exit 1
fi
if [ -f "$sha256" ]; then
    sha256="$(awk '{ print $1; exit }' "$sha256")"
fi
if ! [[ "$sha256" =~ ^[0-9a-f]{64}$ ]]; then
    echo "render-homebrew: '$sha256' is not a sha256" >&2
    exit 1
fi

render() {
    local template="$1" dest="$2"
    mkdir -p "$(dirname "$dest")"
    sed -e "s/@VERSION@/$version/g" -e "s/@SHA256@/$sha256/g" "$template" >"$dest"
    if grep -n '@[A-Z0-9_]*@' "$dest"; then
        echo "render-homebrew: $dest has a placeholder left" >&2
        exit 1
    fi
    if command -v ruby >/dev/null; then
        ruby -c "$dest" >/dev/null
    fi
    echo "render-homebrew: $dest"
}

render "$here/packaging/homebrew/caffeinate2.rb.in" "$out/Formula/caffeinate2.rb"
render "$here/packaging/homebrew/caffeinate2-app.rb.in" "$out/Casks/caffeinate2-app.rb"
