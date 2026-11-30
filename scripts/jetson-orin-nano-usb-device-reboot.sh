#!/bin/sh
# --usb-device-fwd across a guest reboot: boot a full JetPack 6 image (e.g. Waveshare's UGV Rover
# image, login jetson/jetson) with the USB device-mode port forwarded, run
# scripts/jetson-orin-nano-usb-device-reboot.txt and connect to the forwarded port from the host
# until the board's answers from both boots arrived.
#   scripts/jetson-orin-nano-usb-device-reboot.sh IMG Image initrd "APPEND" [single|multi]
# APPEND as for the other full-image checks ("root=PARTUUID=... rw rootwait ... console=ttyAMA0
# net.ifnames=0"). SBC_EMU picks the binary, USBFWD_PORT the host port (47395), USBFWD_TIMEOUT the
# emulator's --timeout (1800 s).
set -eu
cd "$(dirname "$0")/.."
img=$1 kernel=$2 initrd=$3 append=$4 threads=${5:-multi}
emulator=${SBC_EMU:-target/release/sbc-emu}
port=${USBFWD_PORT:-47395}
work=$(mktemp -d "${TMPDIR:-/tmp}/usbfwd.XXXXXX")
touch "$work/host.txt"
client=
trap 'kill "$client" 2>/dev/null || :; rm -rf "${work:?}"' EXIT
# the host side: what each connection read (refused until the emulator has bound the port)
( while :; do nc -w 2 127.0.0.1 "$port" </dev/null 2>/dev/null >> "$work/host.txt" || :; sleep 0.5; done ) &
client=$!
rc=0
"$emulator" run --board jetson-orin-nano-4gb --threads "$threads" --bpmp on --uart-driver tegra \
    --usb-drive "$img" --kernel "$kernel" --initrd "$initrd" --append "$append" \
    --usb-device-fwd "tcp:127.0.0.1:$port-:7777" \
    --script scripts/jetson-orin-nano-usb-device-reboot.txt --timeout "${USBFWD_TIMEOUT:-1800}" || rc=$?
kill "$client" 2>/dev/null || :
wait "$client" 2>/dev/null || :
echo "host read: $(sort -u "$work/host.txt" | tr '\n' ' ')"
[ "$rc" = 0 ] && grep -q USBFWD_ONE "$work/host.txt" && grep -q USBFWD_TWO "$work/host.txt" && echo "USBFWD_REBOOT OK" && exit 0
echo "USBFWD_REBOOT FAILED (rc $rc)"
exit 1
