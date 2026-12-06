#!/bin/sh
# The Raspberry Pi 5's USB stick (--usb-drive, scripts/pi5-usb-drive.txt): a 16 MiB image with
# an MBR and two partitions, read and written by the guest; the image file must be unchanged
# after the run (copy-on-write).
# Usage: scripts/pi5-usb-drive.sh [SBC_EMU]   (default target/release/sbc-emu; the direct-boot
#   files of scripts/pi5-head-fixture.sh in PI5_HEAD, default cache/pi5-head)
set -eu
EMU=${1:-target/release/sbc-emu}
D=${PI5_HEAD:-cache/pi5-head}
work=$(mktemp -d "${TMPDIR:-/tmp}/pi5-usb.XXXXXX")
trap 'rm -rf "$work"' EXIT
python3 -I - "$work/stick.img" <<'PY'
import struct, sys
img = bytearray(16 << 20)
def part(k, kind, start, count):
    struct.pack_into('<B3sB3sII', img, 446 + 16 * k, 0, b'\0\0\0', kind, b'\0\0\0', start, count)
part(0, 0x83, 2048, 8192)
part(1, 0x83, 10240, 32768 - 10240)
struct.pack_into('<I', img, 440, 0x5049_3505)       # disk identifier
img[510:512] = b'\x55\xaa'
img[10240 * 512:10240 * 512 + 15] = b'PI5_STICK_PART2'
open(sys.argv[1], 'wb').write(img)
PY
before=$(cksum < "$work/stick.img")
"$EMU" run --board pi5 --kernel "$D/Image" --dtb "$D/bcm2712-rpi-5-b.dtb" --initrd "$D/initramfs.cpio.gz" \
    --net none --usb-drive "$work/stick.img" --script scripts/pi5-usb-drive.txt --timeout 300
[ "$(cksum < "$work/stick.img")" = "$before" ] && echo "IMAGE_UNCHANGED: the guest's writes stayed in the copy-on-write overlay"
