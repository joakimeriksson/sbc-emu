#!/usr/bin/env python3
"""The Asimov 1 head's audio round trip (scripts/pi5-head-audio.sh): a known WAV goes into the
emulated PCM2900C's line input (--audio-in), the guest records it (arecord) and plays the
recording back (aplay), and what it played comes out (--audio-out). This tool makes the known
WAV and checks that the played one contains it, sample for sample (but for up to 20 ms at its
start: snd-usb-audio drops the packets that arrive before its trigger).

  pi5-head-audio.py make IN.wav           1 s of 48 kHz 16-bit stereo, integer-only (the same
                                          bytes on every host): a ramp on the left, noise on the
                                          right; prints the md5 of its samples
  pi5-head-audio.py compare IN.wav OUT.wav
"""
import hashlib
import struct
import sys

RATE = 48_000


def samples():
    out, x = [], 12345
    for n in range(RATE):
        left = ((n * 37) % 4000 - 2000) * 8
        x = (x * 1103515245 + 12345) & 0x7FFFFFFF
        right = (x >> 15) % 30000 - 15000
        out += [left, right]
    return out


def wav(data, rate=RATE, channels=2):
    body = struct.pack(f"<{len(data)}h", *data)
    fmt = struct.pack("<HHIIHH", 1, channels, rate, rate * channels * 2, channels * 2, 16)
    return b"RIFF" + struct.pack("<I", 36 + len(body)) + b"WAVEfmt " + struct.pack("<I", 16) + fmt + b"data" + struct.pack("<I", len(body)) + body


def read(path):
    b = open(path, "rb").read()
    at, fmt = 12, None
    while at + 8 <= len(b):
        tag, n = b[at:at + 4], struct.unpack("<I", b[at + 4:at + 8])[0]
        body = b[at + 8:at + 8 + n]
        if tag == b"fmt ":
            fmt = struct.unpack("<HHI", body[:8])
        elif tag == b"data":
            # a file still being written says 0 or less than it has: take what is there
            body = b[at + 8:] if n == 0 or at + 8 + n > len(b) else body
            return fmt, list(struct.unpack(f"<{len(body) // 2}h", body[:len(body) // 2 * 2]))
        at += 8 + n + (n & 1)
    sys.exit(f"{path}: no data chunk")


def main():
    if len(sys.argv) == 3 and sys.argv[1] == "make":
        data = samples()
        open(sys.argv[2], "wb").write(wav(data))
        print(hashlib.md5(struct.pack(f"<{len(data)}h", *data)).hexdigest())
    elif len(sys.argv) == 4 and sys.argv[1] == "compare":
        (_, ich, irate), want = read(sys.argv[2])
        (_, och, orate), got = read(sys.argv[3])
        if (ich, irate, och, orate) != (2, RATE, 2, RATE):
            sys.exit(f"formats: in {ich} ch {irate} Hz, out {och} ch {orate} Hz (both should be stereo at {RATE})")
        # the guest's recording may start a little into IN.wav (snd-usb-audio drops packets
        # that come before its trigger): align on a stretch 20 ms in, allow up to that much
        # missing at the start, and require every other frame
        skip_max = 2 * RATE // 50
        probe = want[skip_max:skip_max + 128]
        for off in range(0, len(got) - len(probe) + 1, 2):
            if got[off:off + 128] != probe:
                continue
            start = off - skip_max  # where IN.wav's frame 0 would be in the output
            first = max(0, -start)  # IN.wav's first frame that is there
            seen = got[start + first:start + len(want)]
            if len(seen) < len(want) - first:
                sys.exit(f"the output ends {(len(want) - first - len(seen)) // 2} frames before IN.wav does")
            bad = sum(1 for a, b in zip(want[first:], seen) if a != b)
            if bad:
                sys.exit(f"{bad} of {len(want) - first} samples differ")
            print(f"ROUNDTRIP_OK: {(len(want) - first) // 2} of {len(want) // 2} frames sample for sample"
                  f" (the recording started {first // 2} frames into IN.wav)")
            return
        sys.exit(f"the input is not in the output ({len(got) // 2} frames)")
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
