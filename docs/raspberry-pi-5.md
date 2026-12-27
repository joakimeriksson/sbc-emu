# Raspberry Pi 5 Model B

An instruction-level BCM2712 that boots **Raspberry Pi OS Lite (trixie, arm64)** from the SD card
with the image's own Pi 5 kernel (`kernel_2712.img`, 16 KiB pages) and its own device tree
(`bcm2712-rpi-5-b.dtb`), to a login and a root shell on the board's debug UART, on four
Cortex-A76 cores. It is the head computer of the Asimov 1 robot (`asimov-twin`'s plan, phase 8),
so the steps go headless: **step a** is the board to a shell, **step b** the PCIe root complex
and the RP1 I/O chip behind it with its Ethernet, USB and GPIO, **step c** (this far) the
CYW43455's Wi-Fi. The RP1's I2C, SPI and PWM, and Bluetooth, come next. The head computer itself, with the robot's HAT (button, LED, buzzer)
and its PCM2900C USB audio codec, is `--board asimov-head` ([asimov-head.md](asimov-head.md)).
**Experimental.**

```sh
scripts/pi5-fixture.sh        # Raspberry Pi OS Lite, cloned with a pi user (macOS: diskutil)
sbc-emu run --board pi5 --sd cache/os/pi5-lite-work.img                 # Ethernet behind NAT
sbc-emu run --board pi5 --sd cache/os/pi5-lite-work.img --net local     # gateway, DHCP, DNS only
sbc-emu run --board pi5 --sd cache/os/pi5-lite-work.img --hostfwd tcp::2222-:22   # ssh -p 2222 pi@localhost
sbc-emu run --board pi5 --sd cache/os/pi5-lite-work.img --net local --script scripts/pi5-wifi.txt --timeout 1200   # Wi-Fi
```

## What runs today

| | Status | Evidence |
|---|---|---|
| Raspberry Pi OS Lite 2026-10-06, its Pi 5 kernel 6.18 (`kernel_2712.img`, 16 KiB pages) | firmware-style SD boot (`config.txt`'s `[pi5]` sections, `cmdline.txt`, `kernel_2712.img`, `initramfs_2712`, the stock `bcm2712-rpi-5-b.dtb`) → initramfs → ext4 root on the card → systemd 257 → cloud-init's first boot → `raspberrypi login:` on ttyAMA10 | `scripts/pi5-shell.txt`: the first boot's login prompt at 24 s of guest time (84 s of host time on one thread, 50 s with `--threads multi`), the whole script (login, checks, reboot, login again) in 127 s on one thread and 81 s with `--threads multi`, on an M-series Mac shared with other jobs (load 7–13) |
| Four cores | four Cortex-A76s (MIDR `0x414fd0b1`, r4p1 as on the board) started through PSCI with the tree's MPIDR affinities (`0x000`, `0x100`, `0x200`, `0x300`); the generic timer at 54 MHz; the GIC-400 | `smp: Brought up 1 node, 4 CPUs`; `nproc` = 4, four `CPU part: 0xd0b` in `/proc/cpuinfo` |
| Board identity | model `Raspberry Pi 5 Model B Rev 1.0`, revision code `b04170` (2 GB; `c04170` with `--ram-mb 4096`, `d04170` with 8192) in `/proc/device-tree/model`, `/proc/cpuinfo` and from the mailbox | `scripts/pi5-shell.txt` |
| SD card | the BCM2712's SDHCI (`sdhci-brcmstb` as `brcm,bcm2712-sdhci`: the Pi 4's SDHCI model, ADMA2) with its `cfg` registers and command-queue engine registers, card detect on the always-on GPIO bank (`gio_aon` line 5), the card's supplies on lines 3 and 4 (`regulator-gpio`, `regulator-fixed`); pin controllers for its pin states. Root on `mmcblk0p2`, read-write; copy-on-write unless `--sd-persist` | `ROOT_/dev/mmcblk0p2_rw`, a file written and read back after a reboot |
| Reboot, power off | PSCI `SYSTEM_RESET`/`SYSTEM_OFF` (or the PM watchdog): `reboot` boots the card again | `scripts/pi5-shell.txt` |
| More | the debug UART (PL011 `uart10`, ttyAMA10), the mailbox's firmware properties, the system timer, the RNG200 (`/dev/hwrng`), the AVS temperature sensor (`thermal_zone0`, 45 °C, with the Pi 5's coefficients), the PM watchdog | |
| Threads, snapshots, gdb | `--threads multi` (a host thread per core), `save FILE` in a script and `--restore`, `--gdb PORT` (four threads) as on the Pi 4; the RP1 runs in both modes (with threads its network and USB are serviced every 0.5 ms of host time, as the Pi 4's), and its state (PCIe, MSI-X, Ethernet, USB with the stick's written sectors, GPIO, the virtual network) is in the snapshot | `scripts/pi5-restore.txt` resumes the root shell `pi5-shell.txt` saves (6 s, either way); `tools/gdb-check.py pi5`; unit tests (`cargo test -p bcm2712`) |
| Lock-step | a node of a lock-step kernel (`--lockstep ADDR`, `--lockstep-record`, `--lockstep-replay`, [lockstep.md](lockstep.md)) as the RK3588 boards are: the run stops at the kernel's horizon and the node reports its next wake-up, so inputs reach the guest at their exact time; its ports are the console and, with `--net lockstep`, `eth0`; on one host thread (`--threads multi` is refused) | unit tests (`cargo test -p bcm2712`: the horizon, the wired port; `cargo test -p sbc-emu`: eth events both ways); two lock-step nodes (this board and an RK3588 board) talking over the `eth0` wire, run twice with identical events |
| Direct boot | `--kernel Image --dtb bcm2712-rpi-5-b.dtb [--initrd FILE] [--append ARGS]`: the same tree adjustments; the default command line puts the console and `earlycon` on the debug UART | `scripts/pi5-kernel.txt` (a BusyBox initramfs from `mkinitramfs --board pi5`): the shell at 1.4 s of guest time, the whole script in 4.5 s; with `--ram-mb 8192` revision `d04170`, 8054 MiB `MemTotal` |
| PCIe and the RP1 | `pcie2` (`pcie-brcmstb`) brings its link up (x4, 5 GT/s) and finds the RP1 (`1de4:0001`, "RP1 PCIe 2.0 South Bridge") on bus 1; the `rp1` driver binds and allocates its 61 MSI-X vectors, which reach the GIC through MIP0 | `lspci` on Raspberry Pi OS; `scripts/pi5-rp1.txt`, `scripts/pi5-rp1-sd.txt` |
| Ethernet | the RP1's Cadence GEM (`macb`) with its BCM54213PE PHY: `eth0` with the MAC address in the tree, a 1 Gb/s link, on sbc-net's virtual network: `--net nat` (default: the host's network through NAT, `--hostfwd` for ports into the guest), `local` (gateway, DHCP, DNS) or `none`; or `--net lockstep`: the port is a lock-step kernel's `eth0`, the frames the guest sends go out as `frame` events stamped when the MAC took them, frames in reach the MAC at their time ([lockstep.md](lockstep.md) "Ethernet") | Raspberry Pi OS's NetworkManager takes a DHCP lease by itself and the gateway answers pings (`scripts/pi5-rp1-sd.txt`); under BusyBox `udhcpc`, `ping`, a TCP connection to the gateway (`scripts/pi5-rp1.txt`) |
| USB | the RP1's two DWC3 hosts (`dwc3`, `xhci-hcd`), each serving one of the board's pairs of USB-A sockets: two USB 2.0 root ports (the black socket, and the high-speed lines of the blue one) and one USB 3.0 port (the blue socket's SuperSpeed lines), as Linux lists them on the board (`xhci-hcd/2p, 480M` and `/1p, 5000M`); the emulated keyboard on the first host, the tablet on the second | `lsusb`: four root hubs, `1209:0001` and `1209:0002`; the hubs' `maxchild` 2, 1, 2, 1 (`scripts/pi5-rp1.txt`) |
| USB stick | `--usb-drive IMAGE`: `emu_core::usb::Storage`, the other boards' stick (bulk-only transport, a SCSI disk of 512-byte blocks; `usb-storage`, built into the stock kernel, makes it `/dev/sda`), on the first host's second USB 2.0 port next to the keyboard (or the head's camera). Copy-on-write: the guest's writes stay in memory (each boot starts from the image) and are in snapshots; the image file is only read | `scripts/pi5-usb-drive.sh` (below); a Raspberry Pi OS image booted from it ("An OS image on a USB stick") |
| Wi-Fi | the CYW43455 on `sdio2` (the second SDHCI, `sdhci-brcmstb`; the Pi 4's chip model, `bcm2711::wifi`: SDIO functions 0–2, the backplane, the real `brcmfmac43455-sdio.bin` downloaded from the image, then an emulated FullMAC host interface) powered by WL_ON on the SoC's GPIO bank (`wl-on-reg`, the SD host's vmmc: switched off or on again, the chip is reset); `wlan0` with the board's second MAC (`2c:cf:67:00:00:06`, the Ethernet port's plus one, written into the tree as the firmware does). Two access points on channel 6, `sbc-emu` (open) and `sbc-emu-wpa2` (WPA2-PSK, passphrase `raspberry-pi`), with their own sbc-net network (gateway, DHCP, DNS; no NAT) when the run has `--net local` or `nat`; no radio model. That network has the Ethernet network's addresses (the same subnet, gateway and lease), so with `eth0` and `wlan0` both up the guest has two interfaces in one subnet, as on the Pi 4: the script disconnects `eth0` first. Without a network (`--net none`, `lockstep`) the access points are still there and what the chip sends is dropped | `scripts/pi5-wifi.txt`: rfkill-blocked on the first boot until unblocked (as on the board, until the country is set), then NetworkManager's scan lists both, `nmcli dev wifi connect` joins each, DHCP on `wlan0` and pings to the gateway over both; the whole script from power-on in 60 s of host time (51 s of guest time) on one thread |
| GPIO | the RP1's 54 lines (`pinctrl-rp1`, `gpiochip0`) with the stock line names; inputs driven from a script (`gpio GPIO17 1\|0\|float`), edge and level interrupts per bank; the power LED (`led-pwr`, RP1 GPIO 44) | `gpioinfo` (54 lines), `gpioget` following the script's `gpio` command; under BusyBox the sysfs GPIO and a rising edge counted in `/proc/interrupts` |

## An OS image on a USB stick

`--usb-drive IMAGE` plugs a USB stick into the first USB host. Any Pi 5 image boots from it with
its own kernel, initramfs and device tree, taken from its boot partition (the first, FAT), as a
direct boot: the stock kernel has `usb-storage`, the SCSI disk and ext4 built in, and Raspberry Pi
OS's `cmdline.txt` names the root by `PARTUUID`, which does not depend on the device, so only the
console changes:

```sh
I=raspios.img
sbc-emu sd cat $I kernel_2712.img > kernel_2712.img      # gzip'd: --kernel takes it as it is
sbc-emu sd cat $I initramfs_2712 > initramfs_2712
sbc-emu sd cat $I bcm2712-rpi-5-b.dtb > bcm2712-rpi-5-b.dtb
sbc-emu sd cat $I cmdline.txt                            # root=PARTUUID=xxxxxxxx-02
sbc-emu run --board pi5 --kernel kernel_2712.img --dtb bcm2712-rpi-5-b.dtb --initrd initramfs_2712 \
  --usb-drive $I --net local \
  --append "console=ttyAMA10,115200 root=PARTUUID=xxxxxxxx-02 rootfstype=ext4 fsck.repair=yes rootwait resize"
```

Tried with Raspberry Pi OS Lite 2026-10-06 (its kernel `6.18.50+rpt-rpi-2712`) with `--net
local`: the initramfs finds the root partition on `sda2` and checks it, gives the disk a new ID
and systemd comes up; the first boot's resize of the root file system and the swap file run (into
the copy-on-write overlay), Ethernet gets a DHCP lease from sbc-net's gateway, and the
`raspberrypi login:` prompt shows on the console after 21 s of virtual time (31 s on an M-series
Mac, one thread), with no unit failed. Nothing is written to the image file (its checksum is the
same afterwards). Since each boot starts from the image, a guest reboot is a first boot again;
`--sd` (with `--sd-persist` if wanted) is the way to keep changes across reboots.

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

`scripts/pi5-usb-drive.sh` passes (about 4 s, on `scripts/pi5-head-fixture.sh`'s direct boot):
it makes a 16 MiB image with an MBR and two partitions, runs `scripts/pi5-usb-drive.txt` with it
as `--usb-drive`, and checks that the image file is unchanged afterwards. In the guest: `lsusb`
shows the stick (`1209:0003`), `sda1` and `sda2` are in `/proc/partitions`, `/dev/sda` has 32768
sectors, a marker is read from the second partition, and 1 MiB written to the first reads back
the same after the page cache is dropped. Unit tests: a device on the second USB 2.0 port next to
the first one's, the xHCI's port capabilities (`rp1/dwc3.rs`); the stick next to the keyboard or
the camera, a snapshot that keeps the stick's writes and is refused without a stick
(`machine.rs`); the stick's image opened before the kernel, `--usb-drive` with `--net lockstep`
(`cli/tests/boards.rs`).

## How the firmware's work is done

The Pi 5 starts from its boot ROM and the EEPROM bootloader, which loads Trusted Firmware-A and
the kernel. None of that runs here; `bcm2712/src/boot.rs` does what they leave behind:

- `config.txt` with the `[pi5]` filter (and `[all]`); the default kernel is `kernel_2712.img` when
  the partition has it, else `kernel8.img`; `auto_initramfs=1` takes `initramfs_2712`.
- `cmdline.txt` after the tree's own `bootargs` (`reboot=w coherent_pool=1M 8250.nr_uarts=1 …`),
  `console=serial0` turned into `ttyAMA10` (the debug UART, by its `serial10` alias), the
  initramfs in `/chosen`, `/memory` for the RAM, `/system`'s revision and serial number, the model
  string. What the real firmware also adds (the MAC address, fake NUMA nodes, the framebuffer
  size) is left out.
- Every device of the stock tree this machine does not model is set to `status = "disabled"`
  (`bcm2712/src/fdt.rs`, `UNMODELLED`), with the step that will bring it back. In the RP1's
  subtree only the modelled blocks stay on (`RP1_MODELLED`: its clocks, GPIO, Ethernet, the two
  USB hosts, the SRAM); its UARTs, I2C, SPI, PWM, I2S, ADC, PIO, DMA controller, firmware mailbox,
  SDIO, camera and display blocks go off. `pcie2`'s `resets` are taken out (the two reset
  controllers it names are not modelled, and the driver would wait for them; without them it
  resets the bridge through its own register). The firmware writes the board's MAC address from
  the OTP into `ethernet@100000`'s `local-mac-address`; here it is `2c:cf:67:00:00:05`.
  Overlays are not applied (`config.txt`'s `nospi10`, `vc4-kms-v3d` and `dtparam=audio` are
  reported and ignored).
- Linux starts at EL1 with the MMU off, as on the other boards; PSCI 1.1 is answered by the
  emulator.

## The emulated hardware

RAM is contiguous from 0 (2 GiB by default, `--ram-mb 4096|8192`); the SoC's peripherals sit
above 64 GiB (the tree's `soc@107c000000` maps its addresses 0..2 GiB to `0x10_0000_0000`).

| Block | Address | Model | Linux driver |
|---|---|---|---|
| CPU | — | 4× Cortex-A76 identity on `arm-a64` (`CpuProfile::CORTEX_A76_GIC400`: no GIC system registers), ARMv8.0 feature set; the 4 KiB **and 16 KiB** translation granules | — |
| GIC-400 | `0x10_7fff_9000` | `bcm2711::gic` with 320 interrupt IDs (the tree's highest SPI is 0x114) | `gic-400` |
| Debug UART (`uart10`) | `0x10_7d00_1000`, SPI 0x79 | PL011 (`peripherals::pl011`) | `amba-pl011` (ttyAMA10) |
| SD host (`sdio1`) | `0x10_00ff_f000`, SPI 0x111 | the Pi 4's SDHCI model; `cfg` registers at +0x400 and the CQE's at +0x200 as plain registers | `sdhci-brcmstb` |
| Always-on GPIO (`gio_aon`) | `0x10_7d51_7c00` | Broadcom STB GPIO, two banks (`bcm2712/src/periph.rs`) | `gpio-brcmstb` |
| SoC GPIO (`gio`) | `0x10_7d50_8500` | the same model, banks of 32 and 4 lines: WL_ON (28) powers the Wi-Fi chip; its interrupt output goes to `main_irq` (nothing drives an input edge yet) | `gpio-brcmstb` |
| `main_irq` | `0x10_7d50_8400`, SPI 0xf4 | level L2 interrupt controller: CPU_STATUS, CPU_MASK_STATUS, MASK_SET, MASK_CLEAR; input 0 is `gio` (`periph::L2Intc`) | `irq-brcmstb-l2` (`brcm,bcm7271-l2-intc`) |
| Wi-Fi host (`sdio2`) | `0x10_0110_0000`, SPI 0x112 | the same SDHCI model as `sdio1` (PIO for SDIO), its `cfg` and CQE registers; the CYW43455 (`bcm2711::wifi::Cyw43455`) on it | `sdhci-brcmstb`, `brcmfmac` |
| Pin controllers | `0x10_7d50_4100`, `0x10_7d51_0700` | register blocks | `pinctrl-bcm2712` |
| Mailbox | `0x10_7c01_3880`, SPI 0x21 | `bcm2711::mailbox`: revision, serial, clocks (ARM at 2.4 GHz, core), power, temperature | `raspberrypi-firmware`, `clk-raspberrypi`, `raspberrypi-power` |
| System timer | `0x10_7c00_3000`, SPIs 0x40–0x43 | `bcm2711::periph::SysTimer` | `bcm2835_timer` |
| PM / watchdog | `0x10_7d20_0000` | `bcm2711::periph::Pm` | `bcm2835-wdt`, `bcm2835-power` |
| RNG200 | `0x10_7d20_8000` | `bcm2711::periph::Rng200` | `iproc-rng200` |
| AVS temperature | `0x10_7d54_2000` | the code for slope −550, offset 450000 | `bcm2711_thermal` |
| `pcie2` | `0x10_0012_0000`, outbound window CPU `0x1f_0000_0000` = PCI 0 | the root complex (`bcm2712/src/pcie.rs`): the bridge reset (RGR1_SW_INIT_1), PERST#, the link; the root port's configuration space (`14e4:2712`, a bridge) and EXT_CFG to bus 1; inbound: RAM at PCI `0x10_0000_0000`, MIP0 at PCI `0xff_ffff_f000` | `pcie-brcmstb` |
| MIP0 | `0x10_0013_0000` | a write of vector n to RAISE is an edge on GIC SPI 128 + n (ID 160 + n), with the host's mask (`pcie::mip`) | `irq-bcm2712-mip` |
| RP1 | PCI `1de4:0001` rev 2 on bus 1: BAR1 (4 MiB, the peripherals) at PCI 0, BAR2 (64 KiB SRAM), BAR0 (the MSI-X table, 61 vectors, and the PBA) | SYSINFO (chip ID `0x20001927`), the clock manager's registers and PLLs, PCIE_APBS (per-interrupt MSIX_CFG, the level-interrupt acknowledge) (`bcm2712/src/rp1/mod.rs`) | `rp1` (MFD), `clk-rp1` |
| RP1 Ethernet | BAR1 + `0x10_0000`, RP1 interrupt 6 | Cadence GEM: 64-bit extended descriptors, scatter-gather TX with checksum offload, RX into the driver's buffers; the BCM54213PE PHY at MDIO address 1 (`rp1/gem.rs`) | `macb`, `broadcom` PHY |
| RP1 USB | BAR1 + `0x20_0000`, `0x30_0000`; RP1 interrupts 31, 36 | two DWC3 cores in host mode around `peripherals::xhci`, two USB 2.0 and one USB 3.0 root port each (`rp1/dwc3.rs`); `emu_core::usb`'s keyboard, tablet and stick | `dwc3`, `xhci-plat-hcd`, `usbhid`, `usb-storage` |
| RP1 GPIO | BAR1 + `0x0d_0000` (IO_BANK), `0x0e_0000` (SYS_RIO), `0x0f_0000` (PADS); RP1 interrupts 0–2 | 54 lines in three banks with the XOR/SET/CLR aliases, edge and level interrupts (`rp1/gpio.rs`) | `pinctrl-rp1` |

## What is not there yet

| Not modelled | Step |
|---|---|
| The RP1's I2C, SPI and PWM (the 40-pin header's buses; the fan), its UARTs, DMA controller, PIO, ADC, audio, camera and display blocks; their nodes are off. Writes to their registers are kept and the pages are listed at exit | b, next (I2C, SPI and PWM first) |
| Ethernet: PTP timestamps (the extended descriptor words read 0), pause frames, more than one queue; the PHY's reset line (GPIO32) is driven but resets nothing | not planned |
| USB: nothing on the USB 3.0 root ports (the stick is a USB 2.0 device); the keyboard, the tablet and the stick only (`asimov-head`: the PCM2900C codec in place of the tablet, a UVC webcam with `--camera` in place of the keyboard). The bootloader's USB boot (an image on the stick without `--kernel`) is not emulated | later |
| The other two PCIe root complexes (`pcie@1000100000`, and `pcie@1000110000`, the FPC connector for an M.2 HAT) | later |
| The power button on the SoC's GPIO bank (`pwr_button`: nothing presses it; the bank itself is modelled); the OTP (the MAC addresses are written into the tree instead) | c |
| Bluetooth (the CYW43455's, on `uarta`; BT_ON on the SoC's GPIO bank) | c, next |
| Wi-Fi: a radio (signal, other networks, roaming), the 5 GHz band, access point mode, the host-wake interrupt line (in-band SDIO interrupts only, as the stock tree has) | not planned |
| The firmware's real-time clock | later |
| HDMI, the display pipeline, V3D 7.1, HEVC, the ISP and cameras, the USB-C port's DWC2, the PMU | not planned (the robot's head computer is headless) |
| The D0 stepping (`bcm2712d0-rpi-5-b.dtb`, the 16 GB board), the Pi 500 and CM5 | not planned yet |
| In the browser | not yet (the crate is not in `sbc-emu-wasm`) |
| Snapshots of an older layout (`pi5-machine-v1`, before the RP1; `v2`, before each USB host's second USB 2.0 port; `v3`, before the Asimov head's HAT and sound card; `v4`, before the Wi-Fi) | they do not load: boot again and save a new one |

Firmware property tags the mailbox answers as unknown: `0x30048` (the kernel's reboot notice),
`0x30080` and `0x30097` (the EEPROM update status, from the image's EEPROM tools). Nothing waits on
them.
