# Raspberry Pi 5 Model B

An instruction-level BCM2712 that boots **Raspberry Pi OS Lite (trixie, arm64)** from the SD card
with the image's own Pi 5 kernel (`kernel_2712.img`, 16 KiB pages) and its own device tree
(`bcm2712-rpi-5-b.dtb`), to a login and a root shell on the board's debug UART, on four
Cortex-A76 cores. It is the head computer of the Asimov 1 robot (`asimov-twin`'s plan, phase 8),
so the steps go headless: this page is **step a**, the board to a shell. PCIe and the RP1 I/O
chip (Ethernet, USB, the 40-pin GPIO, I2C, SPI), Wi-Fi and USB audio come next. **Experimental.**

```sh
scripts/pi5-fixture.sh        # Raspberry Pi OS Lite, cloned with a pi user (macOS: diskutil)
sbc-emu run --board pi5 --sd cache/os/pi5-lite-work.img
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
| Threads, snapshots, gdb | `--threads multi` (a host thread per core), `save FILE` in a script and `--restore`, `--gdb PORT` (four threads) as on the Pi 4 | `scripts/pi5-restore.txt` resumes the root shell `pi5-shell.txt` saves (6 s, either way); `tools/gdb-check.py pi5`; unit tests (`cargo test -p bcm2712`) |
| Direct boot | `--kernel Image --dtb bcm2712-rpi-5-b.dtb [--initrd FILE] [--append ARGS]`: the same tree adjustments; the default command line puts the console and `earlycon` on the debug UART | `scripts/pi5-kernel.txt` (a BusyBox initramfs from `mkinitramfs --board pi5`): the shell at 1.4 s of guest time, the whole script in 4.5 s; with `--ram-mb 8192` revision `d04170`, 8054 MiB `MemTotal` |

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
  (`bcm2712/src/fdt.rs`, `UNMODELLED`), with the step that will bring it back. Overlays are not
  applied (`config.txt`'s `nospi10`, `vc4-kms-v3d` and `dtparam=audio` are reported and ignored).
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
| Pin controllers | `0x10_7d50_4100`, `0x10_7d51_0700` | register blocks | `pinctrl-bcm2712` |
| Mailbox | `0x10_7c01_3880`, SPI 0x21 | `bcm2711::mailbox`: revision, serial, clocks (ARM at 2.4 GHz, core), power, temperature | `raspberrypi-firmware`, `clk-raspberrypi`, `raspberrypi-power` |
| System timer | `0x10_7c00_3000`, SPIs 0x40–0x43 | `bcm2711::periph::SysTimer` | `bcm2835_timer` |
| PM / watchdog | `0x10_7d20_0000` | `bcm2711::periph::Pm` | `bcm2835-wdt`, `bcm2835-power` |
| RNG200 | `0x10_7d20_8000` | `bcm2711::periph::Rng200` | `iproc-rng200` |
| AVS temperature | `0x10_7d54_2000` | the code for slope −550, offset 450000 | `bcm2711_thermal` |

## What is not there yet

| Not modelled | Step |
|---|---|
| PCIe (three root complexes) and RP1 behind the third: Gigabit Ethernet, two USB 3 / two USB 2 ports, the 40-pin GPIO, I2C, SPI, the other UARTs, the power LED; the SoC's GPIO bank (power button, Wi-Fi and Bluetooth enables); the OTP's MAC address | b |
| Wi-Fi (CYW43455 on `sdio2`) and Bluetooth (on `uarta`) | c |
| USB audio | after b (USB) |
| The firmware's real-time clock | later |
| HDMI, the display pipeline, V3D 7.1, HEVC, the ISP and cameras, the USB-C port's DWC2, the PMU | not planned (the robot's head computer is headless) |
| The D0 stepping (`bcm2712d0-rpi-5-b.dtb`, the 16 GB board), the Pi 500 and CM5 | not planned yet |
| In the browser | not yet (the crate is not in `sbc-emu-wasm`) |

Firmware property tags the mailbox answers as unknown: `0x30048` (the kernel's reboot notice),
`0x30080` and `0x30097` (the EEPROM update status, from the image's EEPROM tools). Nothing waits on
them.
