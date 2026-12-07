#!/usr/bin/env bash
# Keep the Objective-C runtime and AppKit out of the bins that must not load them: the normal
# dependency trees of the caffeinate2 package (caffeinate2 and caff) and of caffeinate2-helper
# may hold no objc2 crate but the C-framework bindings objc2-core-foundation and objc2-io-kit,
# and neither block2 nor dispatch2. caffeinate2-tray is the only package that may depend on
# them. scripts/check-links.sh checks the linked binaries; this checks the source of the rule.
# caffeinate2-helper, a root daemon kept small, also has no argument parser (clap) or config
# reader (toml): it reads neither a command line beyond --version nor a config file.
#
# `cargo tree -p` resolves each package's features on its own, as `cargo install` and the
# per-package release builds do. A workspace-wide build unifies the tray's features into the
# others (see scripts/check-links.sh).
#
# The caffeinate2 package links clap for caff, but the drop-in (caffeinate2) parses by hand and
# must not carry it: with a directory of release binaries, this also checks that neither the
# drop-in nor the helper holds clap or toml code. A release build (LTO) leaves a crate's source
# paths in its panic locations, so the crate is in the binary iff one of its paths is.
#
# Usage: scripts/check-deps.sh [<dir with release binaries>]   (from any directory)
#   e.g. scripts/check-deps.sh target/release
set -euo pipefail

dir="${1:+$(cd "$1" && pwd)}"

cd "$(dirname "$0")/.."

fail=0
for pkg in caffeinate2 caffeinate2-helper; do
    crates="$(cargo tree --locked -p "$pkg" -e normal --target aarch64-apple-darwin \
        --prefix none --format '{p}' | awk 'NF { print $1 }' | sort -u)"
    bad="$(grep -E '^(objc2.*|block2|dispatch2)$' <<<"$crates" |
        grep -vxE 'objc2-core-foundation|objc2-io-kit' || true)"
    if [ "$pkg" = caffeinate2-helper ]; then
        bad="$bad$(grep -E '^(clap.*|toml.*)$' <<<"$crates" || true)"
    fi
    if [ -n "$bad" ]; then
        echo "check-deps: $pkg depends on $(tr '\n' ' ' <<<"$bad")" >&2
        fail=1
    else
        echo "check-deps: $pkg ok ($(grep -c . <<<"$crates") crates)"
    fi
done

if [ -n "$dir" ]; then
    for bin in caffeinate2 caffeinate2-helper; do
        path="$dir/$bin"
        if [ ! -f "$path" ]; then
            echo "check-deps: missing $path" >&2
            fail=1
            continue
        fi
        found="$(strings -a "$path" | grep -oE '/(clap[a-z_]*|toml[a-z_]*)-[0-9][^/]*/' |
            sort -u || true)"
        if [ -n "$found" ]; then
            echo "check-deps: $bin binary contains $(tr '\n' ' ' <<<"$found")" >&2
            fail=1
        else
            echo "check-deps: $bin binary has no clap or toml"
        fi
    done
fi
exit "$fail"
