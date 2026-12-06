#!/bin/sh
# The Asimov 1 head's test (scripts/pi5-head.txt) with its audio round trip: a known WAV into
# the PCM2900C's line input, recorded and played back by the guest, compared with what it played.
# Usage: scripts/pi5-head.sh [SBC_EMU]   (default target/release/sbc-emu; needs scripts/pi5-fixture.sh)
set -eu
EMU=${1:-target/release/sbc-emu}
work=$(mktemp -d "${TMPDIR:-/tmp}/pi5-head.XXXXXX")
trap 'rm -rf "$work"' EXIT
python3 -I tools/pi5-head-audio.py make "$work/in.wav" >/dev/null
"$EMU" run --board asimov-head --kernel cache/pi5/Image --initrd cache/pi5/initramfs.cpio.gz \
    --net none --audio-in "$work/in.wav" --audio-out "$work/out.wav" \
    --events "$work/events.ndjson" --script scripts/pi5-head.txt --timeout 300
python3 -I tools/pi5-head-audio.py compare "$work/in.wav" "$work/out.wav"
grep -q '"type":"gpio".*"name":"led","level":1' "$work/events.ndjson" && echo "EVENTS_OK: the HAT's changes are in --events"
