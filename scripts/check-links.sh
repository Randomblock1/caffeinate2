#!/usr/bin/env bash
# Check the link split: caffeinate2, caff and caffeinate2-helper must not load
# AppKit, Foundation or libobjc (Apple TN2083 for the root helper), and
# caffeinate2-tray must load AppKit.
#
# Build the tray in its own cargo invocation. One invocation unifies features
# across the packages it builds, and the tray's AppKit crates turn on
# objc2-core-foundation's `objc2` feature, which links libobjc and Foundation
# into every binary that uses objc2-core-foundation:
#   cargo build --locked -p caffeinate2 -p caffeinate2-helper
#   cargo build --locked -p caffeinate2-tray
#
# Usage: scripts/check-links.sh <dir with the four binaries>
#   e.g. scripts/check-links.sh target/debug
set -euo pipefail

dir="${1:?usage: check-links.sh <dir with the four binaries>}"
fail=0

libs() {
    # otool -L prints the binary's own path first; the rest are its load commands.
    otool -L "$1" | tail -n +2
}

for bin in caffeinate2 caff caffeinate2-helper; do
    path="$dir/$bin"
    if [ ! -f "$path" ]; then
        echo "check-links: missing $path" >&2
        fail=1
        continue
    fi
    # The leading slash keeps CoreFoundation.framework, which they may load, out of the match.
    if bad="$(libs "$path" | grep -E '/(AppKit|Foundation)\.framework/|/libobjc\.' )"; then
        echo "check-links: $bin must not load AppKit, Foundation or libobjc:" >&2
        echo "$bad" >&2
        fail=1
    else
        echo "check-links: $bin ok"
    fi
done

tray="$dir/caffeinate2-tray"
if [ ! -f "$tray" ]; then
    echo "check-links: missing $tray" >&2
    fail=1
elif grep -q '/AppKit\.framework/' <<<"$(libs "$tray")"; then
    echo "check-links: caffeinate2-tray ok"
else
    echo "check-links: caffeinate2-tray does not load AppKit.framework" >&2
    fail=1
fi

exit "$fail"
