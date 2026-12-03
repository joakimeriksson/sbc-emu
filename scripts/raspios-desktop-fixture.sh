#!/bin/sh
# Raspberry Pi OS with desktop (64-bit, Debian 13 "trixie", 2026-10-06: the release of the Lite
# fixture, scripts/raspios-fixture.sh; labwc, Chromium and Firefox; the later images no longer
# ship a browser): download, verify (SHA-256 published by Raspberry Pi), decompress to
# OUT/raspios-desktop.img (never written), then make the working copy OUT/raspios-desktop-work.img:
# an APFS clone grown to 16 GiB with scripts/raspios-desktop-user-data.yaml as its cloud-init
# user-data (user pi, password raspberry), as Raspberry Pi Imager's OS customisation would write
# it. Needs macOS (diskutil) for the FAT partition. Then, for example:
#   sbc-emu run --board pi3b --sd cache/os/raspios-desktop-work.img --sd-persist --vnc :1
#   sbc-emu run --board pi3b --sd cache/os/raspios-desktop-work.img --sd-persist \
#       --script scripts/rpi3-desktop.txt --timeout 3600
# Usage: scripts/raspios-desktop-fixture.sh [OUT]   (default cache/os; run it again for a fresh
# working copy)
set -eu
OUT=${1:-cache/os}
HERE=$(cd "$(dirname "$0")" && pwd)
XZ=2026-10-06-raspios-trixie-arm64.img.xz
URL=https://downloads.raspberrypi.com/raspios_arm64/images/raspios_arm64-2026-10-06/$XZ
SHA=976766570bee2aaf3047dd78649cfe82abb8fe9687b7f15030cd533ba4e9f7a9
mkdir -p "$OUT"
if [ ! -f "$OUT/raspios-desktop.img.xz" ]; then
  curl -fL --retry 3 -o "$OUT/raspios-desktop.img.xz.part" "$URL"
  mv "$OUT/raspios-desktop.img.xz.part" "$OUT/raspios-desktop.img.xz"
fi
actual=$(shasum -a 256 "$OUT/raspios-desktop.img.xz" | cut -d' ' -f1)
[ "$actual" = "$SHA" ] || { echo "$OUT/raspios-desktop.img.xz: sha256 $actual, expected $SHA (delete it to fetch it again)" >&2; exit 1; }
if [ ! -f "$OUT/raspios-desktop.img" ]; then
  xz -dc "$OUT/raspios-desktop.img.xz" > "$OUT/raspios-desktop.img.part"
  mv "$OUT/raspios-desktop.img.part" "$OUT/raspios-desktop.img"
fi
work="$OUT/raspios-desktop-work.img"
rm -f "$work"
cp -c "$OUT/raspios-desktop.img" "$work" 2>/dev/null || cp "$OUT/raspios-desktop.img" "$work"
truncate -s 16g "$work"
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
echo "$work: seeded with scripts/raspios-desktop-user-data.yaml"
