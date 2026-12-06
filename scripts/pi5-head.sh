#!/bin/sh
# The Asimov 1 head's test (scripts/pi5-head.txt) with its audio round trip: a known WAV into
# the PCM2900C's line input, recorded and played back by the guest, compared with what it played.
# Usage: scripts/pi5-head.sh [SBC_EMU [RUN OPTIONS...]]   (default target/release/sbc-emu; needs
#   scripts/pi5-head-fixture.sh; e.g. scripts/pi5-head.sh target/release/sbc-emu --threads multi)
set -eu
EMU=${1:-target/release/sbc-emu}
[ $# -gt 0 ] && shift
D=${PI5_HEAD:-cache/pi5-head}
work=$(mktemp -d "${TMPDIR:-/tmp}/pi5-head.XXXXXX")
trap 'rm -rf "$work"' EXIT
python3 -I tools/pi5-head-audio.py make "$work/in.wav" >/dev/null
"$EMU" run --board asimov-head --kernel "$D/Image" --dtb "$D/bcm2712-rpi-5-b.dtb" --initrd "$D/initramfs.cpio.gz" \
    --net none --audio-in "$work/in.wav" --audio-out "$work/out.wav" \
    --events "$work/events.ndjson" --script scripts/pi5-head.txt --timeout 300 "$@"
python3 -I tools/pi5-head-audio.py compare "$work/in.wav" "$work/out.wav"
if grep -q '"type":"gpio".*"name":"led","level":1' "$work/events.ndjson"; then
    echo "EVENTS_OK: the HAT's changes are in --events"
else
    echo "no gpio event for the LED in --events" >&2
    exit 1
fi
