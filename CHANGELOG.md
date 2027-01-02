# Changelog

All notable changes to sbc-emu are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/). Before 1.0, a minor version may change command-line
options, snapshot formats and crate interfaces.

Numbers such as (#21) are pull requests in this repository. Work from before 2026-11-20 was merged
in an earlier repository whose history was rewritten; it is summarised here without numbers.

## [Unreleased]

### Added

- The pad sampler plays on the site (`pads/`): the release file of its own project, fetched by
  `tools/site-build.sh`.

### Changed

- The site carries no film: the pad sampler's is on YouTube.

## [0.2.0] - 2027-01-02

### Added

- New boards since 0.1.0: Raspberry Pi 3 Model B+, 3B, 3A+ and Zero 2 W, Raspberry Pi 5, NVIDIA
  Jetson Orin Nano, StarFive VisionFive 2, Radxa CM5, Radxa Zero 3W and Pollen Robotics' Microduck,
  and the Asimov 1 robot's head computer and motion control board. The README's table says what
  runs on each; most are experimental.
- Raspberry Pi 3 Model B+, 3B, 3A+ and Zero 2 W (docs/raspberry-pi-3.md): Raspberry Pi OS Lite from
  the SD card, HDMI, USB, Ethernet, Wi-Fi, Bluetooth and the VideoCore IV 3D GPU with Mesa's vc4.
- Radxa Zero 3W (`--board radxa-zero3`, docs/radxa-zero3.md): Armbian from its microSD card on an
  RK3566. Microduck (`--board microduck`, docs/microduck.md): Pollen's own image from the eMMC, with
  the robot's servo bus, camera, sound, Wi-Fi, Bluetooth and sensors, against
  [duck-sim](https://github.com/joakimeriksson/duck-sim)'s world.
- The pad sampler's page on the site (`web/pad-sampler.html`): a board built on sbc-emu in its own
  project, [rk3566-pad-sampler](https://github.com/joakimeriksson/rk3566-pad-sampler).
- The browser build's A64 JIT translates FP and Advanced SIMD, exclusives and ordered accesses, and
  keeps guest registers in locals (docs/jit.md). An audio program on the RK3566 runs about five
  times as fast. New exports: `sbc_jit_fused`, `sbc_a64_jit_diff`.
- RK3566: a board made in another crate (`rk3588::rk3566::Extension`), with its own devices and
  device tree, on the command line's runner (`sbc_emu::run_rk3566_extension`).
- USB device mode (the RK3566's DWC3): isochronous endpoints, and a music program on the simulated PC
  (`usb_pc_audio`): USB Audio 2 both ways, at the pace of the gadget's feedback, and USB-MIDI.
- `SDOT` and `UDOT` on the RK3566's Cortex-A55 (programs built with `-mcpu=cortex-a55` use them).
- The I2S/TDM controller records a board's stereo line input (`I2sTdm::line`).
- Wi-Fi on the Raspberry Pi 5 (docs/raspberry-pi-5.md, `scripts/pi5-wifi.txt`): the CYW43455 on
  `sdio2` (the Pi 4's chip model) with the SoC's GPIO bank that powers it (WL_ON) and the bank's
  L2 interrupt controller. Raspberry Pi OS's `brcmfmac` downloads its firmware, `wlan0` has the
  board's second MAC, and NetworkManager joins the `sbc-emu` (open) and `sbc-emu-wpa2` access
  points with `--net local` or `nat`. Snapshot layout `pi5-machine-v5`; older ones do not load.
- A cycle-approximate Cortex-A53 timing model for the Raspberry Pi 3 boards and the Zero 2 W
  (`--timing`, docs/a53-timing.md): in-order dual issue with the A53's latencies, branch
  prediction, the BCM2837's L1 and shared L2 caches, a stride prefetcher, TLBs that walk the
  guest's tables, DRAM latency and bandwidth. The guest's clocks read the modelled time, so a
  benchmark in the guest measures it; a report per core at exit (IPC, misses, stalls). Not
  calibrated against a board yet. `--timing-paused` keeps the JIT until the script's `timing on`
  or the guest's markers (`HINT #124`..`#127`, NOPs on the board; `tools/sbc-timing.c`) turn the
  model on, so only the measured part runs slowly.
- Lock-step snapshots (docs/lockstep.md "Snapshots"): between steps, a kernel's `snapshot`
  message saves the machine where the node stands, and `--restore "$COSIM_RESTORE"` brings it
  back in a kernel's restored run. The Asimov 1 head (`--board asimov-head`) now has snapshots:
  its HAT and its PCM2900C are in the layout `pi5-machine-v4`. The RK3588 boards' layout 8 and
  the Pi 5's v4 keep each core's last counter read, so a restored guest reads the counter as it
  would have. Runs from one snapshot repeat byte for byte. With the JIT on, a restored run is
  not nanosecond-exact against the run that saved: its compiled code starts cold, and stamps
  differ by a few ns.
- The Raspberry Pi 5's CMA pool size is written in two cells, as the firmware does. Linux no
  longer reports "invalid reg property size in 'linux,cma'".
- VisionFive 2 / Orange Pi RV GPU under Imagination's DDK 1.19 (`SBC_GPU_DDK=1`): its
  geometry, fragment and transfer jobs run. The emulated firmware decodes the DDK's client
  commands (RGXFWIF_CMDTA, CMD3D, CMDTRANSFER; layouts in docs/visionfive2.md) into the GPU
  model's render state, and the USC model gains what Imagination's compiler emits: the
  internal registers, the bitwise BYP op, F16 sample results and two configurations of the
  undocumented F16SOP. Under the DDK, window positions snap to 1/16 pixel, as measured on the
  real board. `tests/gpu/pvr-ddk/gles-tri.c` (a clear and a shaded triangle, read back) prints
  exactly what it prints on a real VisionFive 2 (`scripts/visionfive2-ddk-gles-tri.txt`).
  Compute jobs and read-modify-write updates are still skipped, so the driver stays opt-in.
  `SBC_GPU_TRACE=1` dumps the DDK's commands; `SBC_GPU_DUMP` dumps or disassembles GPU memory.
- Lock-step Ethernet (`--net lockstep`, docs/lockstep.md): a board's Ethernet port becomes the
  port `eth0` (kind `eth`) of an Agent Simulation Protocol co-simulation kernel (`--lockstep`):
  the frames the guest sends go out as `frame` events stamped when the MAC sent them, frames in
  reach the MAC at their time. The Radxa CM5, the Asimov 1 motion control board and the Orange
  Pi 5 (RK3588 GMAC), the Raspberry Pi 5 and the Asimov 1 head (RP1 macb). The Raspberry Pi 5
  now stops at a lock-step kernel's horizon and reports its next wake-up, as the RK3588 boards
  do, so it is a full lock-step node (on one host thread). Its snapshot layout is unchanged.
- VisionFive 2 / Orange Pi RV GPU: with `SBC_GPU_DDK=1`, the emulated firmware also serves
  Imagination's closed driver, DDK 1.19 (`pvrsrvkm` in StarFive's 6.6 kernel, with the real
  `rgx.fw.36.50.54.182`): it boots, passes the compatibility and alignment checks, and
  power-manages the GPU; `/dev/dri/renderD128` appears. Its fences and updates are served; its
  jobs are not run yet, so it is off by default (a desktop on it would draw nothing).
  The GPU reports one core (`MULTICORE_SYSTEM`). The JH7110 snapshot layout is version 2.
- Raspberry Pi 5 Model B (`--board pi5`, step a): a BCM2712 machine (`bcm2712/`) that boots
  Raspberry Pi OS Lite from the SD card as the Pi 5's firmware does (`config.txt`'s `[pi5]`
  sections, `kernel_2712.img`, `initramfs_2712`, the image's own `bcm2712-rpi-5-b.dtb` with
  `/memory`, `/chosen`, `/system` set and the devices not modelled disabled), or a kernel with
  `--dtb`, to a login and root shell on the debug UART (ttyAMA10) on four Cortex-A76s. The
  BCM2711's GIC-400, mailbox, SDHCI, system timer, watchdog and RNG200 at the BCM2712's
  addresses; its always-on GPIO bank (SD card detect and power), pin controllers and thermal
  sensor; 2, 4 or 8 GiB (`--ram-mb`) with the matching revision code; `--threads multi`,
  snapshots, gdb. No PCIe/RP1, Wi-Fi or display yet (docs/raspberry-pi-5.md).
- Raspberry Pi 5, step b: the PCIe root complex `pcie2`, MIP0 and the RP1 behind it
  (`bcm2712/src/pcie.rs`, `bcm2712/src/rp1/`, the device models of #144): its Ethernet (Cadence
  GEM, `macb`) on the virtual network (`--net nat|local|none`, `--hostfwd`), its two USB hosts
  (DWC3 around the generic xHCI) with the keyboard and tablet, its 54 GPIO lines (the script's
  `gpio GPIOn 1|0|float`), its interrupts as MSI-X through MIP0. The stock tree's `pcie2`, MIP0
  and the RP1's modelled blocks stay on, the rest of the RP1 goes off. In both run modes; the Pi
  5's snapshot layout is now `pi5-machine-v2` (older snapshots do not load).
- The Asimov 1 humanoid's head computer (`--board asimov-head`, experimental; replaces #148): the
  Raspberry Pi 5 with the robot's HAT (button on GPIO4 with its pull-up, LED on GPIO17, buzzer on
  GPIO27 with a tone detector; changes logged with virtual time and in `--events` as `gpio`
  events; the script commands `button press|release` and `wait-gpio`) and the TI PCM2900C USB
  audio codec on the RP1's second USB host (`--audio-in`, `--audio-out`), optionally a UVC webcam
  (`--camera`). Raspberry Pi OS from the SD card or direct boot, one thread or a thread per core;
  no snapshots (the sound card is not in their format). `emu_core::usb::Audio` takes a chip
  (`AudioChip`): the dongle as before, or the PCM2900C's descriptors, controls and 22 streaming
  settings (8- and 16-bit, mono and stereo). `scripts/pi5-head-fixture.sh` (Alpine with ALSA and
  the stock kernel's `snd-usb-audio` and `uvcvideo` modules), `scripts/pi5-head.sh`,
  `scripts/quickstart.sh asimov-head` (docs/asimov-head.md).
  `scripts/pi5-rp1.txt` (direct boot), `scripts/pi5-rp1-sd.txt` (Raspberry Pi OS from the card).
- bcm2711: `Gic::pulse`, an MSI's edge on an SPI.
- `peripherals::xhci`: snapshots.
- arm-a64: the 16 KiB translation granule (TCR TG0/TG1, ID_AA64MMFR0_EL1.TGran16 = 1), which the
  Pi 5's kernel uses; a TLBI by address drops the whole 16 KiB page. A Cortex-A76 profile without
  GICv3 system registers (`CORTEX_A76_GIC400`).
- bcm2711: the GIC-400 model takes a number of interrupt IDs (`Gic::with_lines`; the Pi 4 keeps
  256 and its snapshot layout); the firmware's default kernel names are per board
  (`Firmware::kernels`).
- StarFive VisionFive 2 v1.3B (`--board visionfive2`): the JH7110 machine of the Orange Pi RV,
  wired as this board. The board EEPROM's product ID (`VF7110B1-…`) makes U-Boot SPL pick the
  v1.3B device tree; a PHY on each of the two GMACs (the second with no cable); the eMMC socket
  on SDIO0, empty, instead of the Wi-Fi module; the microSD card detect active low; USB0's OTG
  registers with the mode straps the glue driver sets. Mainline Alpine boots directly or through
  U-Boot from the SD card, with microSD, Ethernet, USB 3.0 and NVMe (docs/visionfive2.md).
- Serial boards (every board but the Raspberry Pi 4): `--events FILE` writes the console and the
  `--script` steps as NDJSON stamped with the guest's own clock: `log` lines, `script` steps
  done and `reset`s, each with `t` in guest nanoseconds, `node` and `seq`, the event shape of the
  Agent Simulation Protocol's `events.ndjson`. Time keeps counting forward across a reset. For
  lining a board up with other simulators (a Jetson driving an ESP32 in esp32sim, say) on
  simulated rather than wall time (`cli/src/events.rs`).
- Jetson Orin Nano: the developer kit's onboard Ethernet with `--net nat|local`. The carrier's
  Realtek RTL8111H behind the Orin's PCIe controller C8 (`0008:01:00.0`, as in NVIDIA's device
  tree), driven by JetPack's `r8168.ko` (Realtek's vendor driver: PHY state and patch handshake,
  eFuse MAC backup, the TCTR/TimeInt0 timer interrupt, MSI-X), on sbc-net's network; `--hostfwd`
  reaches it. The USB Ethernet adapter that `--net` used to plug in is now `--usb-net`. The NIC
  model moved from `tegra210` to `peripherals/src/rtl8168.rs`, shared with the Jetson Nano
  (docs/jetson-orin-nano.md, "Network").
- Jetson Orin Nano: Wi-Fi with `--wifi SSID[:PASSPHRASE]`. A Broadcom BCM4350 card in the M.2
  Key E slot behind the Orin's own PCIe controller C1 (Tegra234 DesignWare with BPMP bring-up,
  iATU, MSIs), driven by the image's `pcie-tegra194` and `brcmfmac` (msgbuf, an emulated dongle
  in place of the firmware): `wlan0`, scans, open and WPA2-PSK joins, soft AP (NetworkManager's
  hotspot), sbc-net's network behind the access point (docs/jetson-orin-nano.md, "Wi-Fi").
- Jetson Nano: NVIDIA's own GPU stack. L4T R32.7.3's kernel with `nvgpu`, CUDA 10.2 and
  TensorRT 8.2 run with Debian's root; YOLOv8n through TensorRT finds what ONNX Runtime finds
  (docs/jetson-nano-cuda.md, `scripts/jetson-nano-l4t-fixture.sh`). Mesa's OpenCL and NVK run it
  too.
- Maxwell GPU: compute workgroups in 32-lane warps on several host threads (Mesa's OpenCL YOLOv8n
  54 -> 6.5 s per image); LEA, VADD, P2R, R2P and FCHK in the shader core.

- Jetson Orin Nano: a USB sound card (`--usb-audio`: USB Audio Class 1.0, stereo speaker and mono
  microphone at 48/44.1/16 kHz; `--audio-out FILE.wav`, `--audio-in FILE.wav`) on a fifth USB 2.0
  root port, so Waveshare's UGV Rover software plays and records through it. Isochronous transfers
  in the shared xHCI core (`peripherals/src/xhci.rs`), paced by guest time.
- USB webcam (every board with one): MJPEG at 320x240, 640x480 and 1280x720, and YUYV 320x240 and
  1280x720 besides the default YUYV 640x480, at 30/15 (YUYV 720p: 10/5) frames a second, chosen by
  UVC probe/commit; a baseline JPEG encoder in `emu-core/src/jpeg.rs`. `--camera-source` now
  delivers a 1280x960 picture that the camera scales or crops to the mode.
- USB webcam pictures from the host: `--camera-source avfoundation:N|v4l2:DEV|FILE` (through
  ffmpeg) on the Raspberry Pi 4 and the Jetson Nano; the Jetson Nano gets `--camera`. A demo finds
  objects in them with YOLOv8n on the emulated GPU (`demos/jetson-yolo-cam/`).

### Documentation

- Raspberry Pi 4: the 0.1.0 known limitation "Firefox (Ubuntu snap) drops some glyphs on
  text-heavy pages" was stale: the fix shipped in 0.1.0 itself (the control-list walker no longer
  cuts short lists chained through buffers above their end address, and render jobs no longer
  replay stale tile lists). No code changed now; checked again on a dense text page and GitHub
  pages against Firefox on llvmpipe, with a second unit test for the chained case (docs/gpu.md,
  "Evaluation").

### Fixed

- The CYW43455 model (Raspberry Pi 3, 4 and 5) keeps the MAC address `brcmfmac` sets with
  `cur_etheraddr`: at probe when the device tree has a `local-mac-address`, and whenever the
  interface's address is changed (`ip link set wlan0 address`, NetworkManager's cloned or
  randomised MAC). It sent from, and derived the WPA2 keys with, its own address, so a WPA2
  join failed on the Pi 5 (whose tree gives the Wi-Fi the board's address) and with a changed
  address on any of them. The Pi 3 and Pi 4 boot as before: their trees give the Wi-Fi no
  address, and the driver only reads the chip's.

- StarFive JH7110: HDMI audio under StarFive's 6.6 kernel. The I2S controller's COMP_PARAM_1
  named its 32-bit words with the wrong index (5, which Linux's DesignWare I2S driver maps to
  no format), so the HDMI sound card failed with "No matching formats"; a real VisionFive 2's
  Debian now plays through HDMI.
- StarFive JH7110 (Orange Pi RV, VisionFive 2): StarFive's own U-Boot 2021.10 and 6.6 kernel
  boot, so a real VisionFive 2's Debian card runs to its login prompt. The SD controller takes
  U-Boot's largest read (65535 blocks; it loads an 18.7 MB initrd in one), the VOUT power
  domain switching off resets the display controller (U-Boot's logo left a vblank latched
  that the 6.6 driver never acknowledged), and the L2 cache controller reports its geometry
  (StarFive's display driver sizes a cache flush from it).
- Maxwell GPU: in the browser, kernels whose threads talk through shared memory (warp-synchronous
  reductions) run in 32-lane warps instead of the shader JIT's 16 lanes.
- Jetson Nano GPU: a closed process's graphics context is no longer inherited by a new one.
- 64-bit cores: the event register is saved in snapshots, so a snapshot between SEVL and WFE
  does not make the restored WFE wait.
- arm-a64: SEV/SEVL set an event register that the next WFE consumes (a `SEVL; WFE` lock with one
  core running slept forever).
- Jetson Nano GPU: copies on an unbound subchannel 4 (NVK's) reach the copy engine.

## [0.1.0] - 2026-11-24

The first release: seven boards, four CPU cores with JITs, and the same machines in the browser.

### Host platforms

- macOS on Apple silicon and Linux on x86-64: built and tested in CI on every pull request.
  Release binaries are built for these two.
- Linux on AArch64: the AArch64 JITs run there; not tested in CI.
- Other hosts (macOS on Intel, Windows) are not tested; where no JIT backend exists, the cores
  run in their interpreters.
- Browsers: the WebAssembly build runs every board in a Web Worker
  ([joakimeriksson.github.io/sbc-emu](https://joakimeriksson.github.io/sbc-emu/)).

### Boards

- **Raspberry Pi 4 Model B** (BCM2711, four Cortex-A72): boots Raspberry Pi OS and Ubuntu 26.04
  Desktop from their unmodified SD card images (config.txt, cmdline.txt, os_prefix), or a kernel
  and initramfs. HDMI through the stock vc4 KMS driver, with HDMI audio; the V3D 4.2 GPU with
  Mesa's OpenGL ES 3.1 and Vulkan 1.3 drivers; USB through PCIe and the VL805 xHCI (keyboard,
  tablet, USB stick, UVC webcam) and the DWC2 OTG port; Gigabit Ethernet (GENET); Wi-Fi
  (CYW43455 on SDIO, open and WPA2-PSK networks) and Bluetooth LE; I2S audio; GPIO, I2C with a
  BME280, SPI with an MCP3008; RNG, thermal sensor, watchdog, DMA. 32-bit programs under the
  64-bit kernel.
- **Orange Pi 5** (RK3588S, four Cortex-A76 and four Cortex-A55), experimental: Armbian to its
  login prompt on eight cores; SD card, NVMe, USB 3.0, HDMI (VOP2), audio, Ethernet; the
  Mali-G610 GPU running Mesa's Panfrost driver (kmscube, glmark2 scenes) on HDMI; snapshots (#29).
- **Orange Pi One** (Allwinner H3, four Cortex-A7), experimental: Armbian to its login prompt;
  SD card, HDMI (DE2, TCON, DW-HDMI), USB, Ethernet; the Mali-400 GPU with Lima; snapshots (#32).
- **ASUS Tinker Board S** (RK3288, four Cortex-A12), experimental: Armbian from SD card or eMMC
  to a login on HDMI; the Mali-T760 GPU with Panfrost; RGA, I2S audio, GPIO; snapshots (#35).
- **Orange Pi RV** (StarFive JH7110, four SiFive U74, RISC-V), experimental: the board's own
  boot chain (boot ROM, U-Boot SPL, U-Boot) from SPI flash or SD card; Alpine, Xunlong's kernel
  and Canonical's Ubuntu 24.04.5 image unmodified (#10); HDMI, Gigabit Ethernet, USB 3.0, NVMe,
  Wi-Fi and Bluetooth (AP6256), audio; the PowerVR GPU with Mesa's Vulkan driver; snapshots
  (#45, #64).
- **NVIDIA Jetson Nano** (Tegra X1, four Cortex-A57), experimental: mainline Linux to a shell
  (#21); Debian 13 from the microSD card (#24, #28); PCIe and Gigabit Ethernet (RTL8111H, #30);
  USB (XUSB, #31); HDMI (tegra-drm, #34); the GM20B (Maxwell) GPU through nouveau and Mesa,
  OpenGL ES 3.2 (#36, #46, #50).
- **ESP32-S31 Function CoreBoard** (two RV32IMAC cores), experimental: Espressif's Linux flash
  image from the mask ROM to a shell; run with `sbc-emu run --board esp32s31` (#22).

### CPU cores and JITs

- Four CPU cores written for the project: 64-bit Arm (`arm-a64`, with exact floating point and
  optional Cryptographic Extension), 32-bit Arm with Thumb-2, VFPv4 and NEON (`arm-a32`), 64-bit
  RISC-V RV64GC with Sv39 (`riscv64`) and 32-bit RISC-V (`riscv-rv32`, from esp32sim).
- Block JITs to AArch64 for all four cores (RV64: #12, #18; RV32: #17).
- Block JITs to x86-64 on Linux hosts for all four cores (#59, #60, #61, #62).
- Block JITs to WebAssembly for the browser build: A64, A32/T32 (#5), RV64 (#7), RV32 (#17).
- `--threads multi` runs a host thread per guest core on the Raspberry Pi 4 and the Orange Pi 5;
  the default, one thread, is repeatable run to run.
- arm-a64: reserved FP/SIMD encodings are UNDEFINED and misaligned exclusives fault, fixing two
  JIT host crashes (#66).

### GPUs

- V3D 4.2 (Raspberry Pi 4): QPU shader cores, binner, rasterizer, TMU, TFU, compute; TFU jobs on
  their own GPU thread (#13).
- Mali-G610 (Orange Pi 5): command stream frontend, Mesa's GLES 3D pipeline (#55, #57), AFBC,
  shader and texture fidelity fixes (#68), bounds on the host memory and time a guest can make
  the model spend (#67); VOP2 plane mixing and HDR0 (#48, #65).
- Mali-T760 (Tinker Board) and Mali-400 (Orange Pi One).
- PowerVR (Orange Pi RV): Mesa's Vulkan driver; the firmware file is a stand-in the emulator
  generates.
- Maxwell GM20B (Jetson Nano): shader interpreter and a shader JIT to WebAssembly SIMD for the
  browser (#49).

### Browser

- Every board runs in the browser: Raspberry Pi 4 (with its 3D demos, #15, and your own SD card
  image, #20), Tinker Board (#5, #8), Orange Pi One (#6), Orange Pi RV (#7), Orange Pi 5 (#16),
  ESP32-S31 (#17), Jetson Nano (#38) with GPU demos (#40).
- The demo site on GitHub Pages, built from pinned downloads (#3, #4, #9).

### Debugging and snapshots

- gdb remote stub on every board: `--gdb PORT [--gdb-wait]` (#22); breakpoints and steps in
  32-bit programs under a 64-bit kernel (#26); per-core stepping and breakpoints (#33, #39, #44).
- Monitor (Ctrl-A c, after QEMU's) and `--script` files for automated runs.
- Snapshots (`savevm`/`loadvm` in the monitor, `--restore`) on the Raspberry Pi 4, Orange Pi 5,
  Orange Pi One, Tinker Board and Orange Pi RV; nothing is restored onto `--sd-persist`, and
  damaged snapshot files are refused (#37, #41, #43).

### Tooling

- `scripts/quickstart.sh BOARD` boots any board in one command from pinned, checksummed guest
  downloads (#63).
- `sbc-emu --version` (also `-V`, `version`) prints the version and the git commit it was built
  from.
- Exit status of `sbc-emu run` is the same on every board: 0 when the run ends by a quit, or when
  the guest powers off or `--timeout` / `--max-insns` runs out with no `--script` still running;
  1 on an error (a bad option for the board included) or an unfinished `--script`; 2 on an
  unknown command or board. Before, when `--timeout` ran out, the Raspberry Pi 4 exited 0 (even
  with an unfinished `--script`) and the other boards 1 (even without one); and the Raspberry
  Pi 4 exited 1 when the guest powered off, where it now exits 0 as the other boards do.
- VNC server (`--vnc :N`), port forwarding (`--hostfwd`), virtual network with NAT, WAV audio
  capture (`--audio-out`), screenshots (`--screenshot`).
- Shared SD card model keeps the last partition and the guest's writes on odd-sized images
  (#25, #27).
- Serial-console boards no longer use a whole host core while the guest is idle (#23).
- Licensed BSD 3-Clause; the crates from esp32sim keep their MIT license (#2).

### Known limitations

- Only the Raspberry Pi 4 is complete enough for regular use; the other six boards are
  experimental, and each board's page in `docs/` lists what is not modelled.
- Snapshots are not available on the Jetson Nano and the ESP32-S31.
- `--threads multi` is not repeatable run to run.
- Orange Pi 5: an XRGB buffer on a Cluster overlay plane is blended by its X byte, as the
  registers mainline Linux writes say; not checked against a real board (documented and pinned
  by a test in #65). The Mali-G610 model ignores the Attribute offset-enable bit, does not filter
  cube faces seamlessly, and CLPER does not cover lanes 4-15 of a 16-lane subgroup (listed in
  #68).
- The browser build is single-threaded and slower than the native one.
- Raspberry Pi 4: Firefox (Ubuntu snap) drops some glyphs on text-heavy pages.

[0.2.0]: https://github.com/joakimeriksson/sbc-emu/releases/tag/v0.2.0
[0.1.0]: https://github.com/joakimeriksson/sbc-emu/releases/tag/v0.1.0
