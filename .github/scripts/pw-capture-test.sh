#!/bin/sh
# Runs the helper's live PipeWire capture test: a private PipeWire +
# WirePlumber with a videotestsrc "Test Camera" node, then
# `pw::tests::live_capture_from_a_test_source` (FERROCHAT_PW_TEST=1).
# Guards the hand-written PipeWire ABI in src/bin/ferrochat-player/pw.rs.
# Needs: pipewire, wireplumber, libspa-0.2-modules, dbus (dbus-run-session).
set -eu
rt=$(mktemp -d)
chmod 700 "$rt"
export XDG_RUNTIME_DIR="$rt"
cleanup() {
    kill "$wp" "$pw" 2>/dev/null || true
    rm -rf "$rt"
}
pipewire >"$rt/pw.log" 2>&1 &
pw=$!
trap cleanup EXIT
for _ in $(seq 50); do pw-cli info 0 >/dev/null 2>&1 && break; sleep 0.1; done
wireplumber >"$rt/wp.log" 2>&1 &
wp=$!
sleep 2
pw-cli create-node spa-node-factory '{ factory.name=videotestsrc library.name=videotestsrc/libspa-videotestsrc node.name=testsrc media.class=Video/Source node.description="Test Camera" object.linger=true }' >/dev/null
sleep 1
FERROCHAT_PW_TEST=1 cargo test --bin ferrochat-player pw::tests::live_capture_from_a_test_source -- --exact
