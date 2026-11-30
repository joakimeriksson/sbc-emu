#!/bin/sh
# Build NVIDIA's cuda-samples (v12.5, github.com/NVIDIA/cuda-samples) for the emulated Orin on the
# host, without NVIDIA's host tools: clang (LLVM with the NVPTX target, e.g. Homebrew's `llvm`)
# compiles each sample's kernels to PTX for sm_87 against JetPack 6.2's CUDA 12.6 headers,
# tests/gpu/orin/fatbin.py packs the PTX into a fat binary, clang compiles the host side with that
# fat binary embedded, and rust-lld links it against Debian 12's glibc and libstdc++ and CUDA's
# libcudart.so.12. In the guest, NVIDIA's driver JIT-compiles the PTX to SM87 code when the program
# loads its module, as for a program built with `nvcc -gencode arch=compute_87,code=compute_87`.
#
#   sh tests/gpu/orin/cuda-samples.sh [OUT]      (default cache/cuda-samples)
#
# Downloads (checked against the SHA-256 below) go to OUT/debs; the toolkit is unpacked into
# OUT/sysroot, the sources into OUT/src and the programs into OUT/bin/NAME (with the sample's data
# files next to it). The list of samples is tests/gpu/orin/samples.txt. CLANG picks the compiler.
# PTX_ISA=7.8 (for example) marks the PTX with that ISA version instead of 8.5 and builds into
# OUT/bin-ptx78: older drivers than JetPack 6.2's (R36.3's CUDA 12.2 takes PTX up to 8.2) JIT it.
set -eu
cd "$(dirname "$0")/../../.."
out=${1:-cache/cuda-samples}
repo=$(pwd)
suffix=${PTX_ISA:+-ptx$(echo "$PTX_ISA" | tr -d .)}
bin=$out/bin$suffix
objs_dir=$out/obj$suffix
mkdir -p "$out/debs" "$out/sysroot" "$out/src" "$bin" "$objs_dir"

clang=${CLANG:-}
if [ -z "$clang" ]; then
    for c in "$(brew --prefix llvm 2>/dev/null)/bin/clang++" "$(brew --prefix llvm@22 2>/dev/null)/bin/clang++" clang++; do
        if "$c" -print-targets 2>/dev/null | grep -q nvptx64; then clang=$c; break; fi
    done
fi
[ -n "$clang" ] || { echo "no clang with the NVPTX target: install LLVM (brew install llvm) or set CLANG" >&2; exit 1; }

# name url sha256: NVIDIA's public Jetson repository (JetPack 6.2, CUDA 12.6), Debian 12 for the
# C/C++ runtime and headers, and the samples' sources
nv=https://repo.download.nvidia.com/jetson/common/pool/main
deb=https://deb.debian.org/debian/pool/main
curand_ver=10.3.7; curand_ver=$curand_ver.68
while read -r name url hash; do
    file="$out/debs/$name"
    if [ ! -s "$file" ]; then
        curl -fL --retry 3 -o "$file.part" "$url"
        mv "$file.part" "$file"
    fi
    printf '%s  %s\n' "$hash" "$file" | shasum -a 256 -c - > /dev/null || { echo "bad checksum: $file" >&2; exit 1; }
done <<EOF
cuda-cccl.deb $nv/c/cuda-cccl/cuda-cccl-12-6_12.6.37-1_arm64.deb 0518e4f42f59d8fcc9081c331cce28b87494f2d66ae3d88a6bec35aa4fdb89d1
cuda-crt.deb $nv/c/cuda-nvcc/cuda-crt-12-6_12.6.68-1_arm64.deb b95d26f0e63f113e6e2f5b8578841644de549293679d65c70e112164d2080311
cuda-cudart.deb $nv/c/cuda-cudart/cuda-cudart-12-6_12.6.68-1_arm64.deb 54456ed3372670d6a6d7e19d5971ec234800fe620dfb822aa751bc7d80f2a516
cuda-cudart-dev.deb $nv/c/cuda-cudart/cuda-cudart-dev-12-6_12.6.68-1_arm64.deb 2ddcaeec93f2c508533f52bea7ad3f339d223d8724537e4695cf14a034b65193
cuda-driver-dev.deb $nv/c/cuda-cudart/cuda-driver-dev-12-6_12.6.68-1_arm64.deb 0c453507da39a28ca214723c8980c5a4832d8ea3e8f28dfd8ac83a1b2055dda1
cuda-nvcc.deb $nv/c/cuda-nvcc/cuda-nvcc-12-6_12.6.68-1_arm64.deb 89dbfa6e7f791221f9886de6a32871be825d0001f6c4ac5a8c12229fda39c598
cuda-nvvm.deb $nv/c/cuda-nvcc/cuda-nvvm-12-6_12.6.68-1_arm64.deb 32ba801d719a593cb35abd4aeb93c672c0a02d47539455b5780c6004f03462cd
cuda-nvtx.deb $nv/c/cuda-nvtx/cuda-nvtx-12-6_12.6.68-1_arm64.deb 99e06f439b736f8f1a44b7f11326e4eacd8fc1c78258a9ab8b9c2aed7612ca5f
cuda-profiler-api.deb $nv/c/cuda-profiler-api/cuda-profiler-api-12-6_12.6.68-1_arm64.deb 4e695d6e559f453c3e637e594d98c7b8b605a6816920ec0e5f501eda7e32818f
libcublas.deb $nv/libc/libcublas/libcublas-12-6_12.6.1.4-1_arm64.deb 3ff5d9c20e8cf1b8fd36841271846f2d2de23aaca9bf2e9213d5dac8e6488693
libcublas-dev.deb $nv/libc/libcublas/libcublas-dev-12-6_12.6.1.4-1_arm64.deb 8125eeb5502d569a19f8bf8c54fd455c2a4a722f3c571e02bfe8c6bdd3d6e800
libcurand-dev.deb $nv/libc/libcurand/libcurand-dev-12-6_${curand_ver}-1_arm64.deb cee52e65f17de85e798130a7a201e3eb8cc127586f636aac6f145db91a00fb9d
libc6.deb $deb/g/glibc/libc6_2.36-9+deb12u14_arm64.deb 01f4330719fd4f65580e16ea5a0527f372fca750e8f588d26deaf09f2d3b1cf4
libc6-dev.deb $deb/g/glibc/libc6-dev_2.36-9+deb12u14_arm64.deb 8bc395bf2ee9939f1a6ae395f974cffdcf541d98f99adfe89ce7e4bef36d159e
linux-libc-dev.deb $deb/l/linux/linux-libc-dev_6.1.176-1_arm64.deb eeca5ec13bed7206f8171fab9a48e84119dcc20cc79557f104628447a524ad10
libstdc++6.deb $deb/g/gcc-12/libstdc++6_12.2.0-14+deb12u1_arm64.deb 26e138c677a985775331373828a6c286c551ff397cb735d00e2383cb273d1cb2
libstdc++-12-dev.deb $deb/g/gcc-12/libstdc++-12-dev_12.2.0-14+deb12u1_arm64.deb b74b18927037498c10c8c5dd7a0abe132b4d90188ca5d6e899a4f777c6d52a74
libgcc-s1.deb $deb/g/gcc-12/libgcc-s1_12.2.0-14+deb12u1_arm64.deb 576926b283613db80168ddf76380a3bd877602778cf0d226caa7bfbfa71eacf3
libgcc-12-dev.deb $deb/g/gcc-12/libgcc-12-dev_12.2.0-14+deb12u1_arm64.deb c83d28b7c3397c25f15ae17783fce78716a3d7cd415940940cc2af8dc4db8d6d
cuda-samples.tar.gz https://codeload.github.com/NVIDIA/cuda-samples/tar.gz/refs/tags/v12.5 5c40cc096706045b067ec5897f039403014aa7a39b970905698466a2d029b972
EOF

sysroot=$out/sysroot
if [ ! -e "$sysroot/.done" ]; then
    for f in "$out"/debs/*.deb; do
        data=$(bsdtar -tf "$f" | sed -n '/^data\.tar/p')
        # the static libraries are not needed (and are most of the size)
        bsdtar -xOf "$f" "$data" | bsdtar -xf - -C "$sysroot" --exclude '*.a'
    done
    touch "$sysroot/.done"
fi
src=$out/src/cuda-samples-12.5
[ -d "$src" ] || tar -xzf "$out/debs/cuda-samples.tar.gz" -C "$out/src" --exclude '.vscode' --exclude '*.vcxproj*' --exclude '*.sln'

cuda=$sysroot/usr/local/cuda-12.6
rustc_path=$(rustup which rustc)
rustlib=$("$rustc_path" --print sysroot)/lib
lld="$rustlib/rustlib/$("$rustc_path" -vV | sed -n 's/^host: //p')/bin/rust-lld"
L=$sysroot/usr/lib/aarch64-linux-gnu
G=$sysroot/usr/lib/gcc/aarch64-linux-gnu/12
flags="--target=aarch64-linux-gnu --sysroot=$sysroot -O2 -fwrapv -std=c++17 -I $src/Common -I $src/Common/UtilNPP -Wno-unknown-cuda-version -Wno-deprecated-declarations"
# (-fwrapv: the samples count on signed overflow wrapping, as GCC, nvcc's host compiler, does in
# practice: simpleOccupancy compares i * i past 2^31)
# nvcc's host side has min/max overloads that clang's CUDA headers declare device-only
cuda_flags="--cuda-path=$cuda --cuda-gpu-arch=sm_87 -include $repo/tests/gpu/orin/clang-cuda-host.h"

# build NAME DIR LIBS...: every .cu and .cpp in the sample's directory, linked into OUT/bin/NAME/NAME
build() {
    name=$1 dir=$src/Samples/$2
    # (a directory under tests/: the repository's own CUDA programs)
    case "$2" in tests/*) dir=$repo/$2 ;; esac
    shift 2
    obj=$objs_dir/$name
    rm -rf "${obj:?}"
    mkdir -p "$obj" "$bin/$name"
    # The tensor-core GEMMs multiply 4096 x 4096 (and larger) matrices and check nothing unless
    # CPU_DEBUG is set: here 256 x 256 x 256, checked against the CPU.
    case "$name" in
        *TensorCoreGemm)
            cp -R "$dir" "$obj/src"
            dir=$obj/src
            sed -i.orig -e 's/^#define \([MNK]\)_TILES [0-9]*$/#define \1_TILES 16/' -e 's/^#define CPU_DEBUG 0$/#define CPU_DEBUG 1/' "$dir"/*.cu
            ;;
    esac
    objs=
    for f in "$dir"/*.cu "$dir"/*.cpp "$dir"/src/*.cu "$dir"/src/*.cpp; do
        [ -e "$f" ] || continue
        b=$(basename "$f")
        b=${b%.*}
        case "$f" in
            *.cu)
                "$clang" -x cuda $flags $cuda_flags -I "$dir" -I "$dir/inc" --cuda-device-only -S -o "$obj/$b.ptx" "$f" || return 1
                [ -n "${PTX_ISA:-}" ] && sed -i.orig "s/^\.version [0-9.]*/.version $PTX_ISA/" "$obj/$b.ptx"
                python3 -I "$repo/tests/gpu/orin/fatbin.py" "$obj/$b.fatbin" 87 "$obj/$b.ptx"
                "$clang" -x cuda $flags $cuda_flags -I "$dir" -I "$dir/inc" --cuda-host-only -fPIE \
                    -Xclang -fcuda-include-gpubinary -Xclang "$obj/$b.fatbin" -c -o "$obj/$b.o" "$f" || return 1
                ;;
            *.cpp)
                "$clang" -x c++ $flags -I "$cuda/targets/aarch64-linux/include" -I "$dir" -I "$dir/inc" -fPIE -c -o "$obj/$b.o" "$f" || return 1
                ;;
        esac
        objs="$objs $obj/$b.o"
    done
    DYLD_LIBRARY_PATH="$rustlib${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}" \
    LD_LIBRARY_PATH="$rustlib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
        "$lld" -flavor gnu -m aarch64elf --sysroot="$sysroot" -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 \
        "$L/Scrt1.o" "$L/crti.o" "$G/crtbeginS.o" $objs \
        -L "$cuda/targets/aarch64-linux/lib" -L "$cuda/targets/aarch64-linux/lib/stubs" -L "$G" -L "$L" -L "$sysroot/lib/aarch64-linux-gnu" \
        "$@" -lcudart -lstdc++ -lm -lgcc_s -lc "$G/crtendS.o" "$L/crtn.o" -o "$bin/$name/$name" || return 1
    [ -d "$dir/data" ] && cp -R "$dir/data" "$bin/$name/"
    # the driver-API samples load their kernels from NAME_kernel64.fatbin next to them
    for f in "$obj"/*_kernel.fatbin; do
        [ -e "$f" ] && cp "$f" "$bin/$name/$(basename "$f" .fatbin)64.fatbin"
    done
    return 0
}

ok=0 failed=
while read -r name dir libs _; do
    case "$name" in '#'* | '') continue ;; esac
    [ "$libs" = - ] && libs=
    if [ -n "${SAMPLES:-}" ]; then
        case " $SAMPLES " in *" $name "*) ;; *) continue ;; esac
    fi
    if [ -x "$bin/$name/$name" ] && [ "$bin/$name/$name" -nt "$repo/tests/gpu/orin/samples.txt" ]; then
        ok=$((ok + 1))
        continue
    fi
    # shellcheck disable=SC2086
    if build "$name" "$dir" $libs > "$objs_dir/$name.log" 2>&1; then
        ok=$((ok + 1))
    else
        failed="$failed $name"
        tail -5 "$objs_dir/$name.log" >&2
    fi
done < tests/gpu/orin/samples.txt
echo "built $ok samples${failed:+; failed:$failed}"
[ -z "$failed" ]
