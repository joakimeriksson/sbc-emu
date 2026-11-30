#!/usr/bin/env python3
"""Pack PTX files into a CUDA fat binary (the container nvcc's `fatbinary` writes), so that a
program compiled by clang (`--cuda-host-only -Xclang -fcuda-include-gpubinary -Xclang FILE`)
registers its kernels with the CUDA runtime without NVIDIA's host tools. The driver then
JIT-compiles the PTX for the GPU when the module loads.

    fatbin.py OUT.fatbin SM FILE.ptx...     (SM: e.g. 87)

The layout follows the fat binaries in NVIDIA's own libraries (libcublas.so): a 16-byte header
(magic 0xBA55ED50, version 1, header size 16, size of what follows), then per image a 72-byte
header (kind 1 = PTX, version 0x101, header size, padded payload size, ..., PTX ISA version,
SM, flags 0x11 = 64-bit Linux) and the NUL-terminated PTX text padded to 8 bytes.
"""
import re
import struct
import sys


def ptx_entry(text: bytes, sm: int) -> bytes:
    m = re.search(rb"^\s*\.version\s+(\d+)\.(\d+)", text, re.M)
    if not m:
        raise SystemExit("no .version in PTX")
    major, minor = int(m.group(1)), int(m.group(2))
    payload = text + b"\0"
    payload += b"\0" * (-len(payload) % 8)
    header_size = 72
    header = struct.pack(
        "<HHIQIIHHIIIQQQ",
        1,  # kind: PTX
        0x101,  # format version
        header_size,
        len(payload),
        0,  # compressed size (not compressed)
        0x40,  # as NVIDIA's PTX entries
        minor,
        major,
        sm,
        0,  # name offset
        0,  # name length
        0x11,  # flags: 64-bit, Linux
        0,
        0,  # decompressed size (not compressed)
    )
    header += struct.pack("<II", 0, 0)  # no ptxas options
    assert len(header) == header_size
    return header + payload


def main() -> None:
    if len(sys.argv) < 4:
        raise SystemExit(__doc__)
    out, sm = sys.argv[1], int(sys.argv[2])
    body = b"".join(ptx_entry(open(p, "rb").read(), sm) for p in sys.argv[3:])
    with open(out, "wb") as f:
        f.write(struct.pack("<IHHQ", 0xBA55ED50, 1, 16, len(body)) + body)


if __name__ == "__main__":
    main()
