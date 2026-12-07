#!/usr/bin/env bash
# Fail when the set of .rs files under crates/ (src, tests, examples and build scripts) that opt
# into unsafe code with an `allow(unsafe_code …)` or `expect(unsafe_code …)` attribute, outside
# comments and literals, differs
# from crates/unsafe-allowlist.txt, or when that list is not in C-locale order.
#
# Usage: scripts/check-unsafe.sh   (from any directory; needs perl)
set -euo pipefail

crates="$(cd "$(dirname "$0")/../crates" && pwd)"
cd "$crates"

export LC_ALL=C
listed="$(grep -v -e '^#' -e '^[[:space:]]*$' unsafe-allowlist.txt)"
if [ "$listed" != "$(printf '%s\n' "$listed" | sort -u)" ]; then
    echo "check-unsafe: crates/unsafe-allowlist.txt is not sorted or has duplicates;" \
        "order its paths with LC_ALL=C sort -u" >&2
    exit 1
fi

# The whole file is one string, so an attribute that rustfmt splits over lines still matches.
# Comments, string literals and char literals are blanked first, in one left-to-right pass, so
# that the attribute quoted in a doc comment or a string does not count.
# shellcheck disable=SC2016 # $ARGV is perl's
actual="$(find . -name '*.rs' -type f -print0 |
    xargs -0 perl -0777 -ne '
        s{//[^\n]*|/\*.*?\*/|"(?:\\.|[^"\\])*"|\x27(?:\\.|[^\x27\\])\x27}{ }gs;
        print "$ARGV\n" if /\b(?:allow|expect)\s*\(\s*(?:[\w:]+\s*,\s*)*unsafe_code\b/' |
    sed 's|^\./||' | sort)"

if [ "$listed" != "$actual" ]; then
    echo "check-unsafe: files opting into unsafe code differ from crates/unsafe-allowlist.txt" >&2
    echo "(- only in the allowlist, + only in the source):" >&2
    diff -u <(printf '%s\n' "$listed") <(printf '%s\n' "$actual") | tail -n +3 >&2 || true
    exit 1
fi
echo "check-unsafe: ok ($(printf '%s\n' "$actual" | grep -c .) allow-listed files)"
