# NVIDIA Jetson Orin Nano 4GB

`--board jetson-orin-nano-4gb`, experimental.

The Tegra234 target boots an arm64 Linux kernel directly using a generated
device tree. The bring-up configuration has 4 GiB of RAM and six Cortex-A78AE cores across two
clusters. It provides host PSCI, a GICv3 distributor and per-core redistributors,
ARM architectural timers, and a serial console on the SBSA UART at
`0x031d0000`. The CLI supports the serial runner, scripts, and GDB.

## Boot Alpine

```sh
cargo build --release -p sbc-emu
sh scripts/jetson-nano-fixture.sh cache/jetson-orin-nano orin
D=cache/jetson-orin-nano
target/release/sbc-emu run --board jetson-orin-nano-4gb \
  --kernel "$D/vmlinuz" --initrd "$D/initramfs.cpio.gz" \
  --script scripts/jetson-orin-nano-shell.txt --timeout 120
```

The fixture uses the checksummed Alpine packages shared with the Tegra210
fixture. For interactive use, omit `--script` and `--timeout`. Use
`--ram-mb 768` for a smaller interactive guest, `--smp 1` for single-core bring-up,
or `--no-jit` for the interpreter, and `--threads single|multi` to run the cores
on one host thread or one each ([below](#speed)). The scripted check expects six cores and 4 GiB.
It checks an architectural timer interrupt and a GIC IPI on every core, then
offlines and onlines CPU 5.

The initramfs also has Alpine's modules for the USB host and the devices the emulator plugs in
(xHCI, USB storage, `cdc_ether` with `af_packet` for DHCP, `uvcvideo`, `snd-usb-audio`,
`cdc-acm`); its init loads them when the board has USB (`--usb-drive`, `--usb-net`, `--camera`,
`--usb-audio`, `--usb-serial`). `scripts/jetson-orin-nano-usb.txt` and
`scripts/jetson-orin-nano-usb-net.txt` (a DHCP lease and pings over `--usb-net local`) run on it.
A fixture built before these modules has none: build it again.

## In the browser

`board.html?b=jetson-orin-nano` boots the Alpine fixture on six cores taking turns on the
page's worker thread (the CLI's `--threads single`), with 512 MiB of RAM, a USB Ethernet adapter
on the virtual network (DHCP and ping, no NAT) and a USB webcam; `reboot` starts it again as the
CLI does. `board.html?b=jetson-orin-nano-gpu` is the rover demo ([below](#vnc-copy-engine-demo)).
`tools/wasm-build.sh` stages both from `cache/jetson-orin-nano`. Neither is on the public site
yet (`tools/site-build.sh` does not build the Orin's fixtures).

```sh
sh scripts/jetson-nano-fixture.sh cache/jetson-orin-nano orin
sh demos/orin-copy/build.sh
tools/wasm-build.sh
sh tests/gpu/orin/wasm-check.sh            # add a number of seconds to soak the shell page
python3 -m http.server -d web 8791         # http://127.0.0.1:8791/board.html?b=jetson-orin-nano
```

`tests/gpu/orin/wasm-check.sh` runs what the fixtures present allow, in Node with the site's
worker and JIT: a GPU compute launch (no fixture needed; CI runs it), the rover demo, the shell
page (boot, six cores, USB webcam, DHCP and ping, a reboot), the shell, USB and USB network boot
scripts, and, with the NVIDIA fixture, the GPU ioctl, CUDA and EGL/GLES tests. A soak keeps every
core busy (shell loops, `dd | md5sum`, process churn) and asks for a heartbeat every few seconds;
it fails on a stall or on memory that keeps growing. `tests/gpu/orin/wasm-linux.mjs` runs any
native boot script in WebAssembly; the machine is set as with the CLI's options
(`SBC_ORIN_GPU=on|qt|off`, `SBC_ORIN_CORES`, `SBC_ORIN_RAM_MB`,
`SBC_ORIN_DEVICES=bpmp,tegra-uart,usb-net,camera,usb-audio,drive=IMAGE`, `SBC_ORIN_APPEND`), and
`SBC_WASM_LOG` keeps the console.

Measured on the 18-core M5 Max with two other emulators running (load around 6): the shell page
boots in 8 to 10 s; the boot scripts take 5 to 10 s each, the CUDA test 13 s and EGL 12 s of host
time.

Limits in the browser:

- RAM: wasm32 allocations stop below 2 GiB, so the guest gets at most 2047 MiB
  (`sbc_boot_orin_with` refuses more). A reboot frees the old machine's RAM before it builds
  the new one, so it works at that size too. The GL suites (`tests/gpu/run-orin-gl.sh`) are not
  tried: Mesa and LLVM, the reference renderer they compare against, make the initramfs 265 MB
  uncompressed, held twice in guest RAM while the kernel unpacks it, and the script has no
  WebAssembly mode. TensorRT is not tried
  (its initramfs is 400 MB uncompressed and the build runs for hours).
- One thread: `--threads multi` has no browser equivalent.
- Devices with a host side are not offered: NAT, the USB serial port, the device-mode port, the
  rover UART, `--camera-source`.

## Speed

`--threads single|multi` chooses how the six cores run. `single` (the default, and the only
way in the browser): they take turns on one host thread in rounds of virtual time, and a run
with the same inputs is repeatable. `multi`: a host thread per core, with the design of the
Jetson Nano's ([jetson-nano.md](jetson-nano.md#speed), `tegra234/src/mt.rs`): RAM is shared
directly, barriers and acquire/release are host fences and store-exclusive a host
compare-and-swap, TLB and instruction-cache invalidations reach the other cores before the
issuing core goes on, and the devices (GICv3 and its ICC system registers, HSP and BPMP,
the UARTs, xHCI and its USB devices, host1x, the GPU) sit behind one lock. Guest time follows
the host's clock, and runs are not repeatable. Linux ticks on the arch timer: a core asleep in
WFI waits for its timer, an interrupt or the next device event (the rover UART's receive
timeout, USB, the network). A GPU doorbell or BPMP request is served on the thread of the
core that rang it, holding the lock meanwhile. The host side of the rover UART and the USB
serial port is served between slices of about 10 ms; a slice ends early when the guest has
drained the rover UART's receive FIFO or written to it, so the link keeps its rate. A
debugger's breakpoints, watchpoints and single steps run on one thread.

CPU-bound jobs in the Alpine fixture, host seconds on an 18-core Apple M5 Max (6 performance
and 12 efficiency cores) with nothing else running (`--threads single` / `multi`), measured
before the JIT's hot counters were fixed (see below):

| Guest work | single | multi |
|---|---|---|
| one `dd if=/dev/zero bs=1M count=480 \| md5sum` | 1.39 | 1.09 |
| six of them at once | 9.17 | 1.61 |
| one busybox `sh` loop of 400,000 increments | 1.98 | 1.99 |
| six of them at once | 15.18 | 5.51 |

The shell loops scaled less because of the JIT, not the guest. Its execution counters were
direct-mapped and reset on every collision, and two busybox functions that the loop runs in
turn, 0x40004 apart, shared a counter: they reset each other and stayed in the interpreter.
Whether that happened depended on where the kernel placed busybox; it happened in every
measured `multi` run of six loops. With the counters fixed ([JIT](jit.md#the-a64-jit-on-aarch64-hosts)),
six loops of 1,000,000 iterations in `multi` took 9.9 and 10.0 s against 15.3 and 11.4 s
before (two runs each, load average 7-9, other jobs running), and the instructions the
interpreter ran fell from 0.70 and 0.37 G to 10 M. TLB shootdowns are not the cause:
in a profile of six loops, waiting for TLB broadcasts took 2.4 ms of 46 s of host CPU time, and
about 1% of the CPU time of a JetPack 6 boot. The gain depends on free host
cores: on the same Mac with other builds running (load average around 20), six parallel jobs
ran 2.5 to 3 times faster with `multi`, not 5.7 times. A core spinning in WFE keeps its host
thread busy. An idle guest costs little CPU but not nothing: with `multi`, the devices are served every
500 µs, about 2,000 host wake-ups a second even while every core sleeps in WFI.

The boot scripts (shell, rover UART, USB with BPMP and the Tegra UART driver, GPU probe and
power-on), the GPU checks (`tests/gpu/run-orin-cuda.sh`, `-ioctl`, `-egl`, `-gl` with its known
differing scenes, `-trt` with YOLOv8n's detections matching) and the JetPack stress script
([below](#a-jetpack-image-under-load)) pass in both modes. The cuda-samples check
(`tests/gpu/run-orin-samples.sh`) runs in `single` by default; `SBC_EMU` set to a wrapper that adds `--threads multi`
runs it in `multi` ([below](#nvidias-cuda-samples)).

In `single`, `--fast-time` (or `SBC_IDLE=fast-time`) keeps the time the guest got ahead of the
wall clock while it computed from being slept off at its next idle moment
([architecture.md](architecture.md#time-and-threads)). The `tests/gpu/run-orin-*.sh` runners
turn it on (`SBC_IDLE=paced` turns it off). Host seconds, A/B pairs back to back on an
Apple M5 Max shared with other builds (load 10-19), main d526925 against `--fast-time`:

| Run (`single`) | Paced (default) | `--fast-time` |
|---|---|---|
| `scripts/jetson-orin-nano-shell.txt` (Alpine boot) | 1.62 / 1.62 / 1.63 | 1.26 / 1.26 / 1.31 |
| CPU-bound jobs in the Alpine fixture (dd, six dd, sh loop, six sh loops, 3,000 fork+exec; 98.4 s of guest time) | 102.1 / 101.5 | 50.7 / 48.0 |
| `tests/gpu/run-orin-cuda.sh`, the emulator's part | 3.5 / 3.6 | 2.6 / 2.3 |
| `tests/gpu/run-orin-gl.sh` (one run each; same scenes differ in both) | 127.0 | 108.5 |

## USB

`--usb-drive IMAGE` plugs a USB stick into the board, `--camera` plugs in a webcam
([its modes](#webcam-modes)) and `--usb-audio` a sound card ([below](#usb-sound-card)).
`--camera-source SPEC` gives the webcam pictures from the host, as on the
[Jetson Nano](jetson-nano.md). The drive is copy-on-write: each boot starts from the image.

- **The controller:** sbc-emu's shared xHCI core at the Orin's XUSB host address `0x03610000`,
  on SPI 163. The device tree names it `generic-xhci`, so Linux's platform xHCI driver runs it.
  The JetPack kernel builds that driver in, together with USB storage and ext4.
- **Not modelled:** NVIDIA's XUSB firmware and the host side of the pad controller (the
  device-mode port has [its own section](#usb-device-mode-port-a-pc-on-the-usb-c-cable)).
  The webcam needs the `uvcvideo` module: the Alpine fixture has it, a JetPack kernel takes it
  from its module package.

```sh
printf SBC_EMU_USB_DRIVE > /tmp/usb.img && truncate -s 64m /tmp/usb.img
target/release/sbc-emu run --board jetson-orin-nano-4gb --bpmp on --uart-driver tegra \
  --usb-drive /tmp/usb.img --camera --usb-audio \
  --kernel cache/jetson-r3644/Image --initrd cache/jetson-orin-nano/initramfs.cpio.gz \
  --script scripts/jetson-orin-nano-usb.txt --timeout 300
```

The script reads the drive's first bytes through `/dev/sda`, finds the camera in sysfs and the
sound card in `/proc/asound/cards`.

The root hub has five USB 2.0 ports, one device each (there is no hub model): the drive on port 1,
the camera on 2, the Ethernet adapter on 3, the serial port on 4 and the sound card on 5. Its four
USB 3.0 ports stay empty.

### Webcam modes

The webcam offers what a common USB 2.0 webcam does, and Linux's `uvcvideo` negotiates the mode
with the camera's probe and commit controls (an unknown format or frame becomes the default, an
interval the nearest offered):

| Format | Sizes | Frames a second |
|---|---|---|
| YUYV (format 1, the default) | 640×480 (the default), 320×240 | 30, 15 |
| YUYV | 1280×720 | 10, 5 (what a real one fits in USB 2.0) |
| MJPEG (format 2) | 640×480, 320×240, 1280×720 | 30, 15 |

The frames come at the mode's rate in guest time, over one bulk endpoint. MJPEG frames are baseline
JPEG (4:2:2, quality 85), made by a small encoder in `emu-core/src/jpeg.rs` that also runs in the
browser build. `--camera-source` feeds every mode: ffmpeg scales the host's pictures to a 1280×960
source picture, which the camera scales down for the 4:3 sizes and crops to its middle rows for
1280×720, as a webcam's sensor does. OpenCV's V4L2 backend (`cv2.VideoCapture`) prefers YUYV; ask
for MJPEG with `CAP_PROP_FOURCC`, or in GStreamer with `image/jpeg` caps.

### USB sound card

`--usb-audio` plugs in a USB sound card: USB Audio Class 1.0 at full speed, which the JetPack
kernel's built-in `snd-usb-audio` runs. It has a stereo speaker output and a mono microphone input,
16-bit, at 48, 44.1 or 16 kHz, each on an isochronous endpoint with a sampling-rate control, and
mute and volume controls (ALSA's `Speaker Playback` and `Mic Capture`).

- `--audio-out FILE.wav` keeps what the guest plays, with the speaker's mute and volume applied,
  as 48 kHz stereo whatever rate the guest plays at (any other path gets raw 16-bit little-endian
  48 kHz stereo, for a named pipe and a live player).
- `--audio-in FILE.wav` (16-bit PCM, any rate, mixed to mono) is what the microphone hears: from
  its beginning each time the guest starts recording (selects the streaming interface), then
  silence; silence without it.

The descriptors follow the cheap "USB PnP Audio Device" dongles (Solid State System's SSS1629 and
C-Media's CM108 have this shape): an AudioControl interface with USB streaming → feature unit →
speaker and microphone → feature unit → USB streaming, then one AudioStreaming interface each way,
alternate setting 0 empty and 1 streaming; the speaker endpoint is adaptive, the microphone's
asynchronous, both every 1 ms frame. The dongles' HID buttons and microphone monitor mixer are left
out. The strings are those of the dongle on Waveshare's UGV Rover, which their `audio_ctrl.py`
names in its PulseAudio sink (`alsa_output.usb-Solid_State_System_Co._Ltd._USB_PnP_Audio_Device_000000000000-00.analog-stereo`);
ALSA calls the card `Device`. The vendor and product IDs are sbc-emu's (`1209:0007`), so no
vendor quirk in `snd-usb-audio` applies.

Isochronous transfers are the xHCI core's (`peripherals/src/xhci.rs`): an isochronous endpoint
runs one TD per service interval of guest time from its first doorbell (Start Isoch ASAP), each
with its transfer event, so the guest plays and records in real (guest) time. A ring that runs
dry stops the endpoint's schedule until the next doorbell. Other endpoints work as before.

**The ALSA card number.** Waveshare's `ugv_jetson/asound.conf` makes card 3 the default
(`pcm.!default {type hw card 3}`). The image's saved mixer state (`/var/lib/alsa/asound.state`,
from a robot) has four cards: `HDA` (the Orin's HDMI/DP audio) and `APE` (its audio processing
engine), which NVIDIA's device tree gives every Orin Nano, and two USB ones, `Camera` (the
webcam's microphone) and `Device` (the dongle, with the controls modelled here). The dongle being
card 3 fits HDA and APE taking 0 and 1 and the webcam 2. The emulated Orin has neither the HDA nor the APE (NVIDIA's device tree nodes and
their drivers are not modelled) and the webcam has no microphone, so the dongle is card 0. To
give it the robot's number without changing the image, add `snd_usb_audio.index=3` to `--append`
(`snd-usb-audio` is built into the kernel, so the module option is a kernel parameter).

```sh
target/release/sbc-emu run --board jetson-orin-nano-4gb --bpmp on --threads multi --uart-driver tegra \
  --usb-drive UGV_Rover_jetson_ros2.img --kernel Image \
  --append "... root=PARTUUID=... net.ifnames=0 snd_usb_audio.index=3" \
  --camera --usb-audio --audio-out out.wav --audio-in mic.wav
```

On Waveshare's image (`UGV_Rover_jetson_ros2.img`, unmodified) this gives:

- `aplay -l` and `arecord -l`: `card 3: Device [USB PnP Audio Device], device 0: USB Audio`.
- PulseAudio's default sink is the one `audio_ctrl.py` sets,
  `alsa_output.usb-Solid_State_System_Co._Ltd._USB_PnP_Audio_Device_000000000000-00.analog-stereo`,
  with the profile `output:analog-stereo+input:mono-fallback`.
- Their `app.py`, started from cron, plays its `robot_started` sound into `out.wav`; so does a
  plain `aplay x.wav` (through PulseAudio, which holds the card: `aplay -D plughw:3` reports it busy
  while PulseAudio plays).
- `arecord -D plughw:3,0 -f S16_LE -r 48000 -c 1 -d 3 y.wav` records `mic.wav`.
- Their camera code (`cv2.VideoCapture(-1)` at 640x480) gets YUYV frames; `app.py`'s
  `/video_feed` streams them. With `app.py` stopped, `gst-device-monitor-1.0 Video/Source` lists
  the modes above, `gst-launch-1.0 v4l2src ! image/jpeg,width=1280,height=720 ! ...` and OpenCV
  with `CAP_PROP_FOURCC` `MJPG` grab 1280x720 JPEG frames. The image has neither `v4l2-ctl` nor
  `ffmpeg`.

### Booting a full JetPack image from the drive

The drive can hold a whole JetPack root filesystem, such as a vendor's ready-made image. Boot
that image's own kernel (`/boot/Image` on its `APP` partition) with
`root=PARTUUID=<APP's PARTUUID> rootwait rootfstype=ext4`. The image's own command line
(extlinux.conf's `APPEND`, without UEFI's `${cbootargs}`) works unchanged: its
`console=ttyTCU0,115200` is the [Tegra Combined UART](#console-ttytcu0). `console=ttyAMA0` with
`earlycon=pl011,mmio32,0x031d0000` still works too, and shows the kernel's first messages
earlier.

On a real Orin, `${cbootargs}` is what UEFI (L4TLauncher) puts there from the device tree's
`/chosen/bootargs`; on JetPack 6 that adds no console or earlycon, only firmware bookkeeping such
as `bl_prof_dataptr=`/`bl_prof_ro_ptr=` (the boot profiler's carve-outs), which sbc-emu does not
have.

Such images are often cut short after their last partition: the GPT describes the original disk,
which can be larger than the file. Linux rejects a GPT whose usable area (`LastUsableLBA`) runs past
the end of the disk, so sbc-emu presents the drive at the size the GPT gives: the usable area, the
backup partition entries and the backup header. The extra sectors read as zeros.

### A JetPack image under load

`scripts/jetson-orin-nano-jetpack-stress.txt` logs in to such an image (jetson/jetson) and loads
all six cores: six `gcc -O2` builds of one generated 3000-function C program at once, whose
programs must print the same sum; six `dd | md5sum` pipelines; Python's sqlite3 and hashlib; a
60 s `stress-ng --verify` run of CPU, memory and pipe stressors if the image has stress-ng; no
oops, lockup, RCU stall or hung task in the kernel log. Then it reboots the guest and logs in
again.

```sh
target/release/sbc-emu run --board jetson-orin-nano-4gb --bpmp on --gpu on --threads multi \
  --uart-driver tegra --usb-drive UGV_Rover_jetson_ros2.img --kernel Image --initrd initrd \
  --append "root=PARTUUID=8600166a-556f-4e5d-809c-f1f87429d466 rw rootwait rootfstype=ext4 console=ttyTCU0,115200 net.ifnames=0" \
  --script scripts/jetson-orin-nano-jetpack-stress.txt --timeout 3000
```

On Waveshare's UGV Rover image (JetPack 6.0, L4T R36.3, its own kernel and initrd) it passes in
363 s with `--threads multi` and 796 s with `--threads single` (Apple M5 Max, host load 10-15).
Also run by hand on that image with `--threads multi`: stress-ng 0.13.12 (Ubuntu 22.04's,
installed over `--net nat`) for 3 minutes, `--cpu 6 --cpu-method all --vm 2 --vm-bytes 128M --hdd 1
--verify` then `--matrix 6 --switch 2 --pipe 2 --verify`, both successful; `nvpmodel -q` (10W),
`jetson_clocks --show`, `tegrastats`; and NVIDIA's cuda-samples (built with `PTX_ISA=7.8`, below)
on the image's own R36.3 driver stack (CUDA 12.2 with CUDA 12.6's runtime): `deviceQuery`,
`vectorAdd`, `matrixMul`, `simpleAtomicIntrinsics`, `reduction`, `bandwidthTest`,
`cudaTensorCoreGemm` (checked against the CPU) and the idle test pass, 99 s from power-on to the
last result. With `--net nat` the guest's clock jumps when timesyncd gets the
time from sbc-net's SNTP server, as on a module without its RTC set: a stress-ng run that spans
the jump reports a run time of months.

## Console: ttyTCU0

JetPack's kernels name `console=ttyTCU0`: the Tegra Combined UART. The CPUs reach the debug UART
only through the always-on cluster's firmware (SPE), over HSP shared mailboxes. sbc-emu models that
link as NVIDIA's device tree wires it (`tegra234/src/tcu.rs`): the AON HSP (`0x0c150000`, shared
interrupts 1–4 on SPIs 133–136) and TOP0's shared mailboxes and shared interrupts 0–7 (SPIs
120–127). Linux's built-in `tegra-tcu` driver sends up to three bytes per message on AON shared
mailbox 1; the firmware side takes each at once and clears the mailbox. Typed bytes go back three at
a time on TOP0 shared mailbox 0, as the guest empties it.

Both HSP drivers work: mainline's Tegra234 entry enables interrupts only through the shared
`HSP_INT_IE` registers and never writes the mailboxes' own enables, which come out of reset set;
NVIDIA's 5.15 kernel sets those too (FULL for its receive mailbox, EMPTY off for its transmit one).

TOP0's HSP node (`hsp@3c00000`) is in the device tree on every boot, with or without `--bpmp`.
Without BPMP its doorbells have no peer: Linux's `tegra-hsp` probes and registers doorbell
channels, and a driver that rings one waits for an answer that never comes.

TCU output reaches the same host console as the SBSA UART's (`ttyAMA0`), so the terminal and
`--script`'s `wait-serial`/`serial` work with either. Input goes to the TCU when the last serial
`console=` on the kernel command line is `ttyTCU…`, else to the SBSA UART. Without `earlycon` the
kernel log appears once the TCU driver registers (about 0.4 s into boot), from the start.

## PMC scratch registers

The PMC's scratch window (`0x0c390000`, 64 KiB) is modelled as plain registers, all zero at
power-on. Unlike the board's retention registers they are also zero again after a guest reboot:
the emulator builds a new machine for it. Nothing in the emulator acts on their values. NVIDIA's `nvbootctrl` maps it through `/dev/mem`: SCRATCH `0x3cc` holds the bootloader
slots' status, `0x3a4`/`0x3a8` the rootfs A/B state (`nvbootctrl verify` clears `0x3a8`). Without it
`nv-l4t-bootloader-config.service` died with a bus error. The rest of the PMC is not modelled.

`nvbootctrl dump-slots-info` and `get-current-slot` still fail: they read UEFI variables
(`BootChainFwCurrent`, `BootChainFwStatus`, `RootfsRedundancyLevel`, … in NVIDIA's GUID
`781e084c-a330-417c-b678-38e696380cb9`) from `/sys/firmware/efi/efivars`, and the ESRT
(`/sys/firmware/efi/esrt`) for the firmware version. Those need UEFI runtime services, which a
direct kernel boot does not have. The bootloader's QSPI flash is not used by `nvbootctrl` on
JetPack 6 (UEFI owns it) and is not modelled.

## Network

`--net nat` plugs the developer kit's own Ethernet port into the virtual network: the carrier
board's (P3768) Realtek RTL8111H Gigabit controller behind the Orin's PCIe controller C8
(`pcie@140a0000`, PCI domain 8, its x2 port on the GbE UPHY's lanes), as in NVIDIA's device tree
for the board. The guest's unmodified drivers bind it as on the robot: `pcie-tegra194` brings C8
up through the BPMP (power domain `pcie_x4ca`, core clock, APB and core resets, the UPHY's
controller state) and its two P2U PHYs (`phy@3f40000`, `phy@3f50000`), trains the link and
enumerates `0008:01:00.0` (`10ec:8168` rev 15); JetPack's `r8168.ko` (NVIDIA's build of
Realtek's vendor driver 8.051.02) takes it as `eth0`, with MSI-X through the DesignWare MSI
controller (MSI and the legacy INTA work too). Mainline's `r8169` drives the same NIC model on
the Jetson Nano; on the Orin it is untested: JetPack's 5.15 kernel does not build it, and Alpine's
kernel lacks the Tegra234 PCIe host driver. Asserting PERST# (unbinding the controller, suspend)
resets the NIC, its configuration space and its MSI-X table. Behind the cable is the same virtual
network as on the other boards (sbc-net: DHCP, DNS, ICMP), and `nat` relays the guest's TCP and
UDP through the host's sockets. `--net local` keeps the network isolated. Without `--net` the
cable is unplugged: the controller is not in the device tree. `--net` turns the BPMP on.

`--hostfwd tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT` (QEMU's syntax, repeatable) forwards a
host TCP port to the guest. It needs a network with NAT: `--net nat` (or `--usb-net nat`, or
`--wifi`, below). The forward goes to the onboard port's network when `--net` is given, else to
the USB adapter's, else to the Wi-Fi's. The port is bound once for the whole run, so it keeps
working after the guest reboots.

```sh
target/release/sbc-emu run --board jetson-orin-nano-4gb --bpmp on --uart-driver tegra \
  --usb-drive JETPACK.img --kernel Image --append "... root=PARTUUID=... net.ifnames=0" \
  --net nat --hostfwd tcp::6050-:5000
```

A web server listening on the guest's port 5000 then answers at `http://127.0.0.1:6050/` on the
host. On Waveshare's UGV Rover image, NetworkManager brings "Wired connection 1" up on `eth0` with
the DHCP address, and their app (`ugv_jetson/app.py`, port 5000) shows it on the OLED as
`E:<address>`.

The NIC model (`peripherals/src/rtl8168.rs`, shared with the Jetson Nano) has the chip's
registers and indirect spaces (PHY and MAC OCP, ERI, CSI, EPHY), the PHY's state machine and
microcontroller patch handshake (the drivers load the PHY RAM code; it is kept, not run), the
eFuse MAC address (`02:53:42:4f:52:4e`, locally administered) and its ERI backup, the rings with
checksum and segmentation offload, and the timer interrupt (TCTR/TimeInt0, 125 MHz) that
`r8168` runs its receive and transmit work off. What differs from the robot: the MAC address
(the robot's is NVIDIA's, from the chip's eFuse); the controller has no SMMU (device addresses
are physical), no memory-bandwidth interconnect, dummy regulators (`vpcie3v3` is a GPIO-switched
supply on the board), and it reports 8 inbound iATU regions where the robot's reports 2; the
link is always a Gigabit full-duplex partner; wake-on-LAN, VLAN offload, jumbo frames, flow
control, ASPM's power states and the chip's VPD and extended capabilities are not modelled.
Set `SBC_NET_LOG=1` to trace the network and `SBC_PCIE_LOG=1` for unrouted PCIe accesses.

### USB Ethernet adapter

`--usb-net nat|local` plugs a USB Ethernet adapter in, on a network of its own: a CDC-ECM
device, which Linux's `cdc_ether` driver runs without a vendor driver (before the onboard port
was modelled, `--net` meant this adapter). The adapter's MAC address is universally
administered, so Linux names it `eth0` (or `eth1` next to the onboard port) with
`net.ifnames=0`, or `enx001de15b0e01` with predictable names. The kernel needs `cdc_ether`; the
JetPack kernels build it as a module, which a full root filesystem loads by itself.

Once the guest has configured the adapter, the emulator polls the network every millisecond with
`nat` (every 10 ms with `local`), like the other boards do. An idle guest therefore wakes the
emulator about 1000 times a second; so does an adapter that `cdc_ether` bound while `eth0` stays
down, because its pending link notifications keep the USB controller polling it.

## Wi-Fi

`--wifi SSID[:PASSPHRASE]` puts a Wi-Fi card in the M.2 Key E slot: a Broadcom BCM4350 (as on a
Dell DW1820A card) behind the Orin's own PCIe controller C1 (`pcie@14100000`, PCI domain 1), the
port that carries the slot on the developer kit. The guest's unmodified drivers bind it:
NVIDIA's `pcie-tegra194` brings the controller up through the BPMP (power domain, core clock,
APB and core resets, the UPHY's `MRQ_UPHY` controller state) and its P2U PHY (`phy@3e30000`),
trains the link and enumerates `0001:01:00.0`; `brcmfmac` loads `brcmfmac4350-pcie.bin` into
the card and runs it over msgbuf, and the interface is `wlan0`.

The card's firmware is not executed. When the driver releases the card's Cortex-R4, an emulated
FullMAC dongle takes its place (`peripherals/src/bcm4350/`, sharing the ioctl, event, scan, join
and WPA2 logic of `peripherals/src/bcm43455/dongle.rs`): it publishes the msgbuf shared area,
serves the control, receive-post and flow rings in guest memory, and interrupts with MSIs through
the DesignWare core's MSI controller (or, with MSI off, as with `pci=nomsi`, on the legacy INTA
line, the controller's "intr" SPI). It sees one access point, SSID, on channel 6: WPA2-PSK
with a passphrase (8 to 63 characters), open without one. Behind it is the same virtual network
as `--net` (sbc-net: DHCP, DNS, ICMP, with NAT unless `--net local`), a network of its own,
separate from the onboard port's and the USB Ethernet adapter's. `--hostfwd` goes to the Wi-Fi's
network when neither `--net` nor `--usb-net` is given. `--wifi` turns the BPMP on.

```sh
target/release/sbc-emu run --board jetson-orin-nano-4gb --bpmp on --uart-driver tegra \
  --usb-drive UGV_Rover_jetson_ros2.img --kernel Image --append "... net.ifnames=0" \
  --wifi mynet:mypassphrase
```

On Waveshare's UGV Rover image this behaves as on the robot: with no saved Wi-Fi profile in range,
their AccessPopup timer starts the `AccessPopup` hotspot (NetworkManager's AP mode with
`ipv4.method shared`; the card runs a soft AP that no station ever joins) and their app shows
`W:192.168.50.5` and `AP`. `nmcli dev wifi list` shows SSID; `nmcli dev wifi connect SSID
password PASSPHRASE` joins it (the guest's supplicant runs the four-way handshake with the
dongle), DHCP gives wlan0 an address, and the app shows it in `STA` mode. AccessPopup's later
scans (`iw dev wlan0 scan ap-force`) find the saved network and switch back to it.

What differs from the robot: the robot's card is a Realtek RTL8822CE with NVIDIA's vendor driver
(`rtl8822ce.ko`, a SoftMAC driver whose firmware, PHY and RF programming are far larger), so the
chip, driver and MAC address differ (`lspci` shows a Broadcom BCM4350, `ethtool -i wlan0` says
`brcmfmac`). The controller has no SMMU (`iommu-map` is left out of the device tree, so device
addresses are physical), no memory-bandwidth interconnect and a dummy regulator; of the other
PCIe controllers only C8 (the Ethernet chip, `--net`) is modelled, not the NVMe slots. The air is not modelled: signal
strength and rates are fixed, a scan takes 1.5 s and finds the single access point, and the
soft AP has no clients.
Set `SBC_BRCM_LOG=1` to trace the dongle's ioctls and `SBC_PCIE_LOG=1` for unrouted PCIe accesses.

## USB serial

`--usb-serial HOST:PORT` plugs a USB serial port into the board: a CDC-ACM device, which Linux's
`cdc-acm` driver shows as `/dev/ttyACM0`. USB lidars, GPS receivers and microcontroller boards
present themselves this way. The emulator connects to HOST:PORT over TCP in the background,
retrying every second until a peer listens; the board runs on meanwhile. What the peer sends, the
guest reads from the port; what the guest writes goes to the peer. A peer that goes away leaves the
port idle, and the emulator reconnects.

The guest's line coding (baud rate, framing) is kept and reported back, but it does not pace the
bytes: they arrive as the peer sends them. While no program has the port open (`cdc-acm` drops DTR
on the last close), what the peer sends is lost, as a real device's output is when nobody reads it;
so are the unread bytes when the port is closed. While the port is open, the emulator holds up to
64 KiB for the guest and reads no more from the peer until the guest has read some, so TCP holds a
faster peer back instead of losing its bytes. The other way, what the guest writes waits in the
emulator (up to 64 KiB in the port and 64 KiB more for the socket) for a slow peer; only beyond that
are bytes lost, as the emulated port cannot refuse them.

## USB device-mode port (a PC on the USB-C cable)

`--usb-device on` plugs a PC into the Orin's USB-C port, the one NVIDIA's images turn into a
USB gadget: JetPack's `nv-l4t-usb-device-mode` service makes a composite device (RNDIS and NCM
networking bridged as `l4tbr0` at 192.168.55.1, an ACM serial port, a read-only mass-storage
disk), and its runtime script serves DHCP on the bridge. On the robot you reach the Orin at
192.168.55.1 from a PC on that cable; here the emulated PC does.

- `--usb-device-fwd tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT` (repeatable, QEMU's syntax)
  forwards a host TCP port to the board's 192.168.55.1 over the cable, once the PC has its
  DHCP lease. `--usb-device-fwd tcp::12222-:22` makes `ssh -p 12222 jetson@127.0.0.1` reach the
  board's SSH server through its USB gadget. The port is bound once for the whole run, so it
  keeps working after the guest reboots (`scripts/jetson-orin-nano-usb-device-reboot.sh` checks
  this).
- `--usb-device-serial HOST:PORT` listens for a terminal on the gadget's serial port (the
  board's `/dev/ttyGS0`, where JetPack runs a login): `nc 127.0.0.1 PORT` is the PC's
  `/dev/ttyACM0`. One client at a time. The PC reads the port only while a client is
  attached and keeps up with it, so the board's output waits in the gadget until then and
  none of it is lost (the login prompt shows up when you connect).

Both imply `--usb-device on`, which needs BPMP (on by default with it). An unmodified
JetPack 6 image (Waveshare's UGV Rover image, L4T R36.3) comes up as on the robot:
`tegra-xudc` binds as `/sys/class/udc/3550000.usb`, the role switch
`/sys/class/usb_role/usb2-0-role-switch` reads `device`, the gadget reaches `configured`,
`l4tbr0` holds 192.168.55.1/24 with `usb0` (RNDIS) and `usb1` (NCM) in it, and the PC leases
192.168.55.100 from the board's `dhcpd`. The PC prints `[usb-device]` lines when it has
enumerated the gadget and when it takes its lease.

The model (`tegra234/src/xudc.rs`, `tegra234/src/usb_pc.rs`):

- **The controller:** the XUSB device controller at `0x03550000` (FPCI window `0x03558000`,
  SPI 166), as `drivers/usb/gadget/udc/tegra-xudc.c` programs it: its event ring of two
  segments, endpoint contexts in memory, a transfer ring per endpoint, the doorbell, endpoint
  halt and pause, the port's status and change bits. SETUP packets reach the driver as
  setup-packet events. A full event ring holds the controller up, as a transfer completes only
  with its event written: while events wait for room, no transfer is taken (the endpoints
  NAK), the PC's next SETUP waits, and a port status change already waiting is not queued
  again. The driver's `ERDP` write that frees the ring restarts the endpoints held up.
- **The pad controller** (`0x03520000`, AO `0x03540000`): registers that keep what is written,
  tracking calibration done at once. Its VBUS override is the cable's VBUS for the controller.
  BPMP provides the USB clocks, the pad controller's reset and the XUSBA/XUSBB power domains;
  the fuse block is in the device tree for the pad calibration.
- **The cable:** the device tree starts port usb2-0 in the device role
  (`role-switch-default-mode = "peripheral"`). On the module a Type-C controller (FUSB301 on
  I²C) switches the role when a cable goes in; that chip is not modelled, so the PC is always
  plugged in. The link is high speed (the device tree gives the controller no USB3 PHY).
- **The PC:** a USB host that enumerates the gadget as Linux does and drives two of its
  functions: NCM (NTB16 transfer blocks; ECM if a gadget offers that instead) and ACM (115200
  8N1, DTR raised). RNDIS and the mass-storage disk are left alone, as on a PC without an RNDIS
  driver; their endpoints are never polled. The PC's network stack is sbc-net's
  `client::Client`: a DHCP client (renewing NVIDIA's 15 s lease halfway), ARP and ping, and the
  forwards through sbc-net's NAT relay with the PC as their source. The board's connections to
  the PC are refused (nothing listens there).

Known differences from the robot: no SuperSpeed, no cable unplug or replug, the PC does not
bind RNDIS or the disk, and it has no route to the host's network for the board (the runtime
script's low-priority default route via 192.168.55.100 leads nowhere). `dnsmasq.service` fails
on that image with or without the port: it has no configuration of its own, so it tries to
listen on port 53, which `systemd-resolved` already holds (`failed to create listening socket
for port 53: Address already in use`). DHCP on `l4tbr0` comes from NVIDIA's `dhcpd`, as the
runtime script starts it.

## Rover UART

The bring-up device tree exposes Tegra UART A at `0x03100000` as `/dev/ttyS1`
through the Alpine fixture's `8250_tegra` driver. Open it at 115200 baud in raw mode.
The port is independent of the SBSA console.

Use `--rover-uart loopback` to test the port without a peer, or pass the numeric
address of the ESP32 simulator's UART TCP listener, for example
`--rover-uart 127.0.0.1:5500` with esp32sim's `--uart-tcp 127.0.0.1:5500`.
The link carries raw bytes. Start the listener before the board and keep it
running. A disconnected peer ends the run with an error.

```sh
scripts/quickstart.sh jetson-orin-nano-4gb --rover-uart loopback \
  --script scripts/jetson-orin-nano-uart.txt --timeout 60
```

The loopback script compares returned bytes for a two-byte write and a burst
larger than the RX FIFO.

### High-speed Tegra UART driver

Use `--uart-driver tegra` with a kernel built with `CONFIG_SERIAL_TEGRA`.
It binds the same MMIO port to Linux's Tegra PIO driver at `/dev/ttyTHS1`,
the device expected by the Waveshare ROS driver.

By default, the bring-up device tree provides a 115200-baud clock and a simple
reset register at `0x70000000`. The driver can warn when it tries its initial
9600-baud setting. Configure the port at 115200 baud before sending data.

The Debian kernel pinned by the Orange Pi 5 fixture has the driver built in.
Use that kernel with the Orin initramfs to run the same byte comparison through
`ttyTHS1`:

```sh
sh scripts/orangepi5-fixture.sh cache/orin-debian-kernel
sh scripts/jetson-nano-fixture.sh cache/jetson-orin-nano orin
target/release/sbc-emu run --board jetson-orin-nano-4gb \
  --uart-driver tegra --rover-uart loopback \
  --kernel cache/orin-debian-kernel/Image \
  --initrd cache/jetson-orin-nano/initramfs.cpio.gz \
  --script scripts/jetson-orin-nano-uart.txt --timeout 60
```

## HSP and BPMP

Pass `--bpmp on` to expose the HSP TOP0 doorbells and BPMP shared-memory
queues in SYSRAM. With `--uart-driver tegra`, the device tree then points UART A
to BPMP for its programmable clock and reset. The guest kernel needs the
Tegra HSP mailbox, SRAM, and BPMP drivers for this configuration.

The firmware model follows the [Linux BPMP transport](https://github.com/torvalds/linux/blob/master/drivers/firmware/tegra/bpmp-tegra186.c)
and [BPMP ABI](https://github.com/torvalds/linux/blob/master/include/soc/tegra/bpmp-abi.h).
It implements IVC reset and request/reply handling, firmware identification, and
the clock, reset, and power-domain requests for the modeled devices. Run
`cargo test -p tegra234` to exercise atomic and threaded requests over the SoC
bus, including UART clock and reset changes and GPU power gating. The Debian
fixture can boot with the generated nodes but lacks the HSP mailbox driver.

### NVIDIA kernel smoke test

Use NVIDIA's [Jetson Linux R36.4.4](https://developer.nvidia.com/embedded/jetson-linux-r3644)
arm64 `nvidia-l4t-kernel` package version `5.15.148-tegra-36.4.4-20250616085344`.
Its SHA-256 is `f26ccf85c64f9d4c36001b0d04df8c8bdd370aa173ebdcacb4f4fc3995420500`.
Extract `boot/Image` to `cache/jetson-r3644/Image`, then use the Alpine initramfs
from the Orin fixture.

```sh
target/release/sbc-emu run --board jetson-orin-nano-4gb \
  --bpmp on --uart-driver tegra --rover-uart loopback \
  --kernel cache/jetson-r3644/Image \
  --initrd cache/jetson-orin-nano/initramfs.cpio.gz \
  --script scripts/jetson-orin-nano-uart.txt --timeout 60
```

The kernel reports `tegra-bpmp bpmp: firmware: sbc-emu-tegra234` and registers
`ttyTHS1`. The script verifies the short and burst byte comparisons through
that device at 115200 baud.

## Thermal sensors, power monitor, fan and CPU frequency

With `--bpmp on`, the module's thermal, power, fan and CPU-clock hardware is there too
(`tegra234/src/power.rs`), in the places NVIDIA's device tree for the module
(`tegra234-p3768-0000+p3767-0004`) has it, so the L4T 5.15 kernel's own drivers bind and
NVIDIA's services find the sysfs files they read, unmodified, on Waveshare's UGV Rover image
(`nvpower`, `nvfancontrol`, `nvpmodel` and jtop run; see the differences below):

| Hardware | Linux driver | What the guest sees |
|---|---|---|
| BPMP thermal sensors (`MRQ_THERMAL`) | `tegra-bpmp-thermal` | `cpu-thermal`, `gpu-thermal`, `cv0-2-thermal`, `soc0-2-thermal`, `tj-thermal` |
| CPU complex (`ccplex@e000000`: NDIV registers, activity counters; `MRQ_CPU_NDIV_LIMITS`) | `tegra194-cpufreq` | `cpufreq` for cores 0-3 and 4-5, 115.2-1510.4 MHz in 76.8 MHz steps |
| I²C2 (`i2c@c240000`, PIO) with an INA3221 at 0x40 | `i2c-tegra`, `ina3221` | hwmon `ina3221` on `1-0040`: `VDD_IN`, `VDD_CPU_GPU_CV`, `VDD_SOC` |
| PWM3 (`pwm@32a0000`) and the fan | `pwm-tegra`, `pwm-fan` | hwmon `pwmfan` (`pwm1`) at `/sys/devices/platform/pwm-fan` |
| Fan tachometer (`tachometer@39c0000`) | `pwm-tegra-tachometer` | hwmon `pwm_tach` (`rpm`) |
| EMC clock cap (`nvpmodel` node, `MRQ_BWMGR_INT`) | `nvpmodel-clk-cap` | `/sys/kernel/nvpmodel_clk_cap/emc` |

The readings come from one model of the module. The cores that are not asleep in WFI, at
the clocks cpufreq chose, set the CPU rail's power (each core's executing time is accounted
between its WFI entries and wake-ups, so a core that wakes briefly counts for that time
only); the rails add up to the module's 5 V input (3.1 W while every core sleeps, about
6.2 W with all six cores busy at 1510.4 MHz; an idle shell that reads the INA3221 measures its
own core too, about 3.7-4 W); that heats the heatsink (a 40 s time constant,
28 °C air inside the rover), and the fan, spinning at up to 6000 rpm with the PWM's duty
cycle, cools it. The CPU zone rises over the heatsink with the CPU rail, so it warms within
seconds under load. The CV zones' sensors (the DLA and PVA, absent on the Orin Nano) fail
as power-gated, as on the module: jtop shows them offline. The GA10B's clocks get the
4GB module's rates (306-624.75 MHz), the table nvgpu walks for its devfreq device on silicon.

Differences from the module:

- The firmware offers no thermal trip points (it cannot message the CPUs), so Linux polls
  the zones once a second; the passive trips have no cooling maps (no CPU or GPU
  throttling). The TJ zone's active trips drive the fan when nvfancontrol does not.
- The I²C controller has no GPC DMA (`i2c-tegra` falls back to PIO, and says so).
- cpufreq uses the BPMP's table without the DT's OPP tables, so the EMC does not scale with
  the CPUs; a core's clock counts in WFI too.
- No cpuidle states, no soctherm over-current events, no BPMP debugfs (`/sys/kernel/debug/bpmp`
  is empty, so `jetson_clocks --show` has no EMC rate).
- On Waveshare's image (`--bpmp on --gpu on`), `nvpower` and `nvfancontrol` run (nvfancontrol
  in open-loop control: the image's saved `/var/lib/nvfancontrol/status` says so, as on their
  robot), `nvpmodel.service` sets the 10W mode (a oneshot unit: it exits successfully, so
  `systemctl is-active` says `inactive` as on the module), `jetson_clocks --show` lists the GPU's
  devfreq limits and jtop's service runs; jtop's Python API reports the CPUs, the GPU (devfreq
  governor `nvhost_podgov`, 306-624.75 MHz, load), the temperatures, RAM, power and the fan. These
  need the GPU on nvgpu's silicon path (see "Silicon path" below). Without `--gpu`,
  `jetson_clocks` stops at "Unknown GPU Type".
- Waveshare's app (`~/ugv_jetson/app.py`, started by cron at `@reboot`) asks jtop once, when it
  starts; under the emulator jtop's service starts later than that, because `multi-user.target`
  waits about 95 s for `nv-l4t-usb-device-mode.service` (USB device mode is not modelled), so the
  app logs "The jtop.service is not active" once per boot and shows no system information.

## Ampere GPU bring-up

`--gpu on` enables BPMP and exposes the GA10B node derived from NVIDIA's
P3767-0004 device tree. Like `tegra210/src/gpu/`, `tegra234/src/gpu/` owns the
register model. BAR0 exposes the GPU identity, PTIMER and the privileged-ring
startup handshake. BPMP controls register access and resets the register state.
Set `SBC_TRACE_GPU=1` to trace BAR0 accesses using the same switch as Tegra210.

### VNC copy-engine demo

The freestanding arm64 demo powers GA10B on through BPMP, builds a copy
channel and maps its buffers through the five-level GMMU. Each frame submits
Ampere C7B5 DMA copies over GPFIFO to compose a moving rover on a 640 × 360
framebuffer. A separate graphics channel uses a C797 color clear to render
the rover's headlamp. The guest checks both semaphores, both USERD pointers
and framebuffer contents before advancing. The emulator scans out the
framebuffer through the standard VNC server. [NVIDIA Ampere Copy B class](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/main/src/common/sdk/nvidia/inc/class/clc7b5.h)

```sh
cargo build --release -p sbc-emu
sh demos/orin-copy/build.sh
target/release/sbc-emu run --board jetson-orin-nano-4gb --smp 1 --ram-mb 256 \
  --gpu on --kernel cache/jetson-orin-nano/copy-demo.Image --vnc :7,password=orin
```

Connect a VNC viewer to `127.0.0.1:5907` with password `orin`. The demo
keeps animating until the emulator exits. The opt-in display also provides
a Linux simple-framebuffer at `0x8ff00000`.

```sh
python3 demos/orin-copy/rfb-smoke.py --output cache/jetson-orin-nano/copy-demo-vnc.png
```

The smoke client handshakes with the same VNC server over `--vnc stdio`,
decodes full and incremental RFB updates, and checks that the rover and its
headlamp moved. The first copy runlist is provisionally placed at BAR0 offset `0x800000`
for bare-metal bring-up. The copy model covers pitch-linear and block-linear
surfaces on 4 KiB and 64 KiB pages, multiline blits, component remapping and
constant fills, and one- and four-word semaphore writes. The demo uses a simple
framebuffer for scanout.

To run the same image in the site worker, build the demo and stage a local
WebAssembly build. Open `board.html?b=jetson-orin-nano-gpu` on the local site.

```sh
sh demos/orin-copy/build.sh
tools/wasm-build.sh
node tests/gpu/orin/wasm-smoke.mjs
python3 -m http.server -d web 8791
```

The Node test runs the site worker with the AArch64 JIT and checks the rover's
motion in the 640 × 360 RGBA frames it sends to the page. With the NVIDIA
fixture prepared, run `SBC_ORIN_WASM=1 sh tests/gpu/run-orin-ioctl.sh` to
boot Linux and run the same GPU tests in WebAssembly ([in the browser](#in-the-browser) has
the rest).

### Driver binding

The probe fixture stages NVIDIA's R36.4.4 `nvgpu`, dependencies, and GA10B
firmware in a second initramfs archive. The script verifies the `gk20a` driver symlink and
the `/dev/nvgpu/igpu0/power` character device. Building the fixture needs
`bsdtar` with Zstandard support, `cpio`, and `shasum`. macOS's own `bsdtar` has no
Zstandard; Homebrew's `libarchive` has (`brew install libarchive`, then put
`$(brew --prefix libarchive)/bin` first in `PATH`).

```sh
sh scripts/jetson-nano-fixture.sh cache/jetson-orin-nano orin
sh scripts/jetson-orin-nano-gpu-fixture.sh
target/release/sbc-emu run --board jetson-orin-nano-4gb --gpu on \
  --kernel cache/jetson-r3644/Image \
  --initrd cache/jetson-r3644/probe-initramfs.cpio.gz \
  --script scripts/jetson-orin-nano-gpu-probe.txt --timeout 60
```

Use `scripts/jetson-orin-nano-gpu-power.txt` in the same command to exercise
runtime power-on. NVIDIA's R36.4.4 driver returns `NVGPU_POWER_ STATUS=0` and the
fixture opens `/dev/nvgpu/igpu0/ctrl`. Run `sh tests/gpu/run-orin-ioctl.sh`
after building the fixture to check GPU characteristics, allocate a GPU
address space, and submit a copy through nvgpu. The test checks that both
words arrive across GPU page boundaries, checks the copy-engine semaphore,
and waits on the Linux sync-file fence. It also checks the guest's interrupt
counters for delivery of Host1x syncpoint threshold interrupts. On the
graphics runlist it dispatches an Ampere shader that loads a launch constant
and runs a predicated loop. It compares the four results and surrounding guard
words with CPU expectations. It
also checks clipped and channel-masked Ampere C797 color clears in both
pitch-linear and block-linear render targets. It checks that array-layer and
attachment selection preserve neighboring layers, and verifies independent
depth and stencil clears in a packed Z24S8 target. Further checks cover the
intersection of the clear rectangle, scissor and viewport, and confirm that
a stencil write mask preserves the other bits.

The GPU model exposes separate graphics and asynchronous copy runlists and
maps BAR1 through the GA10B page tables. It models Falcon firmware uploads,
the GSP startup interrupt, and the scheduler messages for context binding,
engine registration and initial domain creation. FECS also acknowledges the
driver's initial context bind and save requests. These are firmware protocol
models. The Tegra234 Host1x model supports CPU and GPU syncpoint increments
and threshold interrupts. The Ampere Compute B model dispatches QMD 3.0
workgroups on the shared Maxwell shader interpreter (`maxwell-shader`) with its SM70
decoder: 32-lane warps, shared memory and barriers, global, local and atomic memory,
and QMD-bound constant buffers. The C797 clear path shares color and
depth/stencil formats and surface layout code with the Tegra210 renderer.
[NVIDIA Ampere 3D class](https://github.com/NVIDIA/open-gpu-doc/blob/master/classes/3d/clc797.h)

### JetPack CUDA driver

`sh tests/gpu/run-orin-cuda.sh` boots NVIDIA's R36.4.4 modules and userspace.
It verifies `cuInit`, enumeration of one Orin GPU with compute capability 8.7,
context creation, device allocation, a known-value host/device round trip,
and a PTX kernel whose result is read back. NVIDIA's JIT compiler emits SM87
instructions, and the driver submits an inline QMD and waits on its semaphore.
Set `SBC_ORIN_WASM=1` when running the CUDA test to verify the same workload
with the WebAssembly emulator (the probe and the vector add, every line the native run checks). CUDA uses the Ampere copy engine for transfers and constant fills and the
compute class for inline uploads. The upload implementation is shared with
Tegra210. The fixture downloads pinned packages locally. The Tegra DRM driver creates a
render node using the Host1x/VIC discovery path, and the stock fuse driver
reports the Tegra234 A01 identity. The GPU runs on the driver's silicon path (below);
`--gpu qt` keeps NVIDIA's QT pre-silicon platform, where nvgpu boots the falcons
non-secure and without the PMU (and without devfreq).

### NVIDIA's cuda-samples

`sh tests/gpu/run-orin-samples.sh [NAME...]` builds [NVIDIA's cuda-samples](https://github.com/NVIDIA/cuda-samples)
(v12.5) for the Orin and runs them on the CUDA fixture's R36.4.4 driver: the list is
`tests/gpu/orin/samples.txt`, one boot for all of them. A sample passes when it exits with 0
and no kernel of it was stopped by the emulator (an instruction it does not know, a GPU page
fault, a timeout); each prints a `SAMPLE_RESULT` line, and the serial log is kept in
`cache/cuda-samples/run.log`.

The samples are built on the host without NVIDIA's host tools (`tests/gpu/orin/cuda-samples.sh`,
which also downloads the pinned CUDA 12.6 packages from NVIDIA's public Jetson repository):
clang (LLVM with the NVPTX target, `brew install llvm`) compiles each sample's kernels to PTX for
sm_87, `tests/gpu/orin/fatbin.py` packs the PTX in a fat binary, clang compiles the host side with
it embedded and rust-lld links it against CUDA 12.6's `libcudart.so.12`. In the guest NVIDIA's
driver JIT-compiles the PTX for SM87, as for a program built with
`nvcc -gencode arch=compute_87,code=compute_87`. The tensor-core GEMMs are built for 256 × 256 × 256
matrices (their own size is 4096 and up) with their CPU check on. `PTX_ISA=7.8` builds the
same programs for an older driver (JetPack 6.0's CUDA 12.2 takes PTX up to 8.2), into
`cache/cuda-samples/bin-ptx78`.

`tests/gpu/orin/cuda/idle` is the repository's own: a CUDA context that runs a kernel, idles
8 s (Linux runtime-suspends the GPU meanwhile), and runs it again, three times.

The list has 64 programs, and all 64 pass in `--threads single` (266-293 s on an Apple M5 Max
shared with other builds, load 5-35) and in `--threads multi` (303-335 s, load 17-30). The GPU
stays powered while they run, except for `idle`, which lets Linux runtime-suspend it.

`simpleCUBLAS` and `matrixMulCUBLAS` used to give wrong results in about one run in three. A
run of both 12 times per boot shows it every time (`--threads single`: 6-10 of 24 wrong, `multi`:
3-4 of 24; one GPU worker, `SBC_MAXWELL_THREADS=1`: none). Both use cuBLAS's SM87 SGEMM as
serial split-K: slice 1 of each tile spins, with all 32 lanes of each warp, on a semaphore in
global memory that slice 0 sets when its partial sums are stored. The GPU workers share memory
as relaxed atomic words, and a warp's load of lanes that are not consecutive was one load per
lane: when slice 0's store landed in the middle of one, some lanes saw it and the others did
not, the warp split in its spin loop, and its two halves then ran the epilogue's barriers one
after the other, out of step with the workgroup's other warps (the shared-memory staging of C
read data not yet written). A warp's load now reads each 8-byte word once (`maxwell::snapshot`,
as the GPU's one request does), and on SM70 a BAR waits for the warp's lanes that took the other
way (below). With these, 0 of 144 runs in `single` and 0 of 72 in `multi` were wrong.

The samples that pass:

- utilities and introduction: `deviceQuery`, `deviceQueryDrv`, `bandwidthTest`, `topologyQuery`,
  `vectorAdd`, `vectorAddDrv`, `vectorAddMMAP`, `asyncAPI`, `clock`, `concurrentKernels`,
  `cppIntegration`, `cppOverload`, `fp16ScalarProduct`, `matrixMul`, `matrixMulDrv`, `mergeSort`,
  `simpleAtomicIntrinsics`, `simpleCallback`, `simpleHyperQ`, `simpleMultiCopy`,
  `simpleOccupancy`, `simplePitchLinearTexture`, `simpleStreams`, `simpleSurfaceWrite`, `simpleTemplates`, `simpleTexture`, `simpleTextureDrv`,
  `simpleVoteIntrinsics`, `simpleZeroCopy`, `template`;
- concepts and features: `convolutionSeparable`, `histogram`, `inlinePTX`, `MC_EstimatePiInlineP`,
  `reduction`, `reductionMultiBlockCG`, `scalarProd`, `shfl_scan`, `sortingNetworks`,
  `streamOrderedAllocation`, `threadFenceReduction`, `binaryPartitionCG`,
  `warpAggregatedAtomicsCG`, and the tensor-core GEMMs `cudaTensorCoreGemm` (HMMA F16),
  `bf16TensorCoreGemm`, `tf32TensorCoreGemm` and `immaTensorCoreGemm` (IMMA), all four checked
  against the CPU;
- libraries: `conjugateGradientMultiBlockCG`, `lineOfSight`, and cuBLAS 12.6's own SM87 kernels
  through `simpleCUBLAS`, `matrixMulCUBLAS`, `batchCUBLAS` and `simpleCUBLAS_LU`;
- domain and performance: `BlackScholes`, `binomialOptions`, `dwtHaar1D`, `fastWalshTransform`,
  `FDTD3d`, `quasirandomGenerator`, `SobolQRNG`, `alignedTypes`, `LargeKernelParameter`,
  `transpose`; and `idle`.

Left out of the list: `systemWideAtomics` and `StreamPriorities` (NVIDIA does not support them on
aarch64), `simpleAttributes` (its kernel runs some 10^11 instructions), `interval` and `newdelete`
(NVIDIA's compiler rejects their clang-made PTX, ptxas as the driver), and the failures below.

To find instructions the decoder does not know without running a program, compile the kernels
with NVIDIA's `ptxas` and disassemble them with `nvdisasm -hex` in the guest (both are aarch64
programs from the `cuda-nvcc-12-6` and `cuda-nvdisasm-12-6` packages), then
`cargo run -p maxwell-shader --example sm70check -- LISTING` lists each unknown opcode once, with
NVIDIA's text for it. `SBC_DUMP_SHADERS=DIR` saves the code the driver's JIT made, for
`nvdisasm -b SM87`. `SBC_TRACE_COMPUTE=1` prints every compute-class method.

### Silicon path

With `--gpu on` the board reports the production Tegra234 A01 chip ID and the GA10B's fuse
block (`tegra234/src/gpu/fuse.rs`) reads as on a production module: privilege security,
the WPR and secure-source isolation on, production (non-debug) signing, and the PMU and GSP
fused to their RISC-V cores. nvgpu then takes its silicon path: it boots the GPU securely,
enables compression and clock gating, and registers its devfreq device (`devfreq_dev`,
the `gpu.0` alias, governor `nvhost_podgov`), which `jetson_clocks`, `nvpmodel` and jtop use.
NVIDIA's falcon firmware in `/lib/firmware/nvidia/ga10b` is encrypted or signed and is not
executed; the falcons are modelled at the level of the protocols nvgpu speaks with them:

- ACR on the GSP (`acr-gsp.*.prod`, `gsp.rs` and `Gpu::run_acr`): nvgpu stages the image in the
  GSP's IMEM/DMEM and starts its RISC-V core with the ACR descriptor's address in mailbox 0/1.
  The boot ROM passes, the ACR reads the descriptor, walks the non-WPR ucode blob's WPR header
  table (the light-secure falcons nvgpu packed: PMU, FECS, GPCCS) and halts with 0 in mailbox 0.
  Copying the blob into the WPR carveout and checking the PKC signatures are not modelled.
- PMU (`pmu.rs`): nvgpu writes the boot arguments' address to mailbox 0/1 and starts the
  RISC-V core; its ROM passes once the ACR has run, the core releases its priv lockdown, and the
  RTOS reads the command line (the super surface's GPU address and the PMU's instance block)
  and posts its INIT message in the super surface's message queue (SWGEN0, PMU interrupt
  vector 152). Commands are RPCs in the super surface's frame-buffer queues; each is answered in
  place with a response message. The message queue has 16 elements: while the driver leaves it
  full, the RTOS blocks on its next reply and takes no further command (the command queue's tail
  stays) until the driver frees elements. Units: ACR (WPR region, bootstrapping FECS and GPCCS from the
  WPR), PERFMON (init and its INIT event, start/stop, the load query), PG_LOADING and PG (ELPG
  pre-init/init/post-init, the FECS register-list buffer, thresholds, sub-features, allow and
  disallow with its asynchronous acknowledgement, statistics, adaptive ELPG). The PMU's hardware
  mutexes are modelled.
- FECS and GPCCS start light-secure through their CPU control aliases after the PMU's ACR unit
  bootstrapped them, and answer the existing method interface plus ELPG's register-list
  methods (size, bind instance, virtual address).
- The MMU marks the compression backing store safe once it is programmed.

Approximations: ELPG is accepted and reported allowed, but graphics is never power-gated (no
idle filter), so the residency statistics stay at zero. PERFMON's load reads 100 % for a sample
in which work was submitted and 0 % otherwise (the engines run each submission to completion
when it is rung). The fixture's initramfs loads `governor_pod_scaling.ko` before nvgpu, as
JetPack does: nvgpu's devfreq setup fails without its governor, and with `--gpu on` the
power-on (`echo 1 > /dev/nvgpu/igpu0/power`) then hangs with no console output. A fixture
built before the silicon path lacks the module: rebuild it with
`scripts/jetson-orin-nano-gpu-fixture.sh` (and delete a stale `egl-initramfs.cpio`). The
`tests/gpu/run-orin-*.sh` scripts check for the module and stop with that advice. To run an
old fixture anyway, use `--gpu qt`, or `SBC_ORIN_GPU=qt` for the test scripts (it also selects
the QT platform in the WebAssembly runs, `sbc_boot_orin_qt`); the probe and power scripts skip
modules the initramfs does not have.

### JetPack EGL and OpenGL ES

`sh tests/gpu/run-orin-egl.sh` runs NVIDIA's stock EGL and OpenGL ES stack
(`libEGL_nvidia`, `libnvidia-eglcore`) through glvnd from the same R36.4.4
packages. The probe in `tests/gpu/orin/egl.c` initializes EGL 1.5 on the
device platform, creates an OpenGL ES 2 context and a 32 × 32 pbuffer, checks
that `GL_RENDERER` reports `NVIDIA Tegra Orin (nvgpu)/integrated`, clears to
red, and reads one pixel back. Set `SBC_ORIN_WASM=1` to run it in the
WebAssembly emulator.

The driver's first submission initializes the 3D class from a long state
stream. The C797 model keeps every state method in a register file and fails
only on methods that act but are not implemented, so unsupported draws stay
visible in `SBC_TRACE_GPU=1` traces. The driver also uploads and calls MME
macros. `tegra234/src/gpu/mme.rs` executes the Turing-and-later macro
instruction set, following Mesa's `mme_tu104` simulator, including the macro
DMA methods. The instruction pointer and start addresses count three-word
instructions. Other paths the stock stack needs:

- the 2D class (902D) and inline-to-memory (A140), both reusing the Tegra210 engines;
- the graphics copy engine, which answers on subchannel 4 without `SET_OBJECT`, with
  pitch and block-linear surfaces, component remapping and constant fills;
- method packets that continue in the next GPFIFO entry;
- host `SET_REFERENCE`, legacy `SEMAPHORE_A`–`D`, and `SEM_EXECUTE` with 64-bit
  payloads, timestamps, acquire modes and reductions (an entry blocked on an acquire
  resumes at that word on the channel's next doorbell);
- the USERD push-buffer `GET` pointers, `NOTIFY`, `REPORT_SEMAPHORE_EXECUTE`,
  and the legacy 3D `SET_REPORT_SEMAPHORE_A`–`D`. GL fences poll the last of these,
  so without it the process spins at exit.

### Jetson GPU parity

Use the [Tegra210 GPU test suite](jetson-nano-gpu.md#tests) as the coverage
baseline. The current mainline [nouveau platform driver](https://github.com/torvalds/linux/blob/master/drivers/gpu/drm/nouveau/nouveau_platform.c)
does not match GA10B, so the Orin fixture uses [NVIDIA's Jetson Linux R36.4.4 driver](https://developer.nvidia.com/embedded/jetson-linux-r3644).

| Milestone | Acceptance check |
|---|---|
| Power-on | NVIDIA R36.4.4 powers on GA10B and opens its control device. The stock Host1x driver handles syncpoint threshold interrupts. |
| Memory and submission | A Linux guest submits a copy across GPU page boundaries and verifies the result, completion semaphore and Host1x-backed Linux sync-file fence. GPU fault interrupts and recovery remain pending. |
| Compute | The Linux fixture checks a known-answer Ampere shader. JetPack CUDA creates a context, transfers data and launches a JIT-compiled SM87 kernel. TensorRT 10.3 builds YOLOv8n (FP32) and its detections match ONNX Runtime's (`sh tests/gpu/run-orin-trt.sh`, `TRT_YOLO MATCH`). NVIDIA's cuda-samples run (`sh tests/gpu/run-orin-samples.sh`), the tensor-core GEMMs among them (HMMA F16, BF16 and TF32, IMMA), checked against the CPU. TensorRT's FP16 engines are untested. |
| Graphics | The stock driver submits clipped, masked and layered C797 color clears and masked block-linear depth/stencil clears. NVIDIA's stock EGL and OpenGL ES stack creates a context, clears a pbuffer and reads it back, with its MME macros executed. Draw calls run Ampere vertex and fragment shaders: the GLES 2 suite passes 23 of 25 scenes and the GLES 3 suite 31 of 49 (`tests/gpu/run-orin-gl.sh gles2test gltest`); the GLES 3.2 suite hangs after `compute_ssbo`. |
| Browser | The site worker runs the standalone rover copy demo and an Alpine shell (six cores, USB Ethernet and webcam). The stock-driver copy, compute, clear and Host1x fence tests, the full CUDA fixture (probe and vector add) and the EGL/GLES probe and triangle also pass in the WebAssembly build (`tests/gpu/orin/wasm-check.sh`). The GL suites are not tried there. |

### Known not to work

- A channel blocked on a semaphore acquire is retried only when that channel is rung
  again, so waits on another channel, the CPU or Host1x can hang
  (`cuStreamWaitEvent`, GL waiting on the copy engine).
- GPU page faults raise no fault interrupt: the GPFIFO entry stops at the faulting method.
- The SM70 decoder models convergence barriers (BSSY/BSYNC) with the Maxwell SSY/SYNC
  stack: BREAK out of nested regions, divergent `BRA.DIV`/`BRA.CONV`, and warp-level
  reconvergence before SHFL or VOTE are approximations.
  A BAR that part of a warp reaches while the rest, which took the other way at a branch, has
  not, waits for that rest (Volta's per-thread barrier); lanes that meet at the same BAR in
  the same calls go on together. Lanes that meet at different BARs or in different calls pass
  the barrier together but then go on one part after the other, each with its own calls, out
  of step with the workgroup until they meet in the same place again; the emulator says so once
  per program (`[maxwell] SM70 program ...: lanes of a warp met at a barrier in different
  places`). Every BAR form (0xb1d: a barrier number, a thread count, `BAR.ARV`/`bar.arrive`) is
  one barrier of the whole workgroup, and a `BAR.ARV` in a split warp now also waits for the
  rest of the warp, which `bar.arrive` does not do on the GPU. WARPSYNC (`__syncwarp`) is a
  no-op.
- A kernel runs to its end when its launch is submitted, on the thread that rang the doorbell, and
  holds the machine meanwhile: a kernel that spins (cuda-samples' `eigenvalues`) or does billions
  of iterations (`simpleAttributes`) stops the guest for many minutes until the emulator's
  instruction limit ends it (`compute shader stopped: Timeout`).
- cuda-samples that fail: `simpleCubemapTexture` and `simpleLayeredTexture` read wrong texels
  from cube-map and layered textures (the GL suite's `tex_array` differs too); `dct8x8`'s and
  `radixSortThrust`'s (CUB's onesweep sort) kernels write past their buffers (GPU page faults);
  `scan`'s results differ; `eigenvalues` and `UnifiedMemoryPerf` spin (above); the CUDA graph
  samples (`simpleCudaGraphs`, `jacobiCudaGraphs`, `graphMemoryNodes`, `graphMemoryFootprint`)
  hang with a channel at a semaphore acquire that nothing releases; `simplePrintf` and
  `simpleCooperativeGroups` call the driver's routines through a register (CALL.ABS.NOINC Rn,
  not decoded).
- The SM70 decoder does not know SURED/SUATOM, the bindless surface instructions, CALL.ABS on a
  register, generic LD without a uniform register (0x380), and DSETP's MIN form (only MAX was
  seen); a kernel stops at the first such
  instruction (`[maxwell] sm70 unknown`). The tensor cores' FP16/FP32 sums are made in f64 and
  rounded once per instruction, not as the hardware's adders do.
- A kernel whose uniform registers do not fit below RZ keeps them past R255 and runs
  interpreted (no JIT).
- The GLES 3.2 suite hangs after `compute_ssbo`; GLES 2 and 3 have known differing scenes.
- These SM70 decoder gaps give wrong numbers without a fault (to be fixed on `claude/orin-cuda`):
  - uniform-register writes reach only the active lanes;
  - F2FP.PACK_AB ignores its rounding bits (`.RZ` decodes as round-up, `.MERGE_C` as round-down);
  - F2F `.H1` and I2F's byte select are ignored (the low half or byte is read);
  - a bound texture's index is cut to 16 bits, so a handle in cbuf 5 reads cbuf 1;
  - `highest_reg` counts uniform registers, so a kernel's register memset is too large.
- Engine state (3D and compute) and subchannel classes are kept per channel, as the
  channel's context in memory would hold them. A channel that a runlist update or the GPU's
  reset (runtime suspend) takes out keeps them (not its engines' workers and caches) for when
  it comes back with the same id, instance block and USERD, and its USERD's GP_GET where it
  left it. A channel nvgpu unbound (CLEAR_CHANNEL in its CHRAM word, when it frees it) before
  the runlist update starts afresh unless a GPU reset came in between (runtime suspend unbinds
  every channel, then resets); so does one that never finished an entry, except through a
  reset. So two CUDA streams of one context each have their own engine state, and a new
  process that gets the same id and addresses while the old channel is still in the runlist
  inherits its state. Ampere's QMDs carry most compute state, so neither has mattered so far.

Keep GA10B register, firmware, runlist and shader decoding in the corresponding
Orin or Ampere modules. Reuse the Maxwell renderer and texture code where the
engine semantics agree. The [NVIDIA GA10B resource list](https://developer.nvidia.com/docs/drive/drive-os/6.0.8/public/drive-os-linux-sdk/common/topics/util_setup/nvgpu_device_tree.html)
and [GA10B HAL setup](https://github.com/OE4T/linux-nvgpu/blob/patches-rel-36/drivers/gpu/nvgpu/hal/init/hal_ga10b.c)
describe the hardware interfaces the driver uses.

The CPU affinities follow an
[Orin Nano Linux boot log](https://forums.developer.nvidia.com/t/orin-nano/385080).
The other hardware addresses and interrupt bindings follow the
[Linux Tegra234 device tree](https://github.com/torvalds/linux/blob/master/arch/arm64/boot/dts/nvidia/tegra234.dtsi).
