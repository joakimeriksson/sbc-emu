#!/bin/sh
# Build the Raspberry Pi 5 (BCM2712) direct-boot fixture from pinned, public downloads:
#   OUT/Image                  Raspberry Pi's own Pi 5 kernel (kernel_2712.img, 6.18, 16 KiB
#                              pages, as Raspberry Pi OS boots it on a Pi 5), gunzipped
#   OUT/bcm2712-rpi-5-b.dtb    the stock Pi 5 device tree from the same firmware release; the
#                              emulator generates its own reduced tree, and the tests compare it
#                              with this one (bcm2712/tests/device_tree.rs)
#   OUT/initramfs.cpio.gz      Alpine aarch64 minirootfs + a serial-shell /init, with pciutils
#                              (lspci, the PCI ID names) and libgpiod (gpioinfo) for the RP1
#                              tests (scripts/pi5-rp1.txt); lsusb is BusyBox's. The RP1 drivers
#                              are built into the kernel: no modules are needed.
# Usage: scripts/pi5-fixture.sh [OUT]   (default cache/pi5)
#
# Kernel and device tree: github.com/raspberrypi/firmware, release 1.20260915 (the same release
# as the Pi 4's kernel8.img in scripts/quickstart.sh). Downloads are verified against SHA-256.
set -eu

OUT=${1:-cache/pi5}
ALPINE=${ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}
FIRMWARE=${RPI_FIRMWARE:-https://github.com/raspberrypi/firmware/raw/1.20260915/boot}
ROOTFS=alpine-minirootfs-3.24.4-aarch64.tar.gz
ROOTFS_URL=$ALPINE/v3.24/releases/aarch64/$ROOTFS
ROOTFS_SHA=4b14c18f7e90a063b61462ea1462a5732c154bf6adad594974fe6487cd98a8de
KERNEL=kernel_2712.img
KERNEL_SHA=6efbcb3e7ba6687424dda8ba44ba151d6c76533a74cf3e1437156c85f68e9975
DTB=bcm2712-rpi-5-b.dtb
DTB_SHA=a5165cb562035f479ea9f5a81cedf7b6596ea32a0598608c4dc3b77ada909c60
# Alpine v3.24 aarch64 packages: repository/name sha256
PACKAGES="
main/pciutils-3.15.0-r0 a5556a717fb62309bc24bc6aa4b81584fd9fc974afdd18f3806593fd1ab05cc8
main/pciutils-libs-3.15.0-r0 c22fe545dcce50482a235d4c5f7d08a71f308e12cafae834f23a3f58684eab42
main/hwdata-pci-0.408-r0 d3831002498096bdf52b69b6c495323bd7d249f2d9b316a4677d3ebee60df2ac
community/libgpiod-2.2.4-r0 6c6ee588d6385f2bf55b2d3baed61942a76ca7c1ee64750c98a33aaf31769d28
"

mkdir -p "$OUT/downloads"
OUT=$(cd "$OUT" && pwd)   # absolute: the script changes directory below

fetch() { # file url sha256
    if [ ! -f "$OUT/downloads/$1" ]; then
        echo "fetching $2" >&2
        curl -fL --retry 3 -o "$OUT/downloads/$1.part" "$2"
        mv "$OUT/downloads/$1.part" "$OUT/downloads/$1"
    fi
    actual=$(shasum -a 256 "$OUT/downloads/$1" | cut -d' ' -f1)
    if [ "$actual" != "$3" ]; then
        echo "$1: sha256 $actual, expected $3" >&2
        exit 1
    fi
}

fetch "$ROOTFS" "$ROOTFS_URL" "$ROOTFS_SHA"
fetch "$KERNEL" "$FIRMWARE/$KERNEL" "$KERNEL_SHA"
fetch "$DTB" "$FIRMWARE/$DTB" "$DTB_SHA"
echo "$PACKAGES" | while read -r pkg sha; do
    [ -n "$pkg" ] || continue
    fetch "${pkg#*/}.apk" "$ALPINE/v3.24/${pkg%%/*}/aarch64/${pkg#*/}.apk" "$sha"
done

work=$(mktemp -d "${TMPDIR:-/tmp}/pi5.XXXXXX")
trap 'rm -rf "$work"' EXIT

# kernel_2712.img is a gzipped arm64 Image
gzip -dc "$OUT/downloads/$KERNEL" > "$work/Image"
[ "$(dd if="$work/Image" bs=1 skip=56 count=4 2>/dev/null)" = ARMd ] || { echo "$KERNEL: not an arm64 Image" >&2; exit 1; }
mv "$work/Image" "$OUT/Image"
cp "$OUT/downloads/$DTB" "$OUT/$DTB"

mkdir "$work/rootfs"
tar -xzf "$OUT/downloads/$ROOTFS" -C "$work/rootfs"
# an .apk is a gzipped tar (with signature and metadata members, left out)
echo "$PACKAGES" | while read -r pkg sha; do
    [ -n "$pkg" ] || continue
    tar -xzf "$OUT/downloads/${pkg#*/}.apk" -C "$work/rootfs" --exclude '.SIGN*' --exclude .PKGINFO 2>/dev/null
done
cat > "$work/rootfs/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t tmpfs tmpfs /tmp
export HOME=/root PATH=/usr/sbin:/usr/bin:/sbin:/bin PS1='pi5# '
echo "PI5_BOOT_OK: AArch64 Linux BusyBox shell (Raspberry Pi 5)"
# setsid -c makes the console the shell's controlling terminal (job control, ^C).
exec /bin/busybox setsid -c /bin/sh
INIT
chmod 755 "$work/rootfs/init"
(cd "$work/rootfs" && find . | LC_ALL=C sort | cpio -o -H newc -R 0:0 2>/dev/null) |
    gzip -9n > "$OUT/initramfs.cpio.gz"

shasum -a 256 "$OUT/Image" "$OUT/$DTB" "$OUT/initramfs.cpio.gz"
