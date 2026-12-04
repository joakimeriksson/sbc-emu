# Sourced by tests/gpu/run-orin-*.sh. SBC_ORIN_GPU picks the GPU platform: on (production
# silicon, the default) or qt (NVIDIA's QT pre-silicon platform, no PMU or devfreq).
orin_gpu=${SBC_ORIN_GPU:-on}
case "$orin_gpu" in
    on | qt) ;;
    *) echo "SBC_ORIN_GPU must be on or qt" >&2; exit 1 ;;
esac
export SBC_ORIN_GPU="$orin_gpu"

# The scripts boot an uncompressed initramfs: the guest's kernel inflates a gzip'd one on one
# core (the EGL initramfs reached the shell in 2.14 s gzip'd, 1.37 s uncompressed).
# probe-initramfs.cpio.gz stays gzip'd on disk; the scripts inflate it on the host.

# check_orin_initramfs FILE: the silicon path needs governor_pod_scaling.ko (nvgpu's devfreq
# fails without it, and the power-on then hangs); fixtures built before it was added lack it.
# FILE is a gzip'd (*.gz) or an uncompressed cpio.
check_orin_initramfs() {
    [ "$orin_gpu" = on ] || return 0
    case "$1" in
        *.gz) unpack='gzip -dc' ;;
        *) unpack=cat ;;
    esac
    if ! $unpack "$1" | LC_ALL=C grep -aq 'modules/governor_pod_scaling\.ko'; then
        echo "$1 has no governor_pod_scaling.ko: it was built before the GPU's silicon path." >&2
        echo "Rebuild it with scripts/jetson-orin-nano-gpu-fixture.sh (remove a stale" >&2
        echo "egl-initramfs.cpio too), or run with SBC_ORIN_GPU=qt." >&2
        exit 1
    fi
}
