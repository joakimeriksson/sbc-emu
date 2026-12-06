#!/bin/sh
# Raspberry Pi 5 working card: Raspberry Pi OS Lite (64-bit, trixie, 2026-10-06; fetched and
# verified by scripts/raspios-fixture.sh, never written) as OUT/pi5-lite-work.img, an APFS
# clone grown to 8 GiB with scripts/raspios-desktop-user-data.yaml as its cloud-init user-data
# (user pi, password raspberry, in the sudo group), as Raspberry Pi Imager's OS customisation
# would write it: the unmodified image has no user to log in as on the serial console. Needs
# macOS (diskutil) for the FAT partition. Then:
#   sbc-emu run --board pi5 --sd cache/os/pi5-lite-work.img --script scripts/pi5-shell.txt --timeout 900
#   sbc-emu run --board pi5 --sd cache/os/pi5-lite-work.img --net local --script scripts/pi5-rp1-sd.txt --timeout 1200
# (without --sd-persist the card is copy-on-write: every run starts from the same first boot)
# The image has the tools the RP1's scripts use (lspci from pciutils, lsusb from usbutils,
# gpioinfo and gpioget from gpiod): nothing is added for them.
# Usage: scripts/pi5-fixture.sh [OUT]   (default cache/os; run it again for a fresh working copy)
set -eu
OUT=${1:-cache/os}
HERE=$(cd "$(dirname "$0")" && pwd)
sh "$HERE/raspios-fixture.sh" "$OUT" >/dev/null
work="$OUT/pi5-lite-work.img"
rm -f "$work"
cp -c "$OUT/raspios-lite.img" "$work" 2>/dev/null || cp "$OUT/raspios-lite.img" "$work"
truncate -s 8g "$work"
dev=$(diskutil image attach --noMount "$work" | awk 'NR==1{print $1}')
: "${dev:?diskutil did not attach $work}"
# a failed mount or copy, or an interrupt, still detaches the image
detach() { diskutil unmount "${dev}s1" >/dev/null 2>&1; diskutil eject "$dev" >/dev/null 2>&1; }
trap detach EXIT
trap 'detach; trap - EXIT; exit 130' INT TERM
diskutil mount -mountOptions nobrowse "${dev}s1" >/dev/null
mnt=$(diskutil info "${dev}s1" | awk -F': *' '/Mount Point/{print $2}')
: "${mnt:?the boot partition of $work is not mounted}"
cp "$HERE/raspios-desktop-user-data.yaml" "$mnt/user-data"
diskutil unmount "${dev}s1" >/dev/null
diskutil eject "$dev" >/dev/null
trap - EXIT INT TERM
echo "$work"
