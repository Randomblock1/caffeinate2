#!/usr/bin/env bash
# The drift gate of release.yml's verify job for v* tags: the libcaff in this tree must be the
# libcaff on crates.io under the same version, so the release tarball and `cargo install
# caffeinate2` build the same library code.
#
# It takes X.Y.Z from crates/libcaff/Cargo.toml, requires X.Y.Z in the crates.io index, and
# compares `cargo package --no-verify -p libcaff` with the published .crate file by file, byte for
# byte. Cargo.toml.orig, the manifest as written, stands in for Cargo.toml, cargo's normalised
# copy, which depends on the cargo that packaged it; .cargo_vcs_info.json, the commit, is skipped.
#
# Usage: scripts/check-lib-published.sh   (from any directory; needs curl and jq; reads crates.io)
set -euo pipefail

cd "$(dirname "$0")/.."

index_url=https://index.crates.io/li/bc/libcaff

meta="$(cargo metadata --locked --no-deps --format-version 1)"
version="$(jq -r '.packages[] | select(.name == "libcaff") | .version' <<<"$meta")"
target_dir="$(jq -r .target_directory <<<"$meta")"
case "$version" in
    "" | null)
        echo "check-lib-published: cannot read the version of crates/libcaff" >&2
        exit 1
        ;;
esac

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

if ! status="$(curl -sS --proto '=https' --retry 3 -o "$tmp/index" -w '%{http_code}' "$index_url")"; then
    echo "check-lib-published: cannot read $index_url" >&2
    exit 1
fi
case "$status" in
    200) ;;
    404)
        echo "check-lib-published: libcaff is not on crates.io ($index_url answers 404);" \
            "publish libcaff $version first" >&2
        exit 1
        ;;
    *)
        echo "check-lib-published: $index_url answers HTTP $status" >&2
        exit 1
        ;;
esac

entry="$(jq -c --arg v "$version" 'select(.vers == $v)' "$tmp/index")"
if [ -z "$entry" ]; then
    echo "check-lib-published: libcaff $version is not on crates.io (published:" \
        "$(jq -r .vers "$tmp/index" | paste -sd ' ' -)); push a libcaff-v$version tag first" >&2
    exit 1
fi
if [ "$(jq -r .yanked <<<"$entry")" = true ]; then
    echo "check-lib-published: libcaff $version is yanked on crates.io;" \
        "bump its version and push a libcaff-v tag first" >&2
    exit 1
fi
cksum="$(jq -r .cksum <<<"$entry")"

curl -fsSL --proto '=https' --retry 3 -o "$tmp/published.crate" \
    "https://static.crates.io/crates/libcaff/libcaff-$version.crate"
if [ "$(shasum -a 256 "$tmp/published.crate" | awk '{ print $1 }')" != "$cksum" ]; then
    echo "check-lib-published: the downloaded libcaff-$version.crate does not match the index's cksum" >&2
    exit 1
fi

cargo package --locked --no-verify -p libcaff

mkdir "$tmp/published" "$tmp/local"
tar -xzf "$tmp/published.crate" -C "$tmp/published"
tar -xzf "$target_dir/package/libcaff-$version.crate" -C "$tmp/local"

root="libcaff-$version"
# Every non-directory entry but the two skipped files, one path per line.
entries() {
    (cd "$1" && find . ! -type d ! -path "./$root/Cargo.toml" ! -path "./$root/.cargo_vcs_info.json" |
        sed 's|^\./||' | LC_ALL=C sort)
}

differ=()
while IFS= read -r line; do
    differ+=("${line:0:1} ${line:1}")
done < <(diff <(entries "$tmp/published") <(entries "$tmp/local") | sed -n 's/^\([<>]\) /\1/p')
while IFS= read -r path; do
    theirs="$tmp/published/$path" ours="$tmp/local/$path"
    if [ -L "$theirs" ] || [ -L "$ours" ] || ! cmp -s "$theirs" "$ours"; then
        differ+=("~ $path")
    fi
done < <(LC_ALL=C comm -12 <(entries "$tmp/published") <(entries "$tmp/local"))

if [ "${#differ[@]}" -gt 0 ]; then
    echo "check-lib-published: (< only on crates.io, > only in the tree, ~ different bytes):" >&2
    printf 'check-lib-published:   %s\n' "${differ[@]}" >&2
    echo "crates/libcaff differs from libcaff $version on crates.io: bump its version and push a libcaff-v tag first" >&2
    exit 1
fi
echo "check-lib-published: crates/libcaff is libcaff $version on crates.io"
