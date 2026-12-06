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
`signal_in`, `next_wake`), and `cli/src/lockstep.rs` does the rest.

Every serial board (the ones run by `cli/src/serial_board.rs`: Orange Pi 5, Radxa CM5, Asimov
MCB, Orange Pi One, Tinker Board, Orange Pi RV, VisionFive 2, Jetson Nano, Jetson Orin Nano,
ESP32-S31, Raspberry Pi 3) accepts it. The Raspberry Pi 4 has its own run loop and does not.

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
   Every board has the `console` port; the Asimov MCB adds its six CAN buses and its IMU.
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
   `None`, everything but the RK3588 boards today) asks for every slice.
3. Kernel → node: `{"type":"stop","t":T,"reason":"..."}`: the node prints its report and exits 0.
   A closed connection is an error.

Events, each with `t`:

| `type` | dir | fields |
|---|---|---|
| `frame` | in, out | `port, kind:"can", can_id, ext, rtr, fd, brs, data` (hex; false booleans left out; `can_id` is the arbitration ID, 11-bit or 29-bit with `ext`: on the protocol stream `id` is a request's id and events never carry one). In: the board's controller takes it (`can_send`) or it is dropped and counted |
| `serial` | in, out | `port, data` (hex). Out: the console's bytes as the guest wrote them. In on `console`: typed into the console as a `--script` `serial` step would |
| `signal` | in | `name, value` (a number or an array in the declared layout). `imu`: the IMU's next sample (`Soc::imu_sample`) |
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

## Refused with `--lockstep`

Anything that needs the host clock (or a person) to drive the guest, since a run would no
longer repeat: `--gdb`, `--gdb-wait`, `--vnc`, `--timeout` (the kernel ends a run), `--fast-time`,
`--threads multi`, the `wait-idle` script command, the older `--cosim`, and standard input being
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

## Repeatable runs

The board runs its cores on one thread and only as far as the kernel says, inputs reach it at
their stamps, and nothing in the lock-step path reads the wall clock. What is left is the
inputs: the same kernel, kernel image, initramfs and script. A rebuilt initramfs must be
byte-identical (macOS `cpio` writes real inode numbers; asimov-twin's `controller/mkcpio.py`
does not), or the kernel's unpack time moves and every stamp after it.

## Not there yet

- Named serial ports besides the console (the Orin's `rover-uart` and `usb-serial`, the
  ESP32-S31's UARTs): a board would offer them through `lockstep_ports` and a serial input/output
  pair on `SerialBoard`; today a `serial` input on another port is an error.
- `eth` frames (COSIM_PLAN.md N1): `--net` still goes to the host network, outside the clock.
- Boards without a horizon (all but the RK3588 ones) cannot stop the guest inside a run slice:
  their machine may run up to one run slice (1M instructions) past `T` before the node answers.
  Their output stamps are clamped into the step and inputs due in that overshoot are delivered
  late; the run still repeats exactly.
- `--cosim`, `--can-record` and `--can-replay` (docs/cosim.md), the older protocol the Asimov
  twin's bridge was first built against, stay for now and go once nothing uses them.
