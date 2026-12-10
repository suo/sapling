#!/bin/sh
# After a getdeps build of mononoke: fail if cargo resolved any crate
# differently from the committed Cargo.lock. getdeps builds without
# --locked and adds one package of its own, which is all that may differ.
set -eu

committed=${1:-eden/mononoke/Cargo.lock}
built=$(find /tmp -path '*/build/mononoke/source/eden/mononoke/Cargo.lock' 2> /dev/null | head -n 1)
[ -n "$built" ] || { echo "check-lock: no Cargo.lock of a getdeps build found" >&2; exit 1; }

changes=$(diff "$committed" "$built" | grep '^[<>]' |
    grep -v -x -e '> name = "fake_manifest_of_mononoke"' -e '> version = "0.0.0"' \
        -e '> \[\[package\]\]' -e '> ' || true)
if [ -n "$changes" ]; then
    echo "check-lock: the build did not use the committed Cargo.lock:" >&2
    echo "$changes" | head -n 20 >&2
    exit 1
fi
echo "check-lock: every crate is the one Cargo.lock names"
