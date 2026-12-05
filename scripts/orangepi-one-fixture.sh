#!/bin/sh
# Build the Orange Pi One direct-boot fixture from pinned Alpine Linux packages:
#   OUT/zImage                      Alpine linux-lts (armv7) kernel, unmodified
#   OUT/sun8i-h3-orangepi-one.dtb   the matching mainline device tree, unmodified
#   OUT/initramfs.cpio.gz           Alpine armhf minirootfs + a serial-shell /init
# Usage: scripts/orangepi-one-fixture.sh [OUT]   (default cache/orangepi-one)
# Downloads are verified against SHA-256; Alpine eventually removes superseded
# package versions, so update the pins (and the README evidence) together.
set -eu

OUT=${1:-cache/orangepi-one}
MIRROR=${ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}
ROOTFS=alpine-minirootfs-3.24.4-armhf.tar.gz
ROOTFS_URL=$MIRROR/v3.24/releases/armhf/$ROOTFS
ROOTFS_SHA=5d3c3debe55cbfca4f5b4252b0a3a7f75434bb6b6e3e1859fe917e02a4a326ed
KERNEL_APK=linux-lts-6.18.66-r0.apk
KERNEL_URL=$MIRROR/v3.24/main/armv7/$KERNEL_APK
KERNEL_SHA=70ef9dc9bd1ab2c83e70a7b51dae16d12a6d8d4f47db3f11cd3bd1e88bf589c7
# Alpine keeps only the newest linux-lts on its mirror. The pinned package is also attached,
# unmodified, to this repository's release alpine-<package> as <package>-armv7.apk, and the
# download falls back to it. A new pin needs its package uploaded there too (both architectures:
# scripts/jetson-nano-fixture.sh has the aarch64 one).
KERNEL_FALLBACK=https://github.com/joakimeriksson/sbc-emu/releases/download/alpine-${KERNEL_APK%.apk}/${KERNEL_APK%.apk}-armv7.apk

mkdir -p "$OUT/downloads"

fetch() { # file url sha256 [fallback-url]
    if [ ! -f "$OUT/downloads/$1" ]; then
        echo "fetching $2" >&2
        if ! curl -fL --retry 3 -o "$OUT/downloads/$1.part" "$2"; then
            [ -n "${4:-}" ] || exit 1
            echo "not on the mirror; fetching $4" >&2
            curl -fL --retry 3 -o "$OUT/downloads/$1.part" "$4"
        fi
        mv "$OUT/downloads/$1.part" "$OUT/downloads/$1"
    fi
    actual=$(shasum -a 256 "$OUT/downloads/$1" | cut -d' ' -f1)
    if [ "$actual" != "$3" ]; then
        echo "$1: sha256 $actual, expected $3" >&2
        exit 1
    fi
}

fetch "$ROOTFS" "$ROOTFS_URL" "$ROOTFS_SHA"
fetch "$KERNEL_APK" "$KERNEL_URL" "$KERNEL_SHA" "$KERNEL_FALLBACK"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The .apk is a sequence of gzip'd tar segments; tar reads through all of them.
mkdir "$work/kernel"
tar -xzf "$OUT/downloads/$KERNEL_APK" -C "$work/kernel" boot/vmlinuz-lts \
    boot/dtbs-lts/sun8i-h3-orangepi-one.dtb 2>/dev/null ||
    tar -xzf "$OUT/downloads/$KERNEL_APK" -C "$work/kernel"
cp "$work/kernel/boot/vmlinuz-lts" "$OUT/zImage"
find "$work/kernel/boot" -name sun8i-h3-orangepi-one.dtb -exec cp {} "$OUT/" \;
test -s "$OUT/sun8i-h3-orangepi-one.dtb"

mkdir "$work/rootfs"
tar -xzf "$OUT/downloads/$ROOTFS" -C "$work/rootfs"
# Kernel modules for SD cards and ext4 (built as modules in linux-lts), with modules.dep.
# GNU tar needs --wildcards for member patterns; bsdtar (macOS) matches them by default.
wildcards=
tar --version 2>/dev/null | grep -q 'GNU tar' && wildcards=--wildcards
tar -xzf "$OUT/downloads/$KERNEL_APK" -C "$work/rootfs" $wildcards \
    'lib/modules/*/modules.*' 'lib/modules/*/kernel/drivers/mmc/*' \
    'lib/modules/*/kernel/fs/ext4/*' 'lib/modules/*/kernel/fs/jbd2/*' \
    'lib/modules/*/kernel/fs/mbcache.ko.gz' 'lib/modules/*/kernel/lib/crc/*'
ls "$work"/rootfs/lib/modules/*/kernel/drivers/mmc/host/sunxi-mmc.ko* > /dev/null
cat > "$work/rootfs/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t tmpfs tmpfs /tmp
export HOME=/root PATH=/usr/sbin:/usr/bin:/sbin:/bin PS1='orangepi-one# '
# SD card: the controller driver and the block layer are modules.
modprobe sunxi-mmc 2>/dev/null; modprobe mmc_block 2>/dev/null
echo "H3_BOOT_OK: ARM32 Linux BusyBox shell"
# setsid -c makes the console the shell's controlling terminal (job control, ^C).
exec /bin/busybox setsid -c /bin/sh
INIT
chmod 755 "$work/rootfs/init"
(cd "$work/rootfs" && find . | LC_ALL=C sort | cpio -o -H newc -R 0:0 2>/dev/null) |
    gzip -9n > "$OUT/initramfs.cpio.gz"

shasum -a 256 "$OUT/zImage" "$OUT/sun8i-h3-orangepi-one.dtb" "$OUT/initramfs.cpio.gz"
