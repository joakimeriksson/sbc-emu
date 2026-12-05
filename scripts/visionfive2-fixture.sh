#!/bin/sh
# Build the VisionFive 2 v1.3B (StarFive JH7110) direct-boot fixture. The kernel, OpenSBI and
# initramfs are the Orange Pi RV's (same SoC, same pinned Alpine packages); only the device
# tree differs, and it comes from the same verified linux-stable package:
#   OUT/Image, OUT/fw_dynamic.bin, OUT/initramfs.cpio.gz   from scripts/orangepi-rv-fixture.sh
#   OUT/jh7110-starfive-visionfive-2-v1.3b.dtb             the mainline device tree, unmodified
# Usage: scripts/visionfive2-fixture.sh [OUT]   (default cache/visionfive2; the Orange Pi RV
# fixture goes to cache/orangepi-rv as usual). The initramfs's shell prompt is `orangepi-rv#`.
set -eu
cd "$(dirname "$0")/.."
OUT=${1:-cache/visionfive2}
OPI=cache/orangepi-rv
DTB=jh7110-starfive-visionfive-2-v1.3b.dtb
scripts/orangepi-rv-fixture.sh "$OPI"
KERNEL_APK=$(sed -n 's/^KERNEL_APK=//p' scripts/orangepi-rv-fixture.sh)

wildcards=
tar --version 2>/dev/null | grep -q 'GNU tar' && wildcards=--wildcards
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
tar -xzf "$OPI/downloads/$KERNEL_APK" -C "$work" $wildcards "boot/dtbs-*/starfive/$DTB"
mkdir -p "$OUT"
find "$work/boot" -name "$DTB" -exec cp {} "$OUT/" \;
test -s "$OUT/$DTB"
cp "$OPI/Image" "$OPI/fw_dynamic.bin" "$OPI/initramfs.cpio.gz" "$OUT/"
shasum -a 256 "$OUT/Image" "$OUT/$DTB" "$OUT/fw_dynamic.bin" "$OUT/initramfs.cpio.gz"
