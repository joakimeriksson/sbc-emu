#!/bin/sh
# The Jetson Orin Nano in the browser build, under Node: everything the fixtures present allow.
#   sh tests/gpu/orin/wasm-check.sh [soak seconds]
# Always: a GPU compute launch (tests/gpu/orin/wasm-compute.mjs). With the rover demo staged
# (demos/orin-copy/build.sh, tools/wasm-build.sh): the page's rover. With the Alpine fixture
# (scripts/jetson-nano-fixture.sh cache/jetson-orin-nano orin; staged by tools/wasm-build.sh): the
# shell page (six cores, USB Ethernet and webcam, a reboot, then the soak if asked), and the
# native boot scripts for the shell, the USB devices and the USB network. With the NVIDIA fixture
# (cache/jetson-r3644, docs/jetson-orin-nano.md): the GPU ioctls, CUDA and EGL/GLES in WebAssembly.
# Build first: tools/wasm-build.sh. Not here: the GL suites (tests/gpu/run-orin-gl.sh: Mesa's
# reference renderer makes the initramfs 1.3 GB, more than a wasm32 guest's RAM) and TensorRT.
set -eu
cd "$(dirname "$0")/../../.."
alpine=cache/jetson-orin-nano
nvidia=cache/jetson-r3644
ran=
skipped=
pass() { ran="$ran $1"; }
skip() { skipped="$skipped $1"; echo "-- skipped $1: $2"; }

node tests/gpu/orin/wasm-compute.mjs
pass compute
if [ -f web/assets/jetson-orin-nano-4gb/copy-demo.Image ]; then
    node tests/gpu/orin/wasm-smoke.mjs
    pass rover
else
    skip rover 'no web/assets/jetson-orin-nano-4gb/copy-demo.Image (demos/orin-copy/build.sh, tools/wasm-build.sh)'
fi
if [ -f web/assets/jetson-orin-nano-4gb/initramfs.cpio.gz ]; then
    node tests/gpu/orin/wasm-shell.mjs "${1:-0}"
    pass shell-page
else
    skip shell-page 'no web/assets/jetson-orin-nano-4gb/initramfs.cpio.gz (tools/wasm-build.sh stages the Alpine fixture)'
fi
if [ -f "$alpine/initramfs.cpio.gz" ] && gzip -dc "$alpine/initramfs.cpio.gz" | LC_ALL=C grep -aq 'cdc_ether\.ko'; then
    work=$(mktemp -d)
    trap 'rm -rf "${work:?}"' EXIT
    linux() { # devices script [cores ram]
        SBC_ORIN_GPU=off SBC_ORIN_DEVICES=$1 SBC_ORIN_CORES=${3:-1} SBC_ORIN_RAM_MB=${4:-768} SBC_WASM_LOG="$work/serial.log" \
            node tests/gpu/orin/wasm-linux.mjs "$alpine/vmlinuz" "$alpine/initramfs.cpio.gz" "$2" script || {
            tail -40 "$work/serial.log"
            exit 1
        }
    }
    # (a wasm32 guest has less than 2 GiB of RAM, not the 4 GiB the script expects)
    sed 's/MEM_GB4/MEM_GB1/' scripts/jetson-orin-nano-shell.txt > "$work/shell.txt"
    linux '' "$work/shell.txt" 6 1024
    printf SBC_EMU_USB_DRIVE > "$work/usb.img"
    dd if=/dev/zero bs=1048576 count=0 seek=64 of="$work/usb.img" 2>/dev/null
    linux "camera,usb-audio,drive=$work/usb.img" scripts/jetson-orin-nano-usb.txt
    linux usb-net scripts/jetson-orin-nano-usb-net.txt
    pass alpine-scripts
else
    skip alpine-scripts "no $alpine/initramfs.cpio.gz with the USB modules (scripts/jetson-nano-fixture.sh $alpine orin)"
fi
if [ -s "$nvidia/Image" ] && [ -s "$nvidia/probe-initramfs.cpio.gz" ]; then
    log=$(mktemp)
    for t in ioctl cuda egl; do
        SBC_ORIN_WASM=1 sh "tests/gpu/run-orin-$t.sh" "$nvidia" > "$log" 2>&1 || {
            tail -40 "$log"
            exit 1
        }
        grep '^Orin WASM' "$log"
    done
    rm -f "$log"
    pass nvidia-gpu
else
    skip nvidia-gpu "no $nvidia fixture (scripts/jetson-orin-nano-gpu-fixture.sh)"
fi
echo "Orin WASM checks passed:$ran${skipped:+ (skipped:$skipped)}"
