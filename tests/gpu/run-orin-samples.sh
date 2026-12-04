#!/bin/sh
# NVIDIA's cuda-samples on the emulated Orin: tests/gpu/orin/cuda-samples.sh builds them on the host
# (clang, PTX for sm_87, CUDA 12.6's runtime), and this boots NVIDIA's R36.4.4 kernel, nvgpu and
# libcuda (as tests/gpu/run-orin-cuda.sh) with the programs and runs each one. A sample passes when
# it exits with 0 (the samples exit with 2 when they waive a test, which counts as a failure here).
#   sh tests/gpu/run-orin-samples.sh [NAME...]      (default: every sample in tests/gpu/orin/samples.txt)
# SBC_EMU: the emulator; SBC_SAMPLES_TIMEOUT: seconds of emulated time for the whole run (default
# 3600); SBC_SAMPLE_TIMEOUT: seconds per sample (default 600). The serial log is kept in
# cache/cuda-samples/run.log.
set -eu
cd "$(dirname "$0")/../.."
fixture=cache/jetson-r3644
samples=cache/cuda-samples
emulator=${SBC_EMU:-target/release/sbc-emu}
# results, not timing: guest time is not paid back as sleep (--fast-time; SBC_IDLE=paced turns it off)
export SBC_IDLE="${SBC_IDLE:-fast-time}"
test -s "$fixture/Image"
test -s "$fixture/probe-initramfs.cpio.gz"
. tests/gpu/orin/fixture.sh
check_orin_initramfs "$fixture/probe-initramfs.cpio.gz"
SAMPLES="$*" sh tests/gpu/orin/cuda-samples.sh "$samples" >&2 || true
work=$(mktemp -d "${TMPDIR:-/tmp}/orin-samples.XXXXXX")
trap 'rm -rf "${work:?}"' EXIT
mkdir -p "$work/root/modules" "$work/root/lib" "$work/root/s" "$work/packages"

# NVIDIA's driver userspace and kernel modules, as tests/gpu/run-orin-cuda.sh fetches them
version=36.4.4-20250616085344
nvidia=https://repo.download.nvidia.com/jetson/t234/pool/main/n
fetch() {
    path=$1 url=$2 hash=$3
    if [ ! -s "$path" ]; then
        curl -fL --retry 3 -o "$work/download.deb" "$url"
        mv "$work/download.deb" "$path"
    fi
    printf '%s  %s\n' "$hash" "$path" | shasum -a 256 -c - > /dev/null
    data=$(bsdtar -tf "$path" | sed -n '/^data\.tar/p')
    bsdtar -xOf "$path" "$data" | bsdtar -xf - -C "$work/packages"
}
for name in nvidia-l4t-core nvidia-l4t-cuda nvidia-l4t-3d-core; do
    file="${name}_${version}_arm64.deb"
    case "$name" in
        nvidia-l4t-core) hash=04975607d121dd679a9f026939d5c126dd9e682bbba6b71c01942212ebc2b090 ;;
        nvidia-l4t-cuda) hash=b7bcb9d5b6c10347b1c4d05cd2540edc5e69f438d9bd249fff00c536f7bea0cb ;;
        nvidia-l4t-3d-core) hash=12440f0eff87ff22906726fdad61d87a2681bf8ace9d824b8b208e0ee8dfdbcc ;;
    esac
    fetch "$fixture/downloads/$file" "$nvidia/$name/$file" "$hash"
done
modules() {
    name=$1
    shift
    bsdtar -xOf "$fixture/downloads/${name}_5.15.148-tegra-${version}_arm64.deb" data.tar.zst \
        > "$work/modules.tar.zst"
    bsdtar -xf "$work/modules.tar.zst" -C "$work/root/modules" -s ',.*/,,' "$@"
}
modules nvidia-l4t-kernel --include '*/drm.ko' --include '*/drm_kms_helper.ko' \
    --include '*/cec.ko' --include '*/governor_userspace.ko'
modules nvidia-l4t-kernel-oot-modules --include '*/tegra-drm.ko' --include '*/nvhwpm.ko' \
    --include '*/tegra_wmark.ko' --include '*/host1x-nvhost.ko' --include '*/host1x-fence.ko'

nvlib=$work/packages/usr/lib/aarch64-linux-gnu/nvidia
sysroot=$samples/sysroot
cudalib=$sysroot/usr/local/cuda-12.6/targets/aarch64-linux/lib
for name in ld-linux-aarch64.so.1 libc.so.6 libm.so.6 libdl.so.2 libpthread.so.0 librt.so.1 libgcc_s.so.1; do
    cp "$sysroot/lib/aarch64-linux-gnu/$name" "$work/root/lib/"
done
cp "$sysroot/usr/lib/aarch64-linux-gnu/libstdc++.so.6.0.30" "$work/root/lib/libstdc++.so.6"
for name in nvcucompat nvrm_gpu nvrm_mem nvrm_chip nvrm_sync nvrm_host1x nvos nvsocsys nvtegrahv nvsciipc; do
    cp "$nvlib/lib$name.so" "$work/root/lib/"
done
cp "$nvlib/libcuda.so.1.1" "$work/root/lib/libcuda.so.1"
cp "$nvlib/libnvidia-ptxjitcompiler.so.540.4.0" "$work/root/lib/libnvidia-ptxjitcompiler.so.1"
cp "$cudalib/libcudart.so.12.6.68" "$work/root/lib/libcudart.so.12"

# the samples, and a runner that prints one SAMPLE_RESULT line for each
need_cublas=
# The GPU stays powered (Linux would runtime-suspend it between samples); `idle` lets it
# suspend, to check that a CUDA context survives the resume.
power=/sys/bus/platform/devices/17000000.gpu/power/control
printf '#!/bin/sh\ncd /s\necho on > %s\n' "$power" > "$work/root/s/run.sh"
while read -r name dir libs args; do
    case "$name" in '#'* | '') continue ;; esac
    if [ $# -gt 0 ]; then
        case " $* " in *" $name "*) ;; *) continue ;; esac
    fi
    [ -x "$samples/bin/$name/$name" ] || { echo "not built: $name" >&2; continue; }
    cp -R "$samples/bin/$name" "$work/root/s/"
    case "$libs" in *cublas*) need_cublas=1 ;; esac
    [ "$name" = idle ] && echo "echo auto > $power" >> "$work/root/s/run.sh"
    cat >> "$work/root/s/run.sh" <<EOF
cd /s/$name; s=\$(date +%s); timeout ${SBC_SAMPLE_TIMEOUT:-600} ./$name $args < /dev/null > /tmp/out 2>&1; rc=\$?
cat /tmp/out; echo "SAMPLE_""RESULT $name rc=\$rc secs=\$((\$(date +%s) - s))"
EOF
    [ "$name" = idle ] && echo "echo on > $power" >> "$work/root/s/run.sh"
done < tests/gpu/orin/samples.txt
if [ -n "$need_cublas" ]; then
    cp "$cudalib/libcublas.so.12.6.1.4" "$work/root/lib/libcublas.so.12"
    cp "$cudalib/libcublasLt.so.12.6.1.4" "$work/root/lib/libcublasLt.so.12"
fi
echo 'echo "SAMPLES_""DONE"' >> "$work/root/s/run.sh"
chmod +x "$work/root/s/run.sh"
# uncompressed: the guest's kernel would spend a long time inflating cuBLAS
(cd "$work/root" && find . | LC_ALL=C sort | cpio -o -H newc -R 0:0 > "$work/samples.cpio")
{ gzip -dc "$fixture/probe-initramfs.cpio.gz"; cat "$work/samples.cpio"; } > "$work/initramfs.cpio"

sed -e '$d' -e 's/host1x mc-utils/host1x host1x-fence host1x-nvhost mc-utils/' \
    -e 's/governor_pod_scaling nvgpu/governor_pod_scaling nvgpu cec drm drm_kms_helper nvhwpm tegra_wmark governor_userspace tegra-drm/' \
    scripts/jetson-orin-nano-gpu-power.txt > "$work/samples.txt"
# nvgpu's channel watchdog off (an interpreted kernel can take longer than it allows)
cat >> "$work/samples.txt" <<'EOF'
serial mount -t debugfs none /sys/kernel/debug 2>/dev/null; for t in /sys/kernel/debug/*gpu*/timeouts_enabled; do echo 0 > $t; done; mkdir -p /tmp; mount -t tmpfs tmp /tmp; export LD_LIBRARY_PATH=/lib; /s/run.sh\r
wait-serial SAMPLES_DONE
quit
EOF

status=0
"$emulator" run --board jetson-orin-nano-4gb --gpu "$orin_gpu" \
    --kernel "$fixture/Image" --initrd "$work/initramfs.cpio" \
    --script "$work/samples.txt" --timeout "${SBC_SAMPLES_TIMEOUT:-3600}" > "$work/boot.log" 2>&1 || status=$?
cp "$work/boot.log" "$samples/run.log"
# A sample that exits with 0 can still have had a kernel stopped by the emulator (an instruction
# it does not know, a GPU page fault, a timeout): those count as failures (gpu=fault).
results=$(LC_ALL=C tr -d '\r' < "$work/boot.log" | LC_ALL=C awk '
    /^\[maxwell\] (sm70 unknown|compute shader stopped)|GPU page fault/ { fault = 1 }
    /^SAMPLE_RESULT / { if (fault) { sub(/ rc=0 /, " rc=0 gpu=fault "); } print; fault = 0 }')
printf '%s\n' "$results"
total=$(printf '%s\n' "$results" | grep -c 'rc=' || true)
passed=$(printf '%s\n' "$results" | grep 'rc=0 ' | grep -vc 'gpu=fault' || true)
echo "SAMPLES $passed of $total passed"
[ "$status" = 0 ] && [ "$total" -gt 0 ] && [ "$passed" = "$total" ]
