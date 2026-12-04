#!/bin/sh
# The Jetson Orin Nano in the browser build, under Node: everything the fixtures present allow.
#   sh tests/gpu/orin/wasm-check.sh [soak seconds]
# Always: a GPU compute launch (tests/gpu/orin/wasm-compute.mjs). With the rover demo staged
# (demos/orin-copy/build.sh, tools/wasm-build.sh): the page's rover. With the Alpine fixture
# (scripts/jetson-nano-fixture.sh cache/jetson-orin-nano orin; staged by tools/wasm-build.sh): the
# shell page (six cores, USB Ethernet and webcam, a reboot, then the soak if asked), the native
# boot scripts for the shell, the USB devices and the USB network, a reboot with 2000 MiB, and
# one with the JIT turned off.
# With the NVIDIA fixture (cache/jetson-r3644, docs/jetson-orin-nano.md): the GPU ioctls, CUDA
# and EGL/GLES in WebAssembly.
# Build first: tools/wasm-build.sh. Not here: the GL suites (tests/gpu/run-orin-gl.sh: Mesa's
# reference renderer makes the initramfs 265 MB, untried in a wasm32 guest) and TensorRT.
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
# (a fixture built before the USB modules boots, but has no USB Ethernet or webcam; one with
# compressed modules fails the USB steps: BusyBox modprobe hands a .ko.gz to the kernel as it is,
# "Invalid ELF header magic"). The archive's file list, not a byte search: 'cdc_ether.ko' is also
# in cdc_ether.ko.gz and in modules.order.
usb_modules() {
    [ -f "$1" ] || return 1
    files=$(gzip -dc "$1" | cpio -it 2>/dev/null)
    printf '%s\n' "$files" | grep -q '/cdc_ether\.ko$' && ! printf '%s\n' "$files" | grep -q '\.ko\.gz$'
}
staged=web/assets/jetson-orin-nano-4gb/initramfs.cpio.gz
if usb_modules "$staged"; then
    node tests/gpu/orin/wasm-shell.mjs "${1:-0}"
    pass shell-page
elif [ -f "$staged" ]; then
    skip shell-page "$staged has no unpacked USB modules: build the fixture again (scripts/jetson-nano-fixture.sh $alpine orin) and run tools/wasm-build.sh"
else
    skip shell-page "no $staged (tools/wasm-build.sh stages the Alpine fixture)"
fi
if usb_modules "$alpine/initramfs.cpio.gz"; then
    work=$(mktemp -d)
    trap 'rm -rf "${work:?}"' EXIT
    linux() { # devices script [cores ram]
        SBC_ORIN_GPU=off SBC_ORIN_JIT=${jit:-on} SBC_ORIN_DEVICES=$1 SBC_ORIN_CORES=${3:-1} SBC_ORIN_RAM_MB=${4:-768} SBC_WASM_LOG="$work/serial.log" SBC_WASM_TIMEOUT=${timeout:-120} \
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
    # a reboot at nearly the largest RAM: it frees the old machine's RAM first (two would not fit
    # in wasm32's 4 GiB)
    cat > "$work/reboot.txt" <<'SCRIPT'
wait-serial TEGRA234_BOOT_OK
serial reboot -f\r
wait-serial TEGRA234_BOOT_OK
serial awk '/MemTotal/ { printf "MEM_%s%d", "MB", $2 / 1024 }' /proc/meminfo; echo\r
wait-serial MEM_MB19
quit
SCRIPT
    # (wasm-linux.mjs fails a sbc_run call that runs far past its budget: the call that reboots
    # ran the new machine on up to the old one's instruction count)
    linux '' "$work/reboot.txt" 1 2000
    # the JIT turned off stays off after a reboot (the interpreter: about a minute)
    sed '/meminfo/,/MEM_MB/d' "$work/reboot.txt" > "$work/reboot-nojit.txt"
    jit=off timeout=600 linux '' "$work/reboot-nojit.txt" 1 512
    pass alpine-scripts
else
    skip alpine-scripts "no $alpine/initramfs.cpio.gz with the unpacked USB modules (scripts/jetson-nano-fixture.sh $alpine orin)"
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
