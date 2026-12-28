# Lock-step: a board as a node of a co-simulation kernel (`--lockstep`)

`--lockstep tcp:HOST:PORT` (or `unix:PATH`) makes a serial board a node of a lock-step kernel: the
kernel owns the clock, the board's virtual time only moves when the kernel steps it, and what the
board's ports carry goes to the other nodes (a physics model, another board, a test node) on that
clock. Two runs with the same inputs give the same session byte for byte.

The protocol is csim's external-node protocol v1 with the co-simulation extensions of the
[Agent Simulation Protocol](https://github.com/joakimeriksson/agent-sim-protocol)'s
`COSIM_PLAN.md` ("A2 contract": ports, `frame`, `signal`); its kernel is
`tools/cosim/kernel.py` there, which spawns the nodes of a topology file, wires their ports and
records the run. Nothing in sbc-emu's side knows a particular board or world: a board declares
its ports and signals through the `SerialBoard` trait (`lockstep_ports`, `lockstep_signals_in`,
`signal_in`, `next_wake`; its CAN buses through `can_buses`, `can_send`, `take_can_frames`; its
Ethernet ports through `eth_ports`, `eth_send`, `take_eth_frames`), and `cli/src/lockstep.rs`
does the rest.

Every serial board (the ones run by `cli/src/serial_board.rs`: Orange Pi 5, Radxa CM5, Asimov
MCB, Raspberry Pi 5, Asimov 1 head, Orange Pi One, Tinker Board, Orange Pi RV, VisionFive 2,
Jetson Nano, Jetson Orin Nano, ESP32-S31, Raspberry Pi 3) accepts it. The Raspberry Pi 4 has its
own run loop and does not.

## Running one

From an sbc-emu checkout, with agent-sim-protocol beside it:

```sh
uv run --project ../agent-sim-protocol python ../agent-sim-protocol/tools/cosim/kernel.py \
  scripts/asimov-mcb-lockstep.yaml --run-dir out/lockstep --overwrite
```

[`scripts/asimov-mcb-lockstep.yaml`](../scripts/asimov-mcb-lockstep.yaml) runs the Asimov 1
motion control board (`scripts/asimov-mcb-cosim.txt`) against
[`scripts/lockstep-can-echo.py`](../scripts/lockstep-can-echo.py), a test node that answers every
CAN frame 0.5 ms later with the ID's top bit flipped. A board in a topology:

```yaml
nodes:
  mcb:
    cmd: [target/release/sbc-emu, run, --board, asimov-mcb, --kernel, cache/radxa-cm5/Image,
          --initrd, cache/radxa-cm5/initramfs.cpio.gz, --net, none, --script, boot.txt,
          --lockstep, $LOCKSTEP]
```

The kernel listens, replaces `$LOCKSTEP` with the address, and spawns the node with standard
input from `/dev/null`; the board's console still goes to standard output (and to the kernel as
`log` events). The Asimov twin's stand-still under the kernel, with its MuJoCo world as a node,
is `scripts/run-standstill-lockstep.sh` in
[asimov-twin](https://github.com/joakimeriksson/asimov-twin).

## The protocol, as sbc-emu speaks it

NDJSON, one object per line, keys `type`; times are integer nanoseconds of the kernel's clock.
The node connects (its standard input and output are its console); the kernel speaks first.

1. Kernel → node:
   `{"type":"hello","proto":1,"id":1,"name":"mcb","seed":0,"args":{},"slice_ns":1000000,"t":0,"nodes":[...]}`.
   The node answers with its first `done`, which declares what the board has:
   ```json
   {"type":"done","t":0,"wake":1000000,"out":[],
    "ports":[{"name":"can_waist_neck","kind":"can"},{"name":"can_left_leg","kind":"can"},{"name":"can_bms","kind":"can"},
             {"name":"can_right_leg","kind":"can"},{"name":"can_left_arm","kind":"can"},{"name":"can_right_arm","kind":"can"},
             {"name":"console","kind":"serial"}],
    "signals":{"in":[{"name":"imu","layout":["gx","gy","gz","ax","ay","az","temp"],
                      "units":["rad/s","rad/s","rad/s","m/s2","m/s2","m/s2","degC"]}],"out":[]},
    "deterministic":true}
   ```
   Every board has the `console` port; the Asimov MCB adds its six CAN buses and its IMU; a
   board whose Ethernet is given to the kernel (`--net lockstep`, below) adds
   `{"name":"eth0","kind":"eth"}`. Ports come in this order: CAN buses, Ethernet, console.
   The Asimov 1 head (`--board asimov-head`) declares its HAT: `button` in (`["pressed"]`,
   1 pressed, 0 released) and `led` (`["on"]`), `buzzer` (`["level"]`, the line) and
   `buzzer_hz` (`["hz"]`, the tone the guest plays on it, 0 when it stops) out.
2. Kernel → node: `{"type":"step","t":T,"in":[...]}`. The node runs the machine to `T` (the
   cores take turns on one thread; idle time is skipped to the next deadline or input), delivers
   each input when the guest's clock reaches its `t` (the machine stops there: `set_horizon`),
   and answers `{"type":"done","t":T,"wake":W,"out":[...]}` with everything that happened since
   the previous step, every stamp inside `[T_prev, T]` and the list in time order (a node's
   events never go back in time; a frame is stamped when the controller sent it, console output
   when the run loop collected it). An input stamped before the step started
   is delivered at once and counted.
   `wake` is the board's next timer or device deadline (`next_wake`) when every core sleeps, else
   `T + slice_ns`; never null while the guest runs. A board that cannot tell (`next_wake` is
   `None`, everything but the RK3588 boards and the Raspberry Pi 5 today) asks for every slice.
3. Kernel → node: `{"type":"stop","t":T,"reason":"..."}`: the node prints its report and exits 0.
   A closed connection is an error.

Events, each with `t`:

| `type` | dir | fields |
|---|---|---|
| `frame` | in, out | CAN: `port, kind:"can", can_id, ext, rtr, fd, brs, data` (hex; false booleans left out; `can_id` is the arbitration ID, 11-bit or 29-bit with `ext`: on the protocol stream `id` is a request's id and events never carry one). In: the board's controller takes it (`can_send`) or it is dropped and counted |
| `frame` | in, out | Ethernet: `port, kind:"eth", data` (hex of the whole L2 frame: destination, source, EtherType, payload; no preamble, no FCS; at least the 14-byte header). Out: stamped when the MAC sent it. In: the MAC takes it at its `t` (`eth_send`), or, with its receiver off or its queue full, it is dropped and counted |
| `serial` | in, out | `port, data` (hex), in also `t_end` (when the last byte is in; the kernel paces a wire's bytes at its baud). Out on `console`: the console's bytes as the guest wrote them; on a bus port (the Microduck's `dynamixel`): a burst of bytes, stamped with its first. In on `console`: typed into the console as a `--script` `serial` step would; on a bus port: the UART receives the bytes, spread from `t` to `t_end` |
| `signal` | in | `name, value` (a number or an array in the declared layout). `imu`: the IMU's next sample (`Soc::imu_sample`); `button`: the head's button pressed (1) or released (0); on the Microduck, `head_imu` (the face board's LSM6DSV16X: orientation w, x, y, z, angular rate, specific force, in the chip's axes), `tof` (the VL53L8CX's 64 zones, mm) and `button` (the face button) |
| `signal` | out | `name, value` (a number): a declared output changed, stamped when the board saw it. The head's `led`, `buzzer` (a level while no tone sounds) and `buzzer_hz` |
| `log` | out | `line`: one console line (without the line end), as `--events` has them |

The console goes out twice: as `serial` events on the `console` port (its raw bytes, for a node wired to that port) and as `log` events (the same output split into lines, for readers of `events.ndjson`). They overlap by design; count one or the other, not both.
| `script` | out | `step`: a `--script` step completed, as `--events` has them |
| `reset` | out | `cause` (`guest` or `script`): the machine was made afresh; the kernel's time goes on |

The machine's clock and the kernel's are offset: a `--restore`d machine starts at its
snapshot's time and the kernel's 0 is mapped to it; after a guest reset (or the script's
`reset`) the new machine's clock starts at 0 again and the kernel's goes on from where the old
machine stopped. A reset is therefore followed, not an error.

When the guest is done before the kernel is (the script's `quit`, a power-off after the script
completed, `--max-insns`), the node answers the step running then and every later one with
`wake: null` and nothing in `out`, until the kernel's stop; inputs that still come are dropped
and counted. A kernel steps a node with `wake: null` only when an input is due for it.

## The fast path

When the kernel's `hello` offers `"fast": {"layouts": [1], "transports": ["shm"]}` (agent-sim-protocol's
Rust kernel, `tools/cosim-rs`, does unless run with `--json-only`), the node asks for it in its hello
`done`. From the step after the kernel's confirmation, `step` and `done` travel as fixed-layout
little-endian records through a shared-memory ring file the kernel made in its run directory, and
the node waits by spinning a few µs and then blocking on a doorbell byte over its socket
(`tools/cosim/FAST_PATH.md` there is the definition). CAN and Ethernet frames go as records,
everything else (console, logs, signals out) as JSON inside a record, so the kernel logs exactly the
JSON a JSON run would: runs are byte-identical either way, and a `--lockstep-record` made on the
fast path is the JSON one (it replays identical). `SBC_LOCKSTEP_FAST=0` keeps a node to JSON; a
replay never uses it. Unix hosts only (the ring is `mmap`ed).

In a 50 s Asimov walk (head, motion board, MuJoCo) it took the run from 224 s to 215 s: the rounds
are cheap now, and the time left is the boards' own work and the waiting for the slower one.

## Ethernet (`--net lockstep`)

`--net lockstep` gives a board's Ethernet port to the kernel as the port `eth0` (kind `eth`),
instead of sbc-emu's virtual network (`--net local`, `--net nat`) or nothing (`--net none`). It
needs `--lockstep` (or `--lockstep-replay`); without one the board refuses to start. The port is
then a plain cable: the link is up from the start (the kernel has no link up/down signal),
nothing answers DHCP or ARP on its own, and the guest's address is the boot script's
(`ip addr add`). A topology wires two boards' ports point to point:

```yaml
wires:
  - [mcb.eth0, head.eth0, {rate_bps: 1e9, overhead_bytes: 20, delay_us: 0}]
```

The kernel serialises the frames per direction at `rate_bps`, in order, and hands each to the
other node with `t` = when its last bit arrived; the node delivers it to the MAC when the guest's
clock reaches that `t`. A frame the guest sends goes out stamped with the time the MAC took it
from its descriptor ring (clamped into the step, as every output). Frames are whole L2 frames
without FCS both ways; the MAC models add and check none.

Boards with it: the Radxa CM5, the Asimov 1 motion control board and the Orange Pi 5 (the
RK3588's GMAC; `rk3588::Machine::connect_wire`), the Raspberry Pi 5 and the Asimov 1 head (the
RP1's macb; `bcm2712::Machine::connect_wire`). Both machines stop at the run loop's horizon
(`set_horizon`), so an input frame reaches the MAC exactly at its `t`, and both tell the kernel
their `next_wake`. A frame that arrives while the guest's receiver is off (before the driver
brings the interface up) is dropped and counted as `not taken` in the node's report.

The Asimov 1's two computers on one link, with the MuJoCo world as a third node, are
asimov-twin's `scripts/run-both-lockstep.sh` (`scripts/asimov-both.yaml`): the head pings the
motion control board and opens a TCP connection to it while the board's stand-still runs.

## A serial bus (`--dynamixel lockstep`, the Microduck)

`--dynamixel lockstep` gives the Microduck's servo bus (UART3, Linux's `/dev/ttyS2`, where
Pollen's `robotd` talks Dynamixel protocol 2.0 at 1 Mbit/s) to the kernel as the port
`dynamixel` (kind `serial`). The servos and the body IMU board are then another node's: a
topology wires the port to the world node that models them,

```yaml
wires:
  - [duck.dynamixel, world.duck_bus, {baud: 1000000}]
signals:
  - [world.duck_head_imu, duck.head_imu]
  - [world.duck_tof, duck.tof]
```

and the face board's senses come as the signals `head_imu`, `tof` and `button` instead of
duck-sim's `--camera-feed`. The UART hands its bytes over as Linux writes them; the node sends
a burst (bytes less than 50 µs apart) as one `serial` event stamped with its first byte, and the
kernel paces it at the wire's baud. Bytes from the kernel reach the receive FIFO spread from
their `t` to their `t_end`, never before a byte that came earlier; while Linux is not reading,
up to 64 KiB wait, and past that the newest are dropped and counted in the board's report.

It needs `--lockstep` (or `--lockstep-replay`), and refuses the options that tie the board to
the host's clock: `--camera-feed`, `--uart4`, `--usb-device-fwd`, `--wifi-fwd` and
`--wifi-nat`. The camera sees nothing then (its sensor streams and `mediad` runs, with no
picture). With `--lockstep` the duck's RTC starts at 2027-01-01 00:00 UTC, not at the host's
time (a guest reboot starts it there again).

`--lockstep-live` lets those options be, for a run that a person drives and that is not meant to
repeat: the board then says `"deterministic": false` in its answer to the kernel's hello. The
Wi-Fi forwards reach the duck at whatever virtual time the host's bytes arrive, and with
`--camera-feed` the camera's picture comes from the feed while the face board's other senses
stay the kernel's signals. asimov-twin's live runs use it (`LIVE=HOST:PORT`): Pollen's console
through the duck's gateway, and a camera that sees the shared world. The Microduck and the
Raspberry Pi 5 (the Asimov head) take it; other boards refuse it as an unknown option.

On the Pi 5, `--net lockstep --lockstep-live` keeps the Ethernet as the kernel's wire and gives
the Wi-Fi's access points a network of their own: gateway, DHCP and DNS, and `--hostfwd`
forwards from the host into the guest over the Wi-Fi (`Machine::forward_tcp_wifi`). Nothing goes
out: the guest cannot open connections towards the host's network. asimov-twin uses it to reach
Menlo's web app on the head while the robot runs.

Under lock-step, `--audio-out` keeps the run's time: a sound that starts after a pause of more
than 20 ms of virtual time is preceded by silence, so the file's position is the virtual time
from the run's start and a sound lines up with what caused it (`AudioClock`).

asimov-twin runs it: `scripts/run-duck-lockstep.sh` boots Pollen's image with its world node
(`python -m bridge.v1node --duck`), and with `BOTH=1` puts the duck in the same MuJoCo world as
the Asimov 1 and its two computers (`scripts/asimov-duck.yaml`, four nodes on one clock).

## Refused with `--lockstep`

Anything that needs the host clock (or a person) to drive the guest, since a run would no
longer repeat: `--gdb`, `--gdb-wait`, `--vnc`, `--timeout` (the kernel ends a run), `--fast-time`,
`--threads multi`, `--camera-source` (a camera's frames arrive at wall-clock moments; `--camera`,
the test pattern, stays), the `wait-idle` script command, the older `--cosim`, and standard input being
a terminal (typed input lands at a wall-clock moment: run with `< /dev/null`). Console input
comes from `--script`, which runs on the guest's clock and stays, or from the kernel as `serial`
on `console`. `--events FILE` works alongside.

## Record and replay

`--lockstep-record FILE` keeps the session as NDJSON: the kernel's hello, every step and stop
as they came, and every `done` the node sent. `--lockstep-replay FILE` plays the kernel's
messages back with no kernel and no other node, and reports `replay identical` or the first
`done` that differs (`[lockstep] replay diverges at done #N (t=...): recorded ..., now ...`):

```sh
sbc-emu run --board asimov-mcb ... --script boot.txt --lockstep-replay run.ndjson < /dev/null
```

A kernel's own `session.ndjson` replays too, as `FILE#NODE` (the node's name in the topology;
just `FILE` when the session has one node), so any node of a recorded run can be run again
alone.

## Snapshots

A kernel that saves a run (agent-sim-protocol's `cosim-kernel --snapshot-at MS`) sends each node
`{"type":"snapshot","t":T,"path":FILE}` between steps, at the end of the node's last step. The
node saves its machine to `FILE` as `--snapshot` would and answers `{"type":"done","t":T,"saved":FILE}`
(a JSON line, also on the fast path), or `{"type":"done","t":T,"error":...}` when it cannot: a
board without snapshots, a `--script` with steps still to go (the script's place is not in the
machine), inputs not yet delivered, a guest that is done. The kernel keeps what is in flight
between the nodes. `cosim-kernel --restore DIR` starts each node with `COSIM_RESTORE=its file`
in its environment and a hello at `T`; the topology passes it on as `--restore "$COSIM_RESTORE"`
(with the same machine options, and a script for what comes after, if any), and the node's clock
maps the snapshot's time to `T`.

Runs restored from one snapshot repeat byte for byte. Against the run that saved, a restored run
is close but not exact with the JIT on (the default): its compiled code starts cold, and stamps
differ by a few ns from the first device access on. In asimov-twin's walk, two such runs had the
same event count and the same pose after 10 s. The RK3588 snapshot code itself claims exactness
only interpreted (`--no-jit`).

The Asimov 1's two boards both save: the motion board (`asimov-mcb`) and, since the snapshot
layout `pi5-machine-v4`, the head (`asimov-head`, with its HAT and its PCM2900C). In asimov-twin's
walk a boot snapshot at 24.5 s (both boards booted, the head's software up, the SDK waiting for
its script) cuts every later run by that much.

## Repeatable runs

The board runs its cores on one thread and only as far as the kernel says, inputs reach it at
their stamps, and nothing in the lock-step path reads the wall clock. What is left is the
inputs: the same kernel, kernel image, initramfs and script. A rebuilt initramfs must be
byte-identical (macOS `cpio` writes real inode numbers; asimov-twin's `controller/mkcpio.py`
does not), or the kernel's unpack time moves and every stamp after it.

## Not there yet

- Named serial ports besides the console on other boards (the Orin's `rover-uart` and
  `usb-serial`, the ESP32-S31's UARTs): a board offers them through `serial_ports`,
  `serial_send` and `take_serial_sent` on `SerialBoard`, as the Microduck does for its servo bus;
  elsewhere a `serial` input on another port is an error.
- The Microduck's camera picture under lock-step: duck-sim's render comes over a wall-clock
  link, so a lock-step run has none.
- `--net nat` (and the default `--net`, nat on most boards) still goes to the host network,
  outside the clock: a lock-step run that uses it does not repeat. Use `--net lockstep` or
  `--net none`. (The Microduck has no Ethernet; its Wi-Fi joins an access point only with
  `--wifi`.)
- Ethernet on boards other than the RK3588 and BCM2712 ones: a board offers it by implementing
  `eth_ports`, `eth_send` and `take_eth_frames` and accepting `--net lockstep`.
- Boards without a horizon (all but the RK3588 ones and the Raspberry Pi 5) cannot stop the guest inside a run slice:
  their machine may run up to one run slice (1M instructions) past `T` before the node answers.
  Their output stamps are clamped into the step and inputs due in that overshoot are delivered
  late; the run still repeats exactly.
- `--cosim`, `--can-record` and `--can-replay` (docs/cosim.md), the older protocol the Asimov
  twin's bridge was first built against, stay for now and go once nothing uses them.
