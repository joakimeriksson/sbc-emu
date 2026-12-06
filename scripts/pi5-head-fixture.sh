#!/bin/sh
# Raspberry Pi 5 direct-boot fixture for the Asimov 1 head (--board asimov-head,
# scripts/pi5-head.sh), from pinned, public downloads; the plain pi5 board boots it too
# (scripts/pi5-kernel.txt, scripts/pi5-rp1.txt):
#   OUT/Image                  Raspberry Pi's own Pi 5 kernel (kernel_2712.img, 6.18.50-v8-16k+,
#                              16 KiB pages), gunzipped
#   OUT/bcm2712-rpi-5-b.dtb    the stock Pi 5 device tree from the same firmware release (the
#                              same file as Raspberry Pi OS Lite 2026-10-06's)
#   OUT/initramfs.cpio.gz      Alpine aarch64 minirootfs + a serial-shell /init (prompt `pi5# `),
#                              with pciutils (lspci, the PCI ID names), libgpiod (gpioinfo,
#                              gpioset, gpiomon), alsa-utils (aplay, arecord, amixer) and the
#                              kernel's own modules for USB audio (snd-usb-audio) and USB cameras
#                              (uvcvideo) from the same firmware release, which /init loads (the
#                              RP1's drivers are built into the kernel); lsusb is BusyBox's.
# Raspberry Pi OS's own kernel (6.18.50+rpt-rpi-2712) is a different build: these modules are
# for the firmware release's kernel only. On Raspberry Pi OS from the SD card (scripts/pi5-fixture.sh)
# the image's own snd-usb-audio and alsa-utils do the same.
# Usage: scripts/pi5-head-fixture.sh [OUT]   (default cache/pi5-head)
#   sbc-emu run --board asimov-head --kernel OUT/Image --dtb OUT/bcm2712-rpi-5-b.dtb --initrd OUT/initramfs.cpio.gz
#
# Kernel, device tree and modules: github.com/raspberrypi/firmware, release 1.20260915 (the
# same release as the Pi 4's kernel8.img in scripts/quickstart.sh). Downloads are verified
# against SHA-256.
set -eu

OUT=${1:-cache/pi5-head}
ALPINE=${ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}
FIRMWARE=${RPI_FIRMWARE:-https://github.com/raspberrypi/firmware/raw/1.20260915/boot}
KVER=6.18.50-v8-16k+
MODULES_URL=${RPI_MODULES:-https://github.com/raspberrypi/firmware/raw/1.20260915/modules/$KVER/kernel}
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
main/alsa-lib-1.2.15.3-r0 b2fa6d6c13bc17f3e24b94af245fb7943aed7678def1d621154b8b2438e44c68
main/alsa-utils-1.2.15.2-r1 4d217d0d3f80135e248e45d0e592da898cf5e005d32e70ffe79d0be4fe97c295
"
# The stock kernel's modules (xz-compressed) for USB audio and USB cameras, in load order
# (their modules.dep): path under kernel/ and sha256
MODULES="
sound/core/snd 77f660f9f8a1aab4b3a8d62dbb288abf2434f83cc95aae3f8ac3cbccfcbac07a
sound/core/snd-timer b927179fb4bcfefa415f3258d2e75cd425f95df4b206b45d67073472e15344ee
sound/core/snd-pcm 10dace644987021f04b5e8c1738376634640b13092c2107ffd829f12c2e8cf6f
sound/core/snd-hwdep 8d82493a46d5bbb392b987c049c84a30b534978a5cbf550a60d00c0473fd6f61
sound/core/snd-seq-device d4aad75492363eb1144566a9424e7664eca80be43db8a1d5319d811d22a3b7df
sound/core/snd-rawmidi 0b74d50bb41a50c0e4a19afc2137d7e871480149e784e2b5460aa860fbabc5a5
sound/core/snd-ump 1eeb6f9093c8da790362abce818a7fe007302db7a9318a9561e1dba83c432823
sound/usb/snd-usbmidi-lib 11e1042d6d723dbe7d2a3c0c030caff505b9550abc60381fb868edc7aa0d61b8
drivers/media/mc/mc 31379a30987a1ea79d9893182c54ca7e49bbeaa8ade6a206efd30e61572e6f76
sound/usb/snd-usb-audio b22a97e917aa65ccc5968329fb77fda5cb338adbd5444adcff45d070ac373263
drivers/media/v4l2-core/videodev 8b4cf2ba1e95eb58791638687f9e5ab45788a3fb064a12e085fcd87a56fe9fe0
drivers/media/common/videobuf2/videobuf2-common 4e9ca67dd829f2d95ebe5d03b968a8cb94fd34549927552d3992c6a7c796f4ea
drivers/media/common/videobuf2/videobuf2-memops 504d1ffe0384f2314552583b9e26d1227f8022c6b14bc850b08e094065266cb9
drivers/media/common/videobuf2/videobuf2-v4l2 cdacb432d098b4f285f89dd0f8c803da07ccbd7b1c41ba91bfc77049b14a5c0a
drivers/media/common/videobuf2/videobuf2-vmalloc 4d5393da8b4d86bf2ac2fb4e92dc47c9130fff50d1d7312e65c655dfc7245b0b
drivers/media/common/uvc 83e58a73e52b9ce93c4438247a34eb5d4c776faf9ec77db3bdd8e0ac1dc45af1
drivers/media/usb/uvc/uvcvideo c2596be2ccd13001b182d33c2bf0dd5a81aaeecf729f361b66f78880c035427d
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
echo "$MODULES" | while read -r mod sha; do
    [ -n "$mod" ] || continue
    fetch "$(basename "$mod").ko.xz" "$MODULES_URL/$mod.ko.xz" "$sha"
done

work=$(mktemp -d "${TMPDIR:-/tmp}/pi5-head.XXXXXX")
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
# the modules, uncompressed (BusyBox's modprobe reads plain .ko files), with their modules.dep
moddir="$work/rootfs/lib/modules/$KVER"
mkdir -p "$moddir"
unxz() { if command -v xz >/dev/null 2>&1; then xz -dc "$1"; else python3 -I -c 'import lzma,sys; sys.stdout.buffer.write(lzma.open(sys.argv[1]).read())' "$1"; fi; }
echo "$MODULES" | while read -r mod sha; do
    [ -n "$mod" ] || continue
    mkdir -p "$moddir/kernel/$(dirname "$mod")"
    unxz "$OUT/downloads/$(basename "$mod").ko.xz" > "$moddir/kernel/$mod.ko"
done
# each module needs the ones listed before it that it uses (the release's modules.dep)
cat > "$moddir/modules.dep" <<'DEP'
kernel/sound/core/snd.ko:
kernel/sound/core/snd-timer.ko: kernel/sound/core/snd.ko
kernel/sound/core/snd-pcm.ko: kernel/sound/core/snd-timer.ko kernel/sound/core/snd.ko
kernel/sound/core/snd-hwdep.ko: kernel/sound/core/snd.ko
kernel/sound/core/snd-seq-device.ko: kernel/sound/core/snd.ko
kernel/sound/core/snd-rawmidi.ko: kernel/sound/core/snd-seq-device.ko kernel/sound/core/snd.ko
kernel/sound/core/snd-ump.ko: kernel/sound/core/snd-rawmidi.ko kernel/sound/core/snd-seq-device.ko kernel/sound/core/snd.ko
kernel/sound/usb/snd-usbmidi-lib.ko: kernel/sound/core/snd-rawmidi.ko kernel/sound/core/snd-seq-device.ko kernel/sound/core/snd.ko
kernel/drivers/media/mc/mc.ko:
kernel/sound/usb/snd-usb-audio.ko: kernel/sound/core/snd-hwdep.ko kernel/sound/usb/snd-usbmidi-lib.ko kernel/sound/core/snd-ump.ko kernel/sound/core/snd-rawmidi.ko kernel/sound/core/snd-seq-device.ko kernel/drivers/media/mc/mc.ko kernel/sound/core/snd-pcm.ko kernel/sound/core/snd-timer.ko kernel/sound/core/snd.ko
kernel/drivers/media/v4l2-core/videodev.ko: kernel/drivers/media/mc/mc.ko
kernel/drivers/media/common/videobuf2/videobuf2-common.ko: kernel/drivers/media/mc/mc.ko
kernel/drivers/media/common/videobuf2/videobuf2-memops.ko: kernel/drivers/media/common/videobuf2/videobuf2-common.ko kernel/drivers/media/mc/mc.ko
kernel/drivers/media/common/videobuf2/videobuf2-v4l2.ko: kernel/drivers/media/v4l2-core/videodev.ko kernel/drivers/media/common/videobuf2/videobuf2-common.ko kernel/drivers/media/mc/mc.ko
kernel/drivers/media/common/videobuf2/videobuf2-vmalloc.ko: kernel/drivers/media/common/videobuf2/videobuf2-memops.ko kernel/drivers/media/common/videobuf2/videobuf2-common.ko kernel/drivers/media/mc/mc.ko
kernel/drivers/media/common/uvc.ko:
kernel/drivers/media/usb/uvc/uvcvideo.ko: kernel/drivers/media/common/videobuf2/videobuf2-vmalloc.ko kernel/drivers/media/common/uvc.ko kernel/drivers/media/common/videobuf2/videobuf2-memops.ko kernel/drivers/media/common/videobuf2/videobuf2-v4l2.ko kernel/drivers/media/v4l2-core/videodev.ko kernel/drivers/media/common/videobuf2/videobuf2-common.ko kernel/drivers/media/mc/mc.ko
DEP
cat > "$work/rootfs/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t tmpfs tmpfs /tmp
export HOME=/root PATH=/usr/sbin:/usr/bin:/sbin:/bin PS1='pi5# '
# what udev would load for the USB devices of the Asimov 1 head (a sound card, a camera)
/sbin/modprobe -a snd-usb-audio uvcvideo 2>/dev/null
echo "PI5_BOOT_OK: AArch64 Linux BusyBox shell (Raspberry Pi 5)"
# setsid -c makes the console the shell's controlling terminal (job control, ^C).
exec /bin/busybox setsid -c /bin/sh
INIT
chmod 755 "$work/rootfs/init"
(cd "$work/rootfs" && find . | LC_ALL=C sort | cpio -o -H newc -R 0:0 2>/dev/null) |
    gzip -9n > "$OUT/initramfs.cpio.gz"

shasum -a 256 "$OUT/Image" "$OUT/$DTB" "$OUT/initramfs.cpio.gz"
