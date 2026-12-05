# Radxa CM5 (RK3588S2)

`--board radxa-cm5` is the Radxa Compute Module 5 on a carrier that adds nothing. It is the
base for carrier boards; the first one planned is the Asimov 1 humanoid's motion control board
(`asimov-mcb`: six MCP2518FD CAN-FD controllers on SPI and an LSM6DSV IMU on I²C,
[asimov-twin](https://github.com/joakimeriksson/asimov-twin)).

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
`--gdb`, `--script`, `--timeout`. The Orange Pi 5's board options (`--sd`, `--nvme`,
`--usb-drive`, `--gpu`, HDMI and audio) are refused: the CM5 does not have those devices.

## What is modelled

| Part | State | Notes |
|---|---|---|
| 4× Cortex-A55 + 4× Cortex-A76, GICv3, arch timer | yes | the rk3588 machine |
| Debug UART (UART2, 1.5 Mbaud) | yes | `console=ttyS2`, as on the module's test pads |
| Ethernet (GMAC1, `rgmii-id`, PHY at MDIO address 1) | yes | the module's GbE, as mainline's `rk3588s-radxa-cm5.dtsi` has it. The PHY runs on Linux's generic driver: the model is the Orange Pi 5's YT8531, not the CM5's own PHY |
| RAM | 128 MiB to 2 GiB | real modules have 4 to 16 GB; the machine's limit |
| eMMC (SDHCI) | no | boot is direct (`--kernel`, `--initrd`) |
| PMIC (RK806 on SPI2), RK8602 regulators, CRU, pinctrl | no | clocks are fixed or SCMI, as on the Orange Pi 5 |
| SPI, GPIO, other I²C | no | next: Rockchip SPI and the RK3588 GPIO banks (for the carrier) |

The device tree is generated. Its root compatible is the module's own (`"radxa,cm5",
"rockchip,rk3588s"`, as in mainline's `rk3588s-radxa-cm5.dtsi`, Linux 7.0); a carrier puts its
compatible in front. It describes the cores, GIC, timer, UART2, SCMI clocks and resets, and
Ethernet, and none of the Orange Pi 5's board devices (microSD, USB-A, M.2, audio, HDMI).

## The guest

`scripts/radxa-cm5-fixture.sh` uses the same pinned packages as the Orange Pi 5's fixture: Debian
13's generic arm64 kernel (6.12.107, mainline-based) and Alpine 3.24's minirootfs. It adds these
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

`scripts/radxa-cm5-shell.txt` (with `--net local`) passes. It checks:

- the shell, the model and the root compatible;
- eight CPUs, the timer, and a write and read on tmpfs;
- `modprobe` of all nine modules above;
- a `vcan` interface up;
- `eth0` up with carrier ("Link is Up - 1Gbps/Full", `rgmii-id`);
- `reboot -f` back to the shell.

The run takes 7 s.

```sh
sbc-emu run --board radxa-cm5 --kernel cache/radxa-cm5/Image --initrd cache/radxa-cm5/initramfs.cpio.gz \
  --net local --script scripts/radxa-cm5-shell.txt --timeout 300
```

Unit tests:

- `rk3588/tests/devices.rs` `radxa_cm5_device_tree_is_the_module_alone`: the CM5's DT has its
  compatible and `rgmii-id`, and none of the Orange Pi 5's devices; the Orange Pi 5's DT is
  unchanged.
- `rk3588/tests/snapshot.rs` `board_is_part_of_the_snapshot`: a CM5 snapshot restores into a
  CM5 byte for byte, and not into an Orange Pi 5, nor the other way round.
- `cli/tests/boards.rs`: the board is listed, and refuses the Orange Pi 5's options before it
  opens any file.

## Not done

- The kernel is not PREEMPT_RT (Menlo's CM5 image is; Debian has an `-rt` flavour if timing
  ever matters here).
- No browser build (`web/`): this is a headless module.
- The Radxa vendor kernel (6.1) is not tested.
