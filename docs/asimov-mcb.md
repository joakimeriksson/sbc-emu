# Asimov 1 motion control board (`asimov-mcb`)

`--board asimov-mcb` is the Asimov 1 humanoid's motion control board: a Radxa CM5 (see
[radxa-cm5.md](radxa-cm5.md), everything there holds) on a carrier with six Microchip MCP2518FD
CAN FD controllers. Each controller drives one of the robot's CAN buses: the motors of the
torso, each leg and each arm, and the battery's management system. The wiring follows the
board's `mcb-io.dts` overlay in the robot's open hardware repository. It is phase 3 of the
[asimov-twin](https://github.com/joakimeriksson/asimov-twin) plan, which runs the robot's
computers against its MuJoCo model.

The board is `rk3588::BoardModel::AsimovMcb`; `rk3588/src/asimov_mcb.rs` has the wiring and
`peripherals/src/mcp2518fd.rs` the chip.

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

`--cosim HOST:PORT` connects the six buses to a co-simulator (a physics model playing the
motors, say) that owns the clock: the board runs 1 ms of virtual time, sends what its buses
carried, and waits for the frames the other nodes send back, each delivered when the guest's
clock reaches it. The protocol is NDJSON over TCP, in [cosim.md](cosim.md). `--can-record FILE`
keeps the session; `--can-replay FILE` runs it again without the co-simulator and says whether
the guest sent exactly what it sent then. Lock-step runs the cores on one thread, so two runs
with the same co-simulator are identical, frame for frame and nanosecond for nanosecond. Idle
time runs as fast as the co-simulator answers (no wall clock).

```sh
python3 scripts/cosim-echo.py --port 7600 &      # the test co-simulator: echoes every frame
sbc-emu run --board asimov-mcb --kernel cache/radxa-cm5/Image --initrd cache/radxa-cm5/initramfs.cpio.gz \
  --net none --cosim 127.0.0.1:7600 --can-record run.ndjson --script scripts/asimov-mcb-cosim.txt
```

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
- `scripts/asimov-mcb-cosim.txt` with `scripts/cosim-echo.py` (about 5 s for 4.4 s of virtual
  time, 4385 exchanges): a frame's answer comes back 0.5 ms later through the driver, 50 frames
  round-trip in order; two runs record byte-identical sessions; the replay of one is identical.
- `cli/src/cosim.rs` unit tests: the JSON, frames as JSON, a session over a socket with its
  recording, replay and a divergence.

## Not done

- Frames take no bus time and no SPI time: a 1 Mbit/s bus carries as many frames as the guest
  sends. Arbitration, error frames, error counters and bus-off do not happen; every frame is
  acknowledged, by a node that does not exist.
- No free-running host back-end yet (a bus to a socket or a SocketCAN interface without
  lock-step): `--cosim` is the way out.
- A guest reset ends a lock-step run (the new machine's clock starts again at 0).
- No CAN FD data phase checks: a CAN FD frame is taken as it is in mixed mode.
- TEF overflow, the transmit queue's priorities, TXAT retries, remote frames out of a TX FIFO,
  the GPIO pins (IOCON) and sleep/low-power wake-up are not modelled.
- The carrier's LSM6DSV IMU on I2C7 is not there yet (the RK3588's I²C controller isn't either).
