# Raspberry Pi 5 Model B (BCM2712)

`--board pi5` is the Raspberry Pi 5 with the RP1, the I/O chip behind the BCM2712's PCIe
(`pcie2`): its Ethernet port on sbc-emu's virtual network, its two USB hosts and its GPIO
controller (the 40-pin header). It boots Raspberry Pi's own Pi 5 kernel (`kernel_2712.img`,
the one Raspberry Pi OS boots on a Pi 5, with 16 KiB pages) to a shell on the debug UART, on
four Cortex-A76 cores. It is the first step towards the
Asimov 1 humanoid's head computer (a Pi 5; plan in
[asimov-twin](https://github.com/joakimeriksson/asimov-twin), phase 8), which is
`--board asimov-head`: this machine with the robot's HAT (button, LED, buzzer) and its PCM2900C
USB audio codec ([asimov-head.md](asimov-head.md)).

## Run it

```sh
scripts/quickstart.sh pi5
# or, by hand:
sh scripts/pi5-fixture.sh                 # cache/pi5: Raspberry Pi's kernel and DTB, Alpine
sbc-emu run --board pi5 --kernel cache/pi5/Image --initrd cache/pi5/initramfs.cpio.gz
```

It reaches the `pi5#` shell after about 1.6 s of virtual time (about a second on an M-series
Mac). Options: `--smp N` (1 to 4, all four by default), `--ram-mb` (256 to 8192; 2048 by
default), `--append` (the kernel command line), `--dump-dtb`, `--restore`/`--snapshot`, `--gdb`,
`--script`, `--timeout`, `--no-jit`, `--usb-drive IMAGE` (a USB stick, below), and for the Ethernet port `--net nat|local|none` (as on
the other boards: `nat`, the default, relays the guest's TCP and UDP to the host's network;
`local` is sbc-net's virtual network alone, its gateway, DHCP and DNS; `none` leaves the cable
out; `lockstep` plugs it into a lock-step kernel's wire as the port `eth0`, with `--lockstep`:
[lockstep.md](lockstep.md) "Ethernet") and `--hostfwd tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT`. `SBC_TRACE_NET=1` logs
frames. In a script, `gpio GPIO17 1|0|float` drives an RP1 GPIO from outside. The cores take turns on one host thread (no
`--threads multi` yet), so a run is repeatable. The board is a lock-step node like the others
(`--lockstep`, [lockstep.md](lockstep.md)); it stops at the kernel's horizon and tells it its
next wake-up, so inputs reach it at their exact time.

## What is modelled

| Part | State | Notes |
|---|---|---|
| 4× Cortex-A76 | yes | `arm-a64` with the RK3588's A76 profile (same reduced ISA feature set), this chip's revision (MIDR 0x414fd0b1, r4p1) and no GICv3 system registers (ID_AA64PFR0_EL1.GIC = 0: the GIC-400's CPU interface is memory-mapped). MPIDR Aff1 = core (`reg = <0x100>` is core 1), as on the board |
| 16 KiB pages | yes | the stock Pi 5 kernel is built with `CONFIG_ARM64_16K_PAGES`: `arm-a64`'s MMU walks the 16 KiB granule (below) |
| PSCI 1.1 | yes | the host's, as Trusted Firmware-A provides it: CPU_ON/OFF, AFFINITY_INFO, SYSTEM_OFF/RESET |
| GIC-400 (GICv2) | yes | the Pi 4's model (`bcm2711::gic`): distributor at 0x10_7fff_9000, CPU interface at 0x10_7fff_a000; 320 interrupt lines, as the BCM2712's (the model's line count is a parameter: the Pi 4 keeps 256 and its snapshot layout, see below) |
| Generic timer | yes | 54 MHz, PPIs 13, 14, 11, 10 |
| Debug UART (`uart10`) | yes | the PL011 at 0x10_7d00_1000 (SPI 121), Linux's `ttyAMA10`, as on the 3-pin connector between the HDMI ports; `peripherals::pl011` |
| Hardware RNG (RNG200) | yes | `bcm2711::periph::Rng200` at 0x10_7d20_8000; `/dev/hwrng` |
| RAM | 256 MiB to 8 GiB | at 0, one region |
| SD card (`sdio1`, `brcm,bcm2712-sdhci`) | no | boot is direct (`--kernel`, `--initrd`); a disk image goes on `--usb-drive` |
| PCIe root complex `pcie2` | yes | `bcm2712/src/pcie.rs`: `brcm,bcm2712-pcie` at 0x10_0012_0000 (`pcie-brcmstb`'s BCM7712 registers): the bridge's reset, PERST#, the link (x4 at 5 GT/s), the root port's configuration space (14e4:2712), the RP1 on bus 1 through EXT_CFG, the outbound window (CPU 0x1f_0000_0000 = PCI 0), the inbound ones (RAM at PCI 0x10_0000_0000, MIP0 at 0xff_ffff_f000) |
| MIP0 (`brcm,bcm2712-mip`) | yes | at 0x10_0013_0000: a write of vector n to its RAISE register is an edge on GIC SPI 128 + n; the host mask |
| RP1 (PCI 1de4:0001) | partly | `bcm2712/src/rp1/`: BAR1 (the peripherals, 4 MiB at PCI 0), BAR2 (the 64 KiB SRAM), BAR0 (the 61-entry MSI-X table); SYSINFO's chip ID; the clock manager (registers that read back, PLLs that lock); PCIE_APBS's per-interrupt MSI-X configuration with the level-interrupt acknowledge (IACK) the `rp1` driver uses |
| RP1 Ethernet (Cadence GEM, `macb`) | yes | `rp1/gem.rs`: 64-bit descriptors with the extended (timestamp) words, scatter-gather transmit with the checksum offload, receive into the driver's buffers, the BCM54213PE PHY at MDIO address 1 (link up at 1 Gb/s), on sbc-net's virtual network. No PTP timestamps (they read 0), no pause frames, one queue |
| RP1 USB (two DWC3 + xHCI) | yes | `rp1/dwc3.rs`: the DWC3 core in host mode around the generic `peripherals::xhci`, two USB 2.0 root ports and one USB 3.0 port each, as the board's `lsusb -t` lists them (`2p, 480M` and `1p, 5000M`); the keyboard on the first controller, the tablet on the second, and with `--usb-drive` a USB stick on the first controller's second USB 2.0 port |
| USB stick (`--usb-drive IMAGE`) | yes | `emu_core::usb::Storage`, the other boards' stick: bulk-only transport, a SCSI disk of 512-byte blocks (`usb-storage`, built into the stock kernel: `/dev/sda`). Copy-on-write: the guest's writes stay in memory and are in snapshots; the image file is only read |
| RP1 GPIO (`pinctrl-rp1`) | yes | `rp1/gpio.rs`: 54 lines in three banks (IO_BANK, SYS_RIO, PADS with their XOR/SET/CLR aliases), output, input (driven from a script, or the pads' pulls), edge and level interrupts per bank |
| RP1 I2C, SPI, PWM, UARTs, DMA, PIO, audio, MIPI | no | no nodes; the I2C and SPI controllers are DesignWare blocks (modules in the stock kernel) |
| `pcie1` (the M.2 connector) | no | not in the device tree |
| Wi-Fi/Bluetooth (CYW43455), HDMI, the VideoCore VII GPU, the mailbox and firmware services | no | |

Accesses to the RP1's other blocks keep what is written and are listed at exit (`unmodelled
RP1 pages accessed`); the stock kernel touches none of them in a boot. Accesses to the rest of
the SoC's peripheral window (0x10_0000_0000 to 0x10_7fff_ffff) read as
zero and are listed at exit (`unmodelled peripheral pages accessed`); nothing in the device tree
points there, so the stock kernel touches none.

### The device tree

Generated by the emulator (`bcm2712/src/boot.rs`), as for the Pi 3 and Pi 4: a reduced tree
with only the modelled devices, but with the stock `bcm2712-rpi-5-b.dtb`'s node names,
compatibles, addresses, interrupts and aliases: `soc@107c000000` with its `ranges` (child 0 →
0x10_0000_0000), `serial@7d001000` (`arm,pl011-axi`, `arm,primecell-periphid = <0x341011>`, the
9.216 MHz `clk-uart`), `rng@7d208000`, `interrupt-controller@7fff9000` (`arm,gic-400`; the
distributor and CPU interface, without the hypervisor's GICH/GICV: the kernel starts at EL1),
the cores with their caches, PSCI, the timer, and the aliases `serial10`, `uart10` and `console`;
and under `/axi`, `pcie@1000120000` (the stock node without its reset controllers: the
emulated bridge leaves reset through its own register) with the RP1's subtree (`rp1`: its
`clocks@18000` from the 50 MHz `clk_xosc`, `gpio@d0000` with the stock line names,
`ethernet@100000` with `ethernet-phy@1`, `usb@200000`, `usb@300000`), `msi-controller@1000130000`
(MIP0) and the aliases `ethernet0`, `usb0`, `usb1`, `gpio0`. The MAC address
(`local-mac-address`; on the board the firmware writes the board's own) is 2c:cf:67:00:00:05.
So paths under `/proc/device-tree` and the device names are the board's. The root compatible is
the board's (`raspberrypi,5-model-b`, `brcm,bcm2712`); the model says what it is (`Raspberry Pi
5 Model B (sbc-emu reduced DT)`). `bcm2712/tests/device_tree.rs` checks every generated device
node against the stock DTB from the fixture, the RP1's included. Extending the tree node by node
is deliberate: a patched stock DTB would bring in every device the machine does not have.

### The RP1's interrupts

The RP1 has no INTx: each of its peripherals' interrupt lines (IO_BANK0..2 are 0..2, the
Ethernet 6, the USB hosts 31 and 36) is an MSI-X vector, which the `rp1` driver turns back into
an interrupt domain of its own (`rp1_irq_chip` in `/proc/interrupts`). The messages go to MIP0's
window at PCI 0xff_ffff_f000 (the vector number written to RAISE), which raises GIC SPI 128 + n.
An edge line sends one message per rising edge; a level line (IACK_EN, set by the driver for
the level interrupts in the device tree) sends one and then waits for the driver's IACK before
it sends again if the line is still high. MSI-X function masking and per-vector masks hold
messages back until unmasked.

### The GIC's 320 lines

`pcie2`'s own interrupts are SPIs 229 to 234 (IDs 261 to 266) and MIP0's are SPIs 128 to 191,
more than the Pi 4's 256 lines. `bcm2711::gic::Gic::with_lines(ncpu, n)` takes the line count
(a multiple of 64; GICD_TYPER.ITLinesNumber follows); `with_cpus` keeps 256. A 256-line GIC
still saves the `gic-v2` snapshot layout, so the Pi 4's snapshots are unchanged; other sizes
save as `gic-v3`, which carries the count, and a mismatch refuses to load. The Pi 5's own
snapshot format is version 2 (the GIC, `pcie2` with the RP1, MIP0, the network): version 1
snapshots do not load; version 3 adds each USB host's second USB 2.0 port and the stick on it.

### The 16 KiB granule

`kernel_2712.img` uses 16 KiB pages (its Image header says so; `uname -r` is `6.18.50-v8-16k+`;
`getconf PAGESIZE` is 16384). `arm-a64` used to walk 4 KiB-granule tables only and said so in
ID_AA64MMFR0_EL1, where the kernel stops at its first instructions. Now its walk takes the
granule from TCR (TG0, TG1): 16 KiB pages have 11 bits per level (three levels for 47-bit
addresses, four for 48 bits with a one-bit first level) and blocks of 32 MiB at level 2 only;
ID_AA64MMFR0_EL1 reports TGran16 = 1. The TLBs keep 4 KiB entries: a 16 KiB page is cached as
four, and a TLBI by address drops all four. 64 KiB pages still fault (TGran64 = 0xf). This
changes nothing for 4 KiB kernels (the Pi 4's `kernel8.img`, which also boots here).

## The guest

`scripts/pi5-fixture.sh` fetches, pinned by SHA-256, from the public
[raspberrypi/firmware](https://github.com/raspberrypi/firmware) release 1.20260915 (the release
of the Pi 4's quickstart kernel): `kernel_2712.img` (Linux 6.18.50, gunzipped to `Image`) and
`bcm2712-rpi-5-b.dtb` (only for the tests: the machine generates its tree). The initramfs is
Alpine 3.24's minirootfs with a shell `/init` on the console, plus four Alpine packages pinned
by SHA-256 for the RP1 tests: `pciutils` and `pciutils-libs` (`lspci`), `hwdata-pci` (the PCI ID
names) and `libgpiod` (`gpioinfo`, `gpioget`, `gpiomon`); `lsusb` is BusyBox's. The kernel has
every driver the RP1 needs built in (`MFD_RP1`, `MACB`, `PINCTRL_RP1`, `USB_DWC3`,
`USB_XHCI_HCD`, `COMMON_CLK_RP1` are `=y` in `bcm2712_defconfig`), so no modules are needed for
it. For the Asimov 1 head (`asimov-head`) the fixture adds `alsa-lib` and `alsa-utils` (`aplay`,
`arecord`, `amixer`) and the kernel's own modules for USB audio (`snd-usb-audio` and what it
needs) and USB cameras (`uvcvideo`), from the same firmware release's `modules/6.18.50-v8-16k+`,
pinned by SHA-256, uncompressed, with their `modules.dep`; `/init` loads them, as udev would.
`scripts/quickstart.sh pi5` runs it.

### A Raspberry Pi OS image on the USB stick

The SD card is not modelled, but a Raspberry Pi OS image (or any Pi 5 image built the same way)
boots from `--usb-drive` with its own kernel and initramfs, taken from its boot partition (the
first, FAT): `kernel_2712.img` (gunzipped) and `initramfs_2712`. The stock kernel has
`usb-storage`, the SCSI disk and ext4 built in; the machine's own device tree replaces the
image's DTB. Its `cmdline.txt` names the root by `PARTUUID`, which does not depend on the
device, so only the console changes:

```sh
sbc-emu run --board pi5 --kernel Image --initrd initramfs_2712 --usb-drive raspios.img --net local \
  --append "console=ttyAMA10,115200 root=PARTUUID=xxxxxxxx-02 rootfstype=ext4 fsck.repair=yes rootwait"
```

Tried with Raspberry Pi OS Lite 2026-12-05 (trixie, its kernel `6.18.65+rpt-rpi-2712`, with
`--net local`): the initramfs finds the root partition on `sda2` and checks it, systemd comes
up, the first-boot resize of the root partition and the swap file run (into the copy-on-write
overlay), Ethernet gets a DHCP lease from sbc-net's gateway, and the `raspberrypi login:` prompt
shows on the console after 21 s of virtual time (about 75 s on an M-series Mac). The only unit
that fails is `rpi-eeprom-update` (there is no bootloader EEPROM). Nothing is written to the
image file.

The same works as a lock-step node: `--usb-drive` with `--net lockstep --lockstep ADDR` (on
`pi5` and `asimov-head`). The stick's overlay starts from the image file on each run, so its
reads are part of the deterministic run and a full OS boot from a stick replays like an
initramfs boot. Tried with a Raspberry Pi OS trixie image on the `asimov-head` board, one 1 GbE
wire to an `asimov-mcb` node and a third node under a 100 µs slice: systemd boots to its
services in about 20 s of virtual time, NetworkManager's static address comes up on the wire and
the two boards exchange UDP for the rest of the run (about 25 s of wall time per virtual second
for the three nodes together on an M-series Mac; the head alone, under a 1 ms slice, about
5 s). With `systemd.debug_shell=/dev/ttyAMA10` on the command line, a first boot's
`systemd-firstboot` waits for answers on that console and the boot stops there: add
`systemd.mask=systemd-firstboot.service`.

## Tested

`scripts/pi5-shell.txt` passes (about 5 s):

```sh
sbc-emu run --board pi5 --kernel cache/pi5/Image --initrd cache/pi5/initramfs.cpio.gz \
  --script scripts/pi5-shell.txt --timeout 300
```

It checks the shell, `uname -m` (aarch64), the model and the root compatible, four CPUs
(`nproc`), the cores' part and revision in `/proc/cpuinfo` (0xd0b, 1), 16 KiB pages, the console
on `ttyAMA10`, the timer (`sleep 1`), a write and read on tmpfs, 16 bytes from `/dev/hwrng`,
and `reboot -f` back to the shell. Also tried by hand: `--smp 1`, `--ram-mb 4096` and `8192`.

```
[    0.000000] Booting Linux on physical CPU 0x0000000000 [0x414fd0b1]
[    0.000000] Linux version 6.18.50-v8-16k+ (dom@buildbot) ... #2004 SMP PREEMPT Fri Sep 11 10:39:12 BST 2026
[    0.000000] Machine model: Raspberry Pi 5 Model B (sbc-emu reduced DT)
[    0.000000] arch_timer: cp15 timer running at 54.00MHz (virt).
[    0.003185] smp: Brought up 1 node, 4 CPUs
[    0.012680] 107d001000.serial: ttyAMA10 at MMIO 0x107d001000 (irq = 13, base_baud = 0) is a PL011 rev3
[    1.331921] iproc-rng200 107d208000.rng: hwrng registered
[    1.375854] Run /init as init process
PI5_BOOT_OK: AArch64 Linux BusyBox shell (Raspberry Pi 5)
pi5#
```

`scripts/pi5-rp1.txt` passes (about 4 s):

```sh
sbc-emu run --board pi5 --kernel cache/pi5/Image --initrd cache/pi5/initramfs.cpio.gz \
  --net local --script scripts/pi5-rp1.txt --timeout 300
```

It checks `lspci` (the root port 14e4:2712 and `Raspberry Pi Ltd RP1 PCIe 2.0 South Bridge`),
`eth0` with its MAC address, a DHCP lease on it, a TCP connection to the gateway (refused with
`--net local`: a round trip), the Ethernet's interrupts in `/proc/interrupts`, `lsusb` (four
root hubs, the keyboard and the tablet), `gpioinfo` (54 lines with the stock names), and GPIO17
driven from the script: read low, then a rising edge seen by `gpiomon`, then read high. Tried by
hand with `--net nat`: `wget` from a host-side HTTP server through the gateway.

```
[    1.581212] brcm-pcie 1000120000.pcie: link up, 5.0 GT/s PCIe x4 (!SSC)
[    1.581228] pci 0002:01:00.0: [1de4:0001] type 00 class 0x020000 PCIe Endpoint
[    1.593534] rp1 0002:01:00.0: chip_id 0x20001927
[    1.610146] macb 1f00100000.ethernet eth0: Cadence GEM rev 0x00070109 at 0x1f00100000 irq 81 (2c:cf:67:00:00:05)
[    1.610757] xhci-hcd xhci-hcd.0: xHCI Host Controller
[    1.679074] macb 1f00100000.ethernet eth0: Link is Up - 1Gbps/Full - flow control off
```

`scripts/pi5-usb-drive.sh` passes (about 5 s): it makes a 16 MiB image with an MBR and two
partitions, runs `scripts/pi5-usb-drive.txt` with it as `--usb-drive`, and checks that the image
file is unchanged afterwards. In the guest: `lsusb` shows the stick (`1209:0003`), `sda1` and
`sda2` are in `/proc/partitions`, `/dev/sda` has 32768 sectors, a marker is read from the
second partition, and 1 MiB written to the first reads back the same after the page cache is
dropped.

Unit tests:

- `bcm2712/src/lib.rs`: the cores' identity (MIDR, MPIDR, no GIC system registers, 54 MHz);
  the 54 MHz tick to ns conversion; uart10's output, and its receive interrupt through the
  GIC-400 to the core (acknowledged as SPI 121); unmodelled peripherals read as zero, outside
  the window a fault; PSCI CPU_ON by Aff1, AFFINITY_INFO, ALREADY_ON, a wrong MPIDR.
- `bcm2712/src/pcie.rs`: the link comes up out of reset with PERST# released, the root port is
  a bridge, the RP1 answers on its secondary bus only, byte writes to its configuration space;
  MIP0 raises SPI 128 + n unless masked.
- `bcm2712/src/rp1/`: the configuration space (IDs, BARs, MSI-X capability), BAR1 at PCI 0
  reaching SYSINFO and BAR0 the MSI-X table, a level interrupt sent once per IACK
  (`mod.rs`); transmit gathering buffers and filling the checksum, received frames filling
  descriptors, MDIO (`gem.rs`); a line driven through SYS_RIO, an edge interrupt until IRQRESET
  (`gpio.rs`); the DWC3's identity and the xHCI's port capabilities, a device on the second
  USB 2.0 port next to the first one's (`dwc3.rs`); `--usb-drive` next to the keyboard or the
  camera (`lib.rs`).
- `bcm2711/src/gic.rs`: 320 lines (ITLinesNumber 9, an SPI past 256 delivered), and snapshots
  that carry the count and do not load into a GIC of another size.
- `bcm2712/tests/device_tree.rs`: the reduced tree's devices, aliases, cores and memory, `pcie2`,
  MIP0 and the RP1's devices; with the fixture, every generated device node against the stock
  DTB (compatible, reg, interrupts, the PL011's peripheral ID, the cores' MPIDRs and caches, the
  UART clock, and `/axi`, `pcie2`, MIP0 and each RP1 device's compatible, reg, interrupts,
  ranges and line names).
- `bcm2712/tests/snapshot.rs`: a snapshot goes on as the machine, byte for byte; it needs the
  same cores and board; with the fixture, Linux (with the network connected) saved at 18 points
  through its boot, the RP1's drivers probing and the USB devices (a USB stick among them)
  enumerating, and at the shell,
  interpreted (about 50 s).
- `arm-a64/src/mmu.rs`: `the_16k_granule_walks_three_levels_of_11_bits` (TTBR1 with 47-bit
  addresses, TTBR0 with 48, a 32 MiB block, no level 1 blocks),
  `tlbi_of_a_16k_page_drops_its_four_4k_entries` (and the 64 KiB granule faults).
- `cli/tests/boards.rs`: the board is listed, and refuses options it does not have before it
  opens any file.

## Not done (the next phases)

- The rest of 8b: the RP1's I2C (DesignWare, `i2c-designware-platform`, a module in the stock
  kernel: it would come from the firmware release's `modules/6.18.50-v8-16k+`), SPI
  (`spi-dw-mmio`, also a module) and PWM on the 40-pin header, and their pin groups in the
  device tree; the RP1's UARTs, DMA (`dw-axi-dmac`), PIO, audio and MIPI blocks; devices on the
  USB 3.0 root ports; the Ethernet's PTP timestamps; the PHY reset line (`phy-reset-gpios`,
  GPIO32) is driven but resets nothing.
- **8c**: Wi-Fi (the CYW43455 on `sdio2`, as on the Pi 4).
- The SD card (`sdio1`, sdhci-brcmstb), so Raspberry Pi OS boots from its image as on the board
  (`root=/dev/mmcblk0p2`, the firmware reading `config.txt`); until then, `--usb-drive`.
- `--threads multi`, the browser build, the system timer, the watchdog, the mailbox and the
  firmware's services (clocks, `vcgencmd`), the PMIC and the fan, the AON GPIOs.
- Snapshots of a run with the block JIT are not byte-identical to the interpreter after a
  restore (compiled code is not in a snapshot); the snapshot test runs interpreted, as the
  other boards' do.
