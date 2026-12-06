# StarFive VisionFive 2 (JH7110)

`--board visionfive2` is a StarFive VisionFive 2, PCB revision v1.3B, with 8 GiB of RAM by
default, as on a real 8 GB v1.3B. `--ram-mb` changes it: `--ram-mb 4096` suits a host with
less memory. It is the same StarFive JH7110 machine as the
[Orange Pi RV](orangepi-rv.md): the four U74 harts, the clocks, the PLIC and CLINT, the microSD
slot, HDMI, the VL805 USB 3.0 controller on PCIe0, the M.2 slot on PCIe1, the AXP15060 PMIC,
the SPI NOR flash and the audio outputs are the same code. What differs is how the board is
wired, and that is all this board adds (`starfive_jh7110::Board::VisionFive2`).

Experimental.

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
  management cycling the GPU. GPU jobs are not run under this driver yet: their fences and
  updates are served, the geometry, fragment, transfer and compute commands are skipped, so
  what GDM's GNOME Shell (which then takes the GPU) draws through it is not rendered: HDMI
  stays black. A snapshot taken with it keeps serving the driver when restored without it.
- **Audio:** both sound cards. `speaker-test` plays a 440 Hz sine through the PWM DAC
  (`plughw:0,0`) and through HDMI (`plughw:1,0`, I2STX_4CH0 into the Inno HDMI); `--audio-out`
  captures either.
- Booting from that board's SPI flash fails, as it would on the board: the SPL copy in its
  flash fails the boot ROM's CRC check (its header says 153136 bytes, the code runs to
  160000), so that board boots from its card.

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
- Not on the browser page.
- Compared with a real 8 GB v1.3B running StarFive's Debian (its kernel log, memory map and
  device tree): the product ID in its device tree has this EEPROM's format, with `D008` for its
  8 GB, and the eMMC socket, the PHYs, the PCIe links, USB0's mode and the PMIC match. Not
  compared yet: U-Boot's own output, and the EEPROM's other bytes (this one follows U-Boot's
  format, not a dump).
