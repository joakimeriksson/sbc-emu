# Radxa CM5 (RK3588S2)

`--board radxa-cm5` is the Radxa Compute Module 5 on a carrier that adds nothing. It is the
base for carrier boards; the first one is the Asimov 1 humanoid's motion control board
([asimov-mcb.md](asimov-mcb.md): six MCP2518FD CAN FD controllers on SPI).

It is the Orange Pi 5's machine (`rk3588/`, same SoC model: the RK3588S2 is an RK3588S) with
another board model, `rk3588::BoardModel::RadxaCm5`. The board model decides the generated
device tree and the board a snapshot belongs to.

## Run it

```sh
scripts/quickstart.sh radxa-cm5
# or, by hand:
sh scripts/radxa-cm5-fixture.sh                 # cache/radxa-cm5: Debian's kernel, Alpine + modules
sbc-emu run --board radxa-cm5 --kernel cache/radxa-cm5/Image --initrd cache/radxa-cm5/initramfs.cpio.gz
```

It reaches the `cm5#` shell after about 0.8 s of virtual time (about a second on an M-series
Mac). Options: `--smp N` (all eight cores by default), `--threads single|multi`,
`--net nat|local|none`, `--ram-mb` (1024 by default), `--dump-dtb`, `--restore`/`--snapshot`,
`--gdb`, `--script`, `--timeout`, and `--spi-loopback spi0.0,spi4.1` (below). The Orange Pi 5's board options (`--sd`, `--nvme`,
`--usb-drive`, `--gpu`, HDMI and audio) are refused: the CM5 does not have those devices.

## What is modelled

| Part | State | Notes |
|---|---|---|
| 4× Cortex-A55 + 4× Cortex-A76, GICv3, arch timer | yes | the rk3588 machine |
| Debug UART (UART2, 1.5 Mbaud) | yes | `console=ttyS2`, as on the module's test pads |
| Ethernet (GMAC1, `rgmii-id`, PHY at MDIO address 1) | yes | the module's GbE, as mainline's `rk3588s-radxa-cm5.dtsi` has it. The PHY runs on Linux's generic driver: the model is the Orange Pi 5's YT8531, not the CM5's own PHY |
| RAM | 128 MiB to 2 GiB | real modules have 4 to 16 GB; the machine's limit |
| eMMC (SDHCI) | no | boot is direct (`--kernel`, `--initrd`) |
| microSD (the IO board's slot, DW MSHC) | yes, `--sd IMAGE` | a root filesystem for the direct boot: the Orange Pi 5's SD host, in the device tree only with a card. Copy-on-write unless `--sd-persist`. A whole eMMC image (GPT, A/B root partitions) works as the card: it appears as `mmcblk0` |
| PMIC (RK806 on SPI2), RK8602 regulators, CRU, pinctrl | no | clocks are fixed or SCMI, as on the Orange Pi 5 |
| GPIO0..GPIO4 (`gpio-rockchip`, v2 banks) and the pin controller | yes | below |
| SPI0, SPI1, SPI4 (`spi-rockchip`) | yes | below; SPI2 (the PMIC's) is not there |
| I²C controllers | no | next, with the carrier's IMU (I2C7) |

## GPIO

The five banks are `rk3588/src/gpio.rs`: the version 2 registers (a 32-bit setting is two
registers of 16 pins, each write masked by its upper half), outputs, inputs, and interrupts per pin
(edge or level, either polarity, both edges), latched until Linux ends them. The device tree
puts them under the pin controller (`rockchip,rk3588-pinctrl`, built into Debian's kernel) on the
I/O controller's syscon, as `rk3588-base.dtsi` does, with no pin groups: the multiplexing is the
firmware's. Linux numbers the lines as Rockchip does (GPIO4_A2 is line 2 of `gpiochip4`, global
130).

A pin nothing drives reads high (the pull-ups a carrier's interrupt lines have). The script
command `gpio PIN 0|1|float` drives one from outside, by its Rockchip name:

```
gpio GPIO4_A2 0
```

## SPI

SPI0, SPI1 and SPI4 are `rk3588/src/spi.rs`, the Rockchip controller as host, without DMA
(the device tree gives it no channels, so Linux moves the words through the 64-frame FIFOs on
their interrupts). Frames of 4, 8 or 16 bits, MSB or LSB first, transmit-and-receive,
transmit-only and receive-only. A frame goes through the selected device as soon as it is in the
TX FIFO and the RX FIFO has room; transfers take no virtual time. The devices are on a shared
interface, `peripherals::spi::SpiDevice` (a select, and a byte for a byte).

A chip select is the controller's own (SER), or a GPIO when the board's device tree has
`cs-gpios` (`Soc::spi_cs_gpio`): active while the pin is low. The Asimov 1's carrier uses GPIOs.

`--spi-loopback spi0.0,spi4.1` puts a loopback (MOSI wired to MISO, as a jumper wire on a bench
would) on those chip selects; Linux sees each as a spidev (`/dev/spidev0.0`), compatible
`rohm,dh2228fv`, the one spidev binds for a raw device. The buses are numbered by their
controllers' aliases, so the names are the SoC's (`spi4.1` is SPI4).

The device tree is generated. Its root compatible is the module's own (`"radxa,cm5",
"rockchip,rk3588s"`, as in mainline's `rk3588s-radxa-cm5.dtsi`, Linux 7.0); a carrier puts its
compatible in front. It describes the cores, GIC, timer, UART2, SCMI clocks and resets,
Ethernet, the pin controller with its GPIO banks and SPI0, SPI1 and SPI4, the microSD host when `--sd` gives a card, and none of the Orange Pi 5's other board devices (USB-A, M.2, audio, HDMI).

## The guest

`scripts/radxa-cm5-fixture.sh` uses the same pinned packages as the Orange Pi 5's fixture: Debian
13's generic arm64 kernel (6.12.107, mainline-based) and Alpine 3.24's minirootfs. It adds Alpine's
`spi-tools` (`spi-pipe`) and `libgpiod` (`gpiodetect`, `gpiomon`, `gpioget`, `gpioset`); a fixture
made before they were added lacks them: run the script again. It also adds these
kernel modules from the same Debian package, with everything they depend on (24 modules in
all), decompressed for BusyBox's `modprobe`:

- `spi-rockchip`, `gpio-rockchip`, `i2c-rk3x` and `i2c-dev`: the controllers a carrier wires;
- `mcp251xfd`, `can-raw` and `vcan`: SocketCAN and the MCP2518FD driver;
- `st_lsm6dsx_i2c`: the LSM6DSV IMU driver;
- `dwmac-generic`: Ethernet.

Debian builds all of them as modules; the pin controller and spidev are built in. The package
has no `modules.dep` (depmod makes it on install), so the script writes one from each module's
`depends=`.

## Tested

`scripts/radxa-cm5-shell.txt` (with `--net local --spi-loopback spi0.0,spi4.1`) passes. It checks:

- the shell, the model and the root compatible;
- eight CPUs, the timer, and a write and read on tmpfs;
- `modprobe` of all nine modules above;
- the five GPIO banks (`gpiodetect`), and a falling edge on GPIO4_A2 from the `gpio` script command
  reaching `gpiomon` through the bank's interrupt;
- 7 bytes through SPI0's loopback and 300 (more than the FIFO holds, so several interrupts) through
  SPI4's chip select 1, with `spi-pipe`;
- a `vcan` interface up;
- `eth0` up with carrier ("Link is Up - 1Gbps/Full", `rgmii-id`);
- `reboot -f` back to the shell.

The run takes 8 s.

```sh
sbc-emu run --board radxa-cm5 --kernel cache/radxa-cm5/Image --initrd cache/radxa-cm5/initramfs.cpio.gz \
  --net local --spi-loopback spi0.0,spi4.1 --script scripts/radxa-cm5-shell.txt --timeout 300
```

Unit tests:

- `rk3588/tests/devices.rs` `radxa_cm5_device_tree_is_the_module_alone`: the CM5's DT has its
  compatible and `rgmii-id`, and none of the Orange Pi 5's devices; the Orange Pi 5's DT is
  unchanged.
- `rk3588/tests/devices.rs` `radxa_cm5_device_tree_has_the_gpio_banks_and_spi_controllers`: the
  banks under the pin controller with their aliases, the controllers, their devices and a
  `cs-gpios`; `a_gpio_chip_select_selects_its_spi_device_while_low`: a GPIO chip select through
  the machine's bus.
- `rk3588/src/gpio.rs` and `rk3588/src/spi.rs` unit tests: the write masks, edges and levels,
  end of interrupt; FIFO thresholds, a full RX FIFO holding the clock, receive-only, 16-bit
  frames, chip select edges, errors, snapshots.
- `rk3588/tests/snapshot.rs` `board_is_part_of_the_snapshot`: a CM5 snapshot restores into a
  CM5 byte for byte, and not into an Orange Pi 5, nor the other way round.
- `cli/tests/boards.rs`: the board is listed, and refuses the Orange Pi 5's options before it
  opens any file.

## Not done

- SPI takes no time: an MCP2518FD's real SPI rate (up to 20 MHz) is not felt by the guest.
- No SPI DMA; no pin groups (`pinctrl-0`), pulls or drive strengths: the I/O controller keeps what
  Linux writes and nothing reads it; GPIO debounce is kept as written.
- The kernel is not PREEMPT_RT (Debian has an `-rt` flavour if timing
  ever matters here).
- No browser build (`web/`): this is a headless module.
- The Radxa vendor kernel (6.1) is not tested.
