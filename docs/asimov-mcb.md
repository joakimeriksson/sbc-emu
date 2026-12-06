# Asimov 1 motion control board (`asimov-mcb`)

`--board asimov-mcb` is the Asimov 1 humanoid's motion control board: a Radxa CM5 (see
[radxa-cm5.md](radxa-cm5.md), everything there holds) on a carrier with six Microchip MCP2518FD
CAN FD controllers and an ST LSM6DSV IMU. Each controller drives one of the robot's CAN buses:
the motors of the torso, each leg and each arm, and the battery's management system. The IMU
is on I2C7. The wiring follows the
board's `mcb-io.dts` overlay in the robot's open hardware repository. It is phase 3 of the
[asimov-twin](https://github.com/joakimeriksson/asimov-twin) plan, which runs the robot's
computers against its MuJoCo model.

The board is `rk3588::BoardModel::AsimovMcb`; `rk3588/src/asimov_mcb.rs` has the wiring and
`peripherals/src/mcp2518fd.rs` and `peripherals/src/lsm6dsv.rs` the chips.

## Run it

```sh
scripts/quickstart.sh asimov-mcb --can-log
# or, by hand (the CM5's fixture):
sh scripts/radxa-cm5-fixture.sh
sbc-emu run --board asimov-mcb --kernel cache/radxa-cm5/Image --initrd cache/radxa-cm5/initramfs.cpio.gz --can-log
```

In the guest:

```sh
modprobe gpio-rockchip; modprobe spi-rockchip; modprobe mcp251xfd; modprobe can-raw
ip link set can0 type can bitrate 1000000 && ip link set can0 up
cansend can0 001#0102
```

The options are the CM5's, except `--spi-loopback` (the chips use every chip select).
`--can-log` prints every frame a controller puts on its bus, tagged with the bus name. In a
`--script`:

- `can BUS FRAME` sends a frame from another node on the bus into the controller. `BUS` is a
  bus name (`can_left_leg`), an SPI device (`spi0.1`) or an index (0..5); `FRAME` uses
  `cansend` syntax (`123#DEADBEEF`, `12345678#00`, `123#R`, `123##1...`).
- `wait-can TEXT` waits until the CAN log has `TEXT` (`can_left_leg  123   [2]  01 02`).

## Lock-step co-simulation

`--lockstep tcp:HOST:PORT` makes the board a node of a lock-step kernel
([lockstep.md](lockstep.md)): the kernel owns the clock and steps the board; the board declares
its six CAN buses as ports of kind `can` (`can_waist_neck`, `can_left_leg`, `can_bms`,
`can_right_leg`, `can_left_arm`, `can_right_arm`), its console, and a signal in, `imu`
(`[gx, gy, gz, ax, ay, az, temp]` in rad/s, m/s² and °C) that feeds the LSM6DSV. Frames the
guest sends go out as `frame` events stamped when the controller sent them; frames from other
nodes reach the controller when the guest's clock reaches their time. The cores take turns on
one thread, so two runs with the same nodes are identical, frame for frame and nanosecond for
nanosecond. `--lockstep-record FILE` keeps the session; `--lockstep-replay FILE` runs it again
without the kernel and says whether the board did exactly what it did then.

```sh
# from the checkout, with agent-sim-protocol beside it: the board against a test node that
# echoes every frame 0.5 ms later
uv run --project ../agent-sim-protocol python ../agent-sim-protocol/tools/cosim/kernel.py \
  scripts/asimov-mcb-lockstep.yaml --run-dir out/lockstep --overwrite
```

The Asimov twin's stand-still runs this way against its MuJoCo world
(`scripts/run-standstill-lockstep.sh` in asimov-twin). With `--net lockstep` the CM5's Ethernet
is a kernel port too (`eth0`): asimov-twin's `scripts/run-both-lockstep.sh` wires it to the
head's (`--board asimov-head --net lockstep`) for the robot's two computers in one run.

`--cosim HOST:PORT` (with `--can-record`, `--can-replay`) is the older protocol for the same
job, where the board owns the clock and syncs with its peer each 1 ms ([cosim.md](cosim.md));
it stays until asimov-twin's bridge has moved to the kernel, then goes.

## The IMU

The LSM6DSV (accelerometer and gyroscope) sits on I2C7 at address 0x6A. As in the board's
`mcb-io.dts`, the device tree enables I2C7 without a device node: the robot's software opens
`/dev/i2c-7` and reads the chip's registers itself. An `i2c7` alias gives the bus that number.

```sh
modprobe i2c-rk3x; modprobe i2c-dev      # /dev/i2c-7
# or Linux's own driver, through IIO:
modprobe st_lsm6dsx_i2c; echo lsm6dsv 0x6a > /sys/bus/i2c/devices/i2c-7/new_device
```

The model (`peripherals/src/lsm6dsv.rs`) covers the registers software uses to read the chip:
- WHO_AM_I (0x70), and the output data rates in CTRL1/CTRL2. An output changes only on its ODR
  tick and holds while powered down.
- The full scales in CTRL6/CTRL8, CTRL3's reset and auto-increment, and STATUS_REG's data-ready
  bits.
- The temperature, gyroscope and accelerometer outputs, and the 25 µs timestamp.

Its samples come from a co-simulator (the `imu` of a `done`, below). Without one, the board
holds still: 0 rad/s, +1 g on z.

## The buses

| SPI device | Chip select | Interrupt (falling edge) | Bus | Bit rate | Motors (CAN IDs) |
|---|---|---|---|---|---|
| spi0.0 | GPIO3_C5 | GPIO4_A2 | `can_waist_neck` | 1 Mbit/s | waist yaw 0x17, neck yaw 0x18, neck pitch 0x19 |
| spi0.1 | GPIO4_A0 | GPIO4_A1 | `can_left_leg` | 1 Mbit/s | 0x01..0x06 |
| spi1.0 | GPIO4_A4 | GPIO4_A5 | `can_bms` | 500 kbit/s | the battery's management system |
| spi1.1 | GPIO0_D3 | GPIO0_D4 | `can_right_leg` | 1 Mbit/s | 0x07..0x0C |
| spi4.0 | GPIO4_A7 | GPIO4_B5 | `can_left_arm` | 1 Mbit/s | 0x0D..0x11 |
| spi4.1 | GPIO0_C2 | GPIO4_A6 | `can_right_arm` | 1 Mbit/s | 0x12..0x16 |

- Linux numbers the interfaces can0..can5 in probe order; the robot's OS renames them by SPI
  device (the names above), and uses a sample point of 87.5 %, `restart-ms 1` and a TX queue of
  64. `scripts/asimov-mcb-can.txt` does the same with `ip`.
- The six controllers share a 40 MHz oscillator (`can-clock` in the DT); SPI runs at up to
  20 MHz (`spi-max-frequency`, Linux settles on 17 MHz).
- The DT keeps the CM5's compatible (the carrier is an overlay) and changes the model string.

## The MCP2518FD model

What Linux's `mcp251xfd` driver uses, as the chip does it:

- The SPI instructions: RESET, READ, WRITE, and the CRC-checked READ_CRC, WRITE_CRC and
  WRITE_SAFE (CRC-16, polynomial 0x8005). A write with a bad CRC changes nothing and raises
  SPICRCIF. Writes take effect when the chip select goes inactive.
- The registers: CON with its operation modes (a request takes effect at once and raises
  MODIF), the interrupt flags and enables, the time base (TBC, 40 MHz from virtual time, with
  its prescaler), the oscillator (ready as soon as it is on), IOCON, CRC, ECC, DEVID (rev 1.4).
- The 2 KiB message RAM, with the FIFOs laid out in it as the chip does: the TEF, the TXQ, then
  FIFO1..31, each FSIZE+1 objects of its payload size.
- Transmit: an object written at a TX FIFO's user address and UINC|TXREQ goes out at once. It
  lands in `--can-log`, and in the TEF with its sequence number and a timestamp; the bus
  acknowledges it.
- Receive: a frame lands in the receive FIFO of the first enabled filter that matches (filter
  object and mask, standard or extended), with a timestamp that only moves forward. A full FIFO
  overflows (RXOVIF).
- FIFO status (not empty, half, full), FIFOCI and the user addresses follow the counts. The INT
  pin is low while an enabled interrupt is pending; it drives its GPIO, whose bank interrupt
  wakes the driver's threaded handler.
- Internal loopback mode (`ip link set ... type can loopback on`): what the chip sends comes back
  to it, and nothing reaches the bus. Listen-only takes frames and sends none.

## Tested

- `scripts/asimov-mcb-can.txt` (with `--can-log`, about 4 s on an M-series Mac):
  - the driver probes all six chips;
  - the buses come up under their names and bit rates;
  - a frame sent on each bus leaves on it;
  - a frame from each bus reaches `candump`;
  - 100 frames from `cangen` go out in order (more than the TX FIFO and the TEF hold);
  - internal loopback mode.
- `peripherals/src/mcp2518fd.rs` unit tests: the CRC against the driver's table, reset and model
  detection, plain and CRC writes and reads, a bad CRC, mode changes and MODIF, transmit into
  the TEF, receive with timestamps, internal loopback, overflow, the reset of the FIFOs in
  Configuration mode, `cansend` syntax.
- `rk3588/tests/devices.rs`: the six `microchip,mcp2518fd` nodes (chip selects, interrupts,
  clock), and a chip's interrupt pulling its GPIO low into a latched falling edge.
- `scripts/asimov-mcb-lockstep.yaml` (the kernel, the board with `scripts/asimov-mcb-cosim.txt`,
  `scripts/lockstep-can-echo.py`; about 9 s for 8 s of virtual time): 51 frames out, 51 echoes
  delivered through the driver, the burst in order.
- `scripts/asimov-mcb-cosim.txt` with `scripts/cosim-echo.py` (`--cosim`; about 5 s for 4.4 s of virtual
  time, 4385 exchanges): a frame's answer comes back 0.5 ms later through the driver, 50 frames
  round-trip in order; two runs record byte-identical sessions; the replay of one is identical.
- `cli/src/lockstep.rs` unit tests: the hello's ports and signals, inputs delivered at their
  time inside a step, stamps clamped into the step, `wake`, late inputs, a reset and a restore
  keeping the kernel's clock, record and replay (identical, a divergence, a kernel's session by
  node name), the quiet answers after the guest is done, the refused options.
- `cli/src/cosim.rs` unit tests: the JSON, frames as JSON, IMU samples, a session over a socket
  with its recording, replay and a divergence.
- `scripts/asimov-mcb-imu.txt` (about 5 s): `i2c-rk3x` brings up I2C7 as `/dev/i2c-7`. Linux's
  `st_lsm6dsx`, bound by hand, recognises the chip and reads 9.81 m/s² on z and 0 rad/s.
- `peripherals/src/lsm6dsv.rs` unit tests: identity and power-on values, scaling at each full
  scale, saturation, data-ready bits, ODR ticks, auto-increment off, reset, the timestamp.
- `rk3588/tests/devices.rs`: the I2C7 node and its alias, only on this board, and a sample
  reaching the chip.
- With asimov-twin's MuJoCo bridge, a controller on the board reads the IMU through
  `/dev/i2c-7` at 200 Hz. 2,400 reads in 12 s, all succeeded. It uses the gyroscope to damp
  the ankles; with that, the robot survives a 140 N, 100 ms push that makes it fall without.

## Not done

- Frames take no bus time and no SPI time: a 1 Mbit/s bus carries as many frames as the guest
  sends. Arbitration, error frames, error counters and bus-off do not happen; every frame is
  acknowledged, by a node that does not exist.
- No free-running host back-end yet (a bus to a socket or a SocketCAN interface without
  lock-step): `--lockstep` is the way out.
- A guest reset ends a `--cosim` run (the new machine's clock starts again at 0); `--lockstep`
  follows it, the kernel's clock going on.
- No CAN FD data phase checks: a CAN FD frame is taken as it is in mixed mode.
- TEF overflow, the transmit queue's priorities, TXAT retries, remote frames out of a TX FIFO,
  the GPIO pins (IOCON) and sleep/low-power wake-up are not modelled.
- The LSM6DSV's FIFO, its sensor fusion (SFLP), its filters, interrupts (INT1/INT2 are not
  wired) and embedded functions (tap, step counter, free-fall) are not modelled. Its samples
  are the physics' values, without noise, bias or filtering, in the chip's axes as the
  co-simulator gives them.
- The IMU's address is 0x6A (SA0 low). The schematic's SA0 net is not named, and Menlo's
  software scans for the chip, so 0x6B may be the real one.
