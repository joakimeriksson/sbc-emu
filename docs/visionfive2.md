# StarFive VisionFive 2 (JH7110)

`--board visionfive2` is a StarFive VisionFive 2, PCB revision v1.3B, with 8 GiB of RAM by
default, as on a real 8 GB v1.3B. `--ram-mb` changes it: `--ram-mb 4096` suits a host with
less memory. It is the same StarFive JH7110 machine as the
[Orange Pi RV](orangepi-rv.md): the four U74 harts, the clocks, the PLIC and CLINT, the microSD
slot, HDMI, the VL805 USB 3.0 controller on PCIe0, the M.2 slot on PCIe1, the AXP15060 PMIC,
the SPI NOR flash and the audio outputs are the same code. What differs is how the board is
wired, and that is all this board adds (`starfive_jh7110::Board::VisionFive2`).

Experimental. It also runs in the browser (below).

## What works

Tested with the mainline kernel (Alpine `linux-stable` 7.1.5) and the mainline device tree
`jh7110-starfive-visionfive-2-v1.3b.dtb`, both unmodified:

| What | How it was tested | Script |
|---|---|---|
| Serial shell | OpenSBI (`fw_dynamic`) and the kernel loaded as U-Boot would load them; `Machine model: StarFive VisionFive 2 v1.3B`, four harts, Sv39, 7.8 GiB free (8 GiB), four shell jobs in parallel | `scripts/visionfive2-shell.txt` |
| microSD | the card's ext4 mounts; a 2 MiB file written by the guest verifies after dropping the page cache. The card detect (GPIO41) is active low on this board | `scripts/visionfive2-board.txt` |
| Ethernet | both GMACs with a Motorcomm YT8531C each. The first port is on sbc-net's network (`--net`): `Link is Up - 1Gbps/Full`, a DHCP lease, an HTTP fetch through the NAT. The second has no cable: `carrier` 0 | `scripts/visionfive2-board.txt` |
| USB 3.0 | the VL805 on PCIe0: a `--usb-drive` stick mounts | `scripts/visionfive2-board.txt` |
| M.2 NVMe | `--nvme IMAGE` on PCIe1: the drive mounts | `scripts/visionfive2-board.txt` |
| HDMI | the firmware framebuffer under `simpledrm`, 1280x720 | `scripts/visionfive2-board.txt` |
| Boot chain | from the microSD card: the boot ROM loads U-Boot SPL 2026.10; SPL reads the board EEPROM and picks the v1.3B device tree by its product ID (`VF7110B1-…`); U-Boot prints `Model: StarFive VisionFive 2 v1.3B` and both Ethernet ports, and boots Linux from the card's `extlinux.conf`. Linux gets the EEPROM's MAC addresses on both ports | `scripts/visionfive2-uboot.txt` |

```sh
scripts/visionfive2-fixture.sh        # the kernel, OpenSBI and initramfs are the Orange Pi RV's
F=cache/visionfive2
sbc-emu run --board visionfive2 --firmware $F/fw_dynamic.bin --kernel $F/Image \
    --dtb $F/jh7110-starfive-visionfive-2-v1.3b.dtb --initrd $F/initramfs.cpio.gz
```

The initramfs is the Orange Pi RV's, so its prompt reads `orangepi-rv#`.

For the boot chain, `scripts/orangepi-rv-uboot.sh` builds U-Boot (its
`starfive_visionfive2_defconfig` knows both boards), and `scripts/visionfive2-uboot.sh` makes
a VisionFive 2 card from the Orange Pi RV's: the same SPL and U-Boot, with `extlinux.conf`
pointing at the v1.3B device tree.

## StarFive's Debian, from a real board's card

A copy of a real VisionFive 2's microSD card boots unchanged: StarFive's Debian (trixie/sid,
image 202409) with its own U-Boot SPL and U-Boot 2021.10 from the card's `spl` and `uboot`
partitions, OpenSBI 1.2 inside it, and StarFive's 6.6.20 kernel from `/boot`. It reaches
`starfive login:` in about 30 s of emulated time; logged in, `systemctl is-system-running`
says `running` with no failed units, `free -m` shows the same 7908 MiB as the real 8 GB
board, and eth0 gets its address by DHCP.

```sh
# on a Mac or Linux host, the board's card in a reader (diskN / sdX: check the size first)
sudo dd if=/dev/rdiskN of=vf2-card.img bs=4m       # Linux: if=/dev/sdX bs=4M
sbc-emu run --board visionfive2 --sd vf2-card.img
```

What that took, found on the way (each has a test):
- U-Boot loads the 18.7 MB initrd with one read of 36536 blocks through 4567 DMA
  descriptors; the SD controller now takes U-Boot's largest read (65535 blocks).
- U-Boot's boot logo leaves the display controller's interrupts on with a vblank latched.
  The VOUT power domain switching off now resets the controller, as on the chip; before, the
  6.6 driver's handler, which ignores interrupts until its first modeset, looped forever.
- The L2 cache controller reports its geometry (8 banks, 16 ways, 256 sets, 64-byte blocks);
  StarFive's display driver flushes the cache by way through the L2 zero device, sized from it.

With this image:
- **HDMI:** StarFive's DC8200 and Inno HDMI drivers set 1280x720 on the emulated monitor
  (`card0-HDMI-A-1 connected`); fbcon comes up, then GDM shows GNOME's login screen there.
  GNOME Shell renders with Mesa's software rasterizer, as on the real board (next point).
- **GPU:** StarFive's driver (DDK 1.19, built into the kernel) finds the BXE-4-32
  (`BVNC 36.50.54.182 with 1 core`). On this image it fails to load `rgx.fw.36.50.54.182`:
  the firmware is in `/lib/firmware`, but not in the initrd, and the driver asks for it before
  the root filesystem is mounted. The real board prints the same. With the firmware added to
  the initrd (`update-initramfs` with a hook that copies `rgx.fw.*` and `rgx.sh.*`), the
  driver loads the real firmware image and boots the firmware. By default the emulator does
  not answer it: the driver gives up, and GNOME Shell draws in software, so GDM's login
  screen shows on HDMI. With `SBC_GPU_DDK=1` in the environment, the emulator plays the firmware at
  DDK 1.19's interface (`powervr/src/fw.rs`, `Iface`/`ddk`): it answers the compatibility
  checks (DDK 1.19@6345021, BVNC, MIPS, build options) and the alignment checks, and serves
  the kernel command ring (power, MMU cache, cleanup, health checks). `[drm] Initialized pvr
  1.19.6345021` follows, `/dev/dri/renderD128` belongs to `pvrsrvkm`, and
  `/sys/kernel/debug/pvr/status` reports the driver and the firmware `OK`, with active power
  management cycling the GPU. Its geometry, fragment and transfer jobs run (next section):
  a GLES program renders exactly what it renders on the real board. Its compute jobs and
  read-modify-write updates are not run yet, and most of GDM's GNOME Shell's jobs, which then
  take the GPU, fault on what is not modelled, so the driver stays opt-in. A snapshot taken with it keeps
  serving the driver when restored without it.
- **Audio:** both sound cards. `speaker-test` plays a 440 Hz sine through the PWM DAC
  (`plughw:0,0`) and through HDMI (`plughw:1,0`, I2STX_4CH0 into the Inno HDMI); `--audio-out`
  captures either.
- Booting from that board's SPI flash fails, as it would on the board: the SPL copy in its
  flash fails the boot ROM's CRC check (its header says 153136 bytes, the code runs to
  160000), so that board boots from its card.

## GPU with StarFive's closed stack (DDK 1.19)

With `SBC_GPU_DDK=1`, the GPU jobs StarFive's closed GLES driver submits run on the same
hardware model as the open stack's (`powervr/src/gfx.rs`, `pds.rs`, `usc.rs`, `tpu.rs`): the
firmware decodes the DDK's own client commands into the render state the model consumes. The
reference is `tests/gpu/pvr-ddk/gles-tri.c` (a glClear to (0.1, 0.2, 0.3) and a triangle with
red, green and blue corners, 64x64 RGBA8, read back with glReadPixels). In the emulator it
prints what the real board prints, byte for byte:

```
CLEAR fnv=9769ddc5 (0,0)=1a334dff (32,32)=1a334dff (32,50)=1a334dff (14,10)=1a334dff (50,10)=1a334dff (63,63)=1a334dff
TRI fnv=3cbc60d3 (0,0)=1a334dff (32,32)=3c4182ff (32,50)=0f14dcff (14,10)=cc1e15ff (50,10)=19d115ff (63,63)=1a334dff
```

and its PPM is the real board's. A second program (a 72x40 target, another clear colour, two
overlapping triangles at odd positions with other colours) also matches the real board in
every pixel.

```sh
# the card: StarFive's Debian with the GPU firmware in its initrd (above), root logged in on
# ttyS0 (a getty autologin drop-in), and gles-tri built on a VisionFive 2 in /root
SBC_GPU_DDK=1 sbc-emu run --board visionfive2 --sd CARD.img --script scripts/visionfive2-ddk-gles-tri.txt
```

`SBC_GPU_TRACE=1` traces the jobs; under the DDK it also dumps each job command, its HWRT data
and context, and the VDM control stream, and `SBC_GPU_DUMP=va:words,...` (hexadecimal GPU
address, decimal count; a `p` or `u` after the count disassembles PDS or USC code there) dumps
GPU memory at every job.

What a glClear and a draw submit: a combined geometry + fragment kick (the geometry job's VDM
control stream has PPP state, VDM state and index lists, as Mesa's), then for glReadPixels a
transfer job that copies the render target, as 32-bit texels, to a linear buffer the driver
reads. The clear is the fragment job's clear registers (no background object); the triangle's
fragment job loads the cleared target with a background object.

The DDK's client commands (`rgx_fwif_client.h` is not in the kernel tree; sizes and register
offsets from the firmware's alignment-check table, fields from their values in traces):

| Command | Layout |
|---|---|
| geometry (RGXFWIF_CMDTA, 64 bytes) | CMDTA3D_SHARED (frame number, HWRT data at 4, two PR buffers), registers at 16: the VDM control stream base first, then the TPU border colour table |
| fragment (RGXFWIF_CMD3D, 320 bytes) | CMDTA3D_SHARED, registers at 16; offsets into them: 0 pixel output control, 4..16 four USC clear registers, 20 background depth, 24 background object values, 28 ISP AA, 32 ISP control, 36 pixel event PDS info, 44 its data, 56 the scissor table, 64 another table's address (all zeros here; by Mesa's order the depth bias table), 104 PBE words (three per render target), 232 the border colour table, 240 the background object's three PDS words, 264 the partial render's |
| transfer (RGXFWIF_CMDTRANSFER, 160 bytes) | registers at 8: 0 background object values, 4 pixel output control, 8..20 clear registers, 24 macrotile size, 28 render origin, 32 ISP control, 40 pixel event PDS info, 44 its code, 48 its data, 52 render mode, 60 screen size, 64 background PDS words, 96 PBE words (two per render target) |
| HWRT data | RGXFWIF_HWRTDATA's common part at 68 (`rgx_fwif_km.h`), whose screen size the fragment job renders at |

The evidence for each: the clear colour 0.1/0.2/0.3 as 0xff4d331a in the first clear
register; the 64x64 linear target (stride 64, clip 63x63) in the PBE words of both commands
and in the transfer's texture state; the scissor table (72x40 in the second program) at the
address in fragment register 56, indexed by the PPP's DBSC word; the PDS programs and their
data at the addresses the background, pixel event and PPP words name. The end-of-tile PDS
code of a fragment job is not in the command: the DDK's driver has the same one-instruction
program (DOUTU) at PDS heap offset 0x80 as Mesa's.

What Imagination's compiler emits that Mesa's does not (`usc.rs`):
- the internal registers `intl0..7` (special registers 36..43), per instance;
- the bitwise unit's BYP logical op, which passes ft1 on (a 32-bit immediate moved with p0
  immediate, p1 BYP, p2 LSL by 0);
- `smp` with F16 results (two channels per register);
- F16SOP, the sum-of-products unit, which Mesa's ISA description leaves undocumented: a
  14-byte op in a group without internal source selectors. Two configurations are known, by
  their whole encoding: four F32 values to two F16 pairs, and four F16 channels to an RGBA8
  pixel (rounded to nearest). Any other F16SOP encoding is a reported fault.

The rasteriser snaps window positions to 1/16 pixel before coverage and the varyings are set
up (measured: unsnapped, 352 of gles-tri's 1352 triangle pixels are one step off in a
channel; with 1/8 the second program differs in 432 pixels; with 1/16 both match). The
open stack's path does not snap, as its results have not been compared with a real board.

Not done under the DDK: compute jobs (RGXFWIF_CMD_COMPUTE, 48 bytes) and read-modify-write
updates are skipped; depth and stencil loads and stores (where the fragment command has
them is not known; a render's depth starts at the background depth in every tile); depth
bias; F16SOP configurations other than the two above; the partial-render background object;
multisampling. With GDM starting GNOME Shell on the DDK (the script's cold boot), its jobs
run, but most of them fault on what is not modelled yet (the first: a transfer job in render
mode 2, not FAST_SCALE); what it draws on HDMI has not been checked.

## GPU with the open stack

The VisionFive 2 runs the Orange Pi RV's GPU tests unchanged.
`scripts/visionfive2-fixture.sh` (which also makes the Orange Pi RV's fixture) gives the
board's firmware and device tree, then `scripts/orangepi-rv-gpu.sh` builds the GPU kernel
(kernel.org 7.1.5 with `powervr`) and the Debian userspace: mainline's `powervr` driver boots the firmware
the emulator plays, Mesa finds `PowerVR B-Series BXE-4-32 MC1`, a Vulkan compute dispatch and
an offscreen triangle come back right, and `vkcube --wsi display` shows the textured cube on
HDMI ([orangepi-rv.md](orangepi-rv.md), GPU).

```sh
G=cache/orangepi-rv/gpu F=cache/visionfive2
sbc-emu run --board visionfive2 --firmware $F/fw_dynamic.bin --kernel $G/Image \
    --dtb $F/jh7110-starfive-visionfive-2-v1.3b.dtb --initrd $G/initramfs.cpio.gz \
    --script scripts/orangepi-rv-gpu.txt      # or orangepi-rv-gpu-vkcube.txt with --hdmi-mode 640x480
```

## In the browser

`web/board.html?b=visionfive2` boots the board in a browser tab: the WebAssembly build of the
same machine (`wasm/`, `sbc_boot_vf2`) with 1 GiB of RAM, booting the Orange Pi RV page's
OpenSBI, Alpine kernel and initramfs (the files are shared: `web/assets/orangepi-rv`) with this
board's own device tree (`web/assets/visionfive2`). The initramfs's prompt names the board it
runs on (`visionfive2#`, from the device tree's model). Linux finds both Ethernet ports; the
first is on the browser's isolated network (DHCP, DNS and local services: `udhcpc` works).

```sh
scripts/visionfive2-fixture.sh && tools/wasm-build.sh   # stages web/assets/orangepi-rv and visionfive2
tools/serve.py; open 'http://127.0.0.1:8791/board.html?b=visionfive2'
SBC_BOARD=visionfive2 node tools/wasm-smoke-opirv.mjs   # the same boot, headless: the model, eth0 and eth1
```

## How it differs from the Orange Pi RV

- **Board EEPROM** (24C04 on I2C5): vendor `StarFive Technology Co., Ltd.`, product ID
  `VF7110B1-2253-D008E000-00000001` (`D008`: 8 GiB, from `--ram-mb`), PCB revision 0xb2,
  MAC addresses 6c:cf:39:5f:de:ad and :ae. U-Boot SPL picks the device tree by the product
  ID's first seven characters.
- **Second Ethernet port:** GMAC1 has a YT8531C at MDIO address 0 too. No network is behind it:
  its link stays down, as with no cable, and what it sends is dropped.
- **SDIO0** is the eMMC socket, empty: Linux reports `mmc0: Failed to initialize a
  non-removable card`, as on a board without an eMMC module. The Orange Pi RV has its Wi-Fi
  module there; the VisionFive 2 has no Wi-Fi or Bluetooth.
- **microSD card detect** (GPIO41) is active low.
- **USB0**, the Cadence USB 3.0 dual-role controller behind the USB-C port, is enabled in the
  device tree as a USB device (`dr_mode = "peripheral"`). Its OTG registers are modelled
  enough for the driver's probe: the mode straps the glue driver writes to the STG syscon,
  and the controller ready for the role asked for. Alpine's kernel has the controller's host
  driver but not its device driver, so it refuses the device strap (`Incorrect DRD
  configuration`), as it would on the board.

## Known not to work, not tried

- Canonical's Ubuntu 24.04.5 image, whose own `loader1`/`loader2` know the VisionFive 2: not
  tried yet. StarFive's Debian boots (above).
- eMMC: the socket is always empty.
- USB device mode on the USB-C port: no device controller model (the registers read back).
- Audio on Alpine's `linux-stable` with this board's device tree: not tested (it is tested
  under StarFive's Debian, above). That kernel does not build `powervr`; the GPU is tested
  on the GPU kernel above. The SPI flash boot (`--spi-flash`): the same code as on the
  Orange Pi RV, not tested on this board.
- Compared with a real 8 GB v1.3B running StarFive's Debian (its kernel log, memory map and
  device tree): the product ID in its device tree has this EEPROM's format, with `D008` for its
  8 GB, and the eMMC socket, the PHYs, the PCIe links, USB0's mode and the PMIC match. Not
  compared yet: U-Boot's own output, and the EEPROM's other bytes (this one follows U-Boot's
  format, not a dump).
