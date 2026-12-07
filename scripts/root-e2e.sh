#!/usr/bin/env bash
# The root end-to-end test (crates/caffeinate2-helper/tests/root_e2e.rs), the manual fallback of CI's root-e2e job. It
# installs the real helper, changes the sleep setting and makes a synthetic 0.9 install. Run by
# hand only: it installs a root daemon and changes a system setting.
#
# Usage: CAFFEINATE2_ROOT_E2E=1 scripts/root-e2e.sh   (as yourself; it asks sudo for root)
set -euo pipefail

if [ "${CAFFEINATE2_ROOT_E2E:-}" != 1 ]; then
    echo "root-e2e: this installs the real helper and changes the sleep setting;" >&2
    echo "root-e2e: run it with CAFFEINATE2_ROOT_E2E=1 to mean it" >&2
    exit 2
fi
if [ "$(id -u)" = 0 ]; then
    echo "root-e2e: run it as yourself; root never writes into target/" >&2
    exit 2
fi

cd "$(dirname "$0")/.."

# Any helper plist, 0.9's or 1.0's, has the same path; a running menu bar app would extend the
# test's holds and the 0.9 one reinstalls its helper.
if [ -e /Library/LaunchDaemons/com.randomblock1.caffeinate2.helper.plist ]; then
    echo "root-e2e: a caffeinate2 helper is installed; remove it first" >&2
    exit 1
fi
if /usr/bin/pgrep -x caffeinate2-tray >/dev/null; then
    echo "root-e2e: caffeinate2-tray is running; quit it first" >&2
    exit 1
fi

recorded="$(/usr/bin/pmset -g | /usr/bin/awk '$1 == "SleepDisabled" { print $2 }')"
case "$recorded" in
    0 | 1) ;;
    *)
        echo "root-e2e: cannot read SleepDisabled from pmset -g" >&2
        exit 1
        ;;
esac

restore() {
    local status=$?
    trap - EXIT INT TERM HUP
    sudo target/release/caff helper uninstall || true
    sudo /usr/bin/pmset -a disablesleep "$recorded" || true
    echo "root-e2e: ran 'sudo target/release/caff helper uninstall' and" \
        "'sudo pmset -a disablesleep $recorded' (the value before the run)" >&2
    exit "$status"
}
trap restore EXIT INT TERM HUP

# Build as yourself, then run only the test binary as root.
cargo build --release --locked -p caffeinate2 -p caffeinate2-helper
bin="$(cargo test --release --locked --no-run -p caffeinate2-helper --test root_e2e 2>&1 |
    sed -n 's/.*Executable tests\/root_e2e\.rs (\(.*\))$/\1/p' | tail -n 1)"
if [ ! -x "$bin" ]; then
    echo "root-e2e: cannot find the root_e2e test binary" >&2
    exit 1
fi

sudo CAFFEINATE2_ROOT_E2E=1 "$bin" --ignored --test-threads=1
