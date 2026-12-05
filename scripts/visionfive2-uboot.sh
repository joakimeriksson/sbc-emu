#!/bin/sh
# A VisionFive 2 microSD card for the real boot chain, made from the Orange Pi RV's
# (scripts/orangepi-rv-uboot.sh): the same U-Boot SPL and U-Boot (starfive_visionfive2_defconfig
# knows both boards and picks the VisionFive 2 v1.3B by the EEPROM's product ID "VF7110B"),
# with the card's extlinux.conf pointing at the v1.3B device tree instead.
#   cache/visionfive2/uboot/sdcard.img
# Needs e2fsprogs' debugfs (Linux: e2fsprogs; macOS: brew install e2fsprogs).
set -eu
cd "$(dirname "$0")/.."
SRC=cache/orangepi-rv/uboot/sdcard.img
OUT=cache/visionfive2/uboot
DTB=cache/visionfive2/jh7110-starfive-visionfive-2-v1.3b.dtb
[ -f "$SRC" ] || { echo "run scripts/orangepi-rv-uboot.sh first" >&2; exit 1; }
[ -f "$DTB" ] || { echo "run scripts/visionfive2-fixture.sh first" >&2; exit 1; }
DEBUGFS=$(command -v debugfs || ls /opt/homebrew/opt/e2fsprogs/sbin/debugfs /usr/local/opt/e2fsprogs/sbin/debugfs 2>/dev/null | head -1)
[ -n "$DEBUGFS" ] && [ -x "$DEBUGFS" ] || { echo "debugfs (e2fsprogs) not found" >&2; exit 1; }
mkdir -p "$OUT"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$SRC" "$work/sdcard.img"
cat > "$work/extlinux.conf" <<CONF
default alpine
timeout 1
label alpine
    menu label Alpine linux-stable (mainline)
    kernel /boot/Image
    fdt /boot/jh7110-starfive-visionfive-2-v1.3b.dtb
    initrd /boot/initramfs.cpio.gz
    append console=ttyS0,115200 earlycon rdinit=/init
CONF
# the root filesystem is partition 3, from sector 16384 (8 MiB) to the end of the card
dd if="$work/sdcard.img" of="$work/root.img" bs=1048576 skip=8 2>/dev/null
has() { "$DEBUGFS" -R "stat $1" "$work/root.img" < /dev/null 2>&1 | grep -q '^Inode:'; }
# the kernel and initramfs the new extlinux.conf boots must already be on the Orange Pi RV card
for f in /boot/extlinux /boot/Image /boot/initramfs.cpio.gz; do
    has "$f" || { echo "$SRC has no $f: run scripts/orangepi-rv-fixture.sh, then scripts/orangepi-rv-uboot.sh again" >&2; exit 1; }
done
printf 'rm /boot/extlinux/extlinux.conf\nwrite %s /boot/extlinux/extlinux.conf\nwrite %s /boot/jh7110-starfive-visionfive-2-v1.3b.dtb\n' \
    "$work/extlinux.conf" "$DTB" > "$work/cmds"
"$DEBUGFS" -w -f "$work/cmds" "$work/root.img" < /dev/null > /dev/null
# debugfs exits 0 when a command fails: check that both files landed where U-Boot looks
for f in /boot/extlinux/extlinux.conf /boot/jh7110-starfive-visionfive-2-v1.3b.dtb; do
    has "$f" || { echo "debugfs did not write $f (e2fsprogs 1.47.1 or later needed)" >&2; exit 1; }
done
dd if="$work/root.img" of="$work/sdcard.img" bs=1048576 seek=8 conv=notrunc 2>/dev/null
mv "$work/sdcard.img" "$OUT/sdcard.img"
echo "$OUT/sdcard.img"
