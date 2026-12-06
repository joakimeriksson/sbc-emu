# Lock-step co-simulation, the first protocol (`--cosim`)

> Superseded by [`--lockstep`](lockstep.md), where a kernel steps the board as a node of csim's
> external-node protocol v1 (the Agent Simulation Protocol's "A2 contract"). `--cosim`,
> `--can-record` and `--can-replay` stay only until asimov-twin's bridge, the one co-simulator
> built against them, has moved to the kernel (its `bridge/v1node.py` already runs there); new
> work uses `--lockstep`. They cannot be combined with it.

`--cosim HOST:PORT` runs a board in lock-step with a co-simulator (a physics model, a bus
simulator): the co-simulator is the clock master, and the board's virtual time only moves on when
it says so. Two runs with the same inputs give the same traces. The first board with it is
`asimov-mcb` (its six CAN buses); the protocol is generic: buses by name, frames by medium.

## Transport

TCP; sbc-emu connects to the co-simulator (which listens, and may serve several boards).
NDJSON: one JSON object per line, UTF-8, `\n`-terminated. Times are integers, nanoseconds of the
board's virtual time. Unknown fields are ignored; a missing boolean is `false`.

## Session

1. Hello, emu → cosim:
   ```json
   {"v":1,"op":"hello","node":"asimov-mcb","time_unit":"ns","period_ns":1000000,"t":0,
    "buses":["can_waist_neck","can_left_leg","can_bms","can_right_leg","can_left_arm","can_right_arm"]}
   ```
   `t` is the board's virtual time now (0 at power-on; later after `--restore`). Reply, cosim → emu:
   ```json
   {"v":1,"op":"hello","period_ns":1000000}
   ```
   The reply's `period_ns` (P) is the one used.
2. Steps. The board runs its guest from `t0` to `t1 = t0 + P` and sends what its buses carried
   in `(t0, t1]`:
   ```json
   {"op":"step","t":1000000,"out":[{"bus":"can_left_leg","t":987654,"id":1,"data":"0102"}]}
   ```
   The co-simulator advances its world to `t1` and answers with the frames other nodes put on
   the buses, each with the time it reaches the board (`t >= t1`):
   ```json
   {"op":"done","t":1000000,"in":[{"bus":"can_left_leg","t":1500000,"id":1,"data":"aabb"}]}
   ```
   The board delivers each frame when its clock reaches the frame's `t`, in list order. A frame
   the controller does not take (bus down, FIFO full) is dropped and counted.

   A board with an IMU offers it in its hello (`"imu":"i2c7"`, the IMU's bus). A `done` may
   then carry one sample, which the board's IMU takes at `t` (the period's end):
   ```json
   {"op":"done","t":1000000,"in":[],"imu":{"t":1000000,"gyro":[0.0,0.01,0.0],"accel":[0.27,0.0,9.81],"temp":25.0}}
   ```
   `gyro` is angular rate in rad/s and `accel` is specific force in m/s² (+9.81 on the up
   axis at rest), both in the IMU's own axes; `temp` is °C (25 if left out). The chip
   publishes the latest sample at its output data rate. A co-simulator that ignores `imu`
   sends none, and the IMU holds still.
3. Stop, emu → cosim, when the guest powers off or the run ends: `{"op":"stop","t":...}`. If the
   co-simulator closes the connection, the run ends with an error.

## Frames

| Field | Type | |
|---|---|---|
| `bus` | string | the board's bus name (`hello.buses`) |
| `t` | integer | ns: when it was sent (out) or arrives (in) |
| `id` | integer | 11-bit, or 29-bit with `ext` |
| `ext`, `rtr`, `fd`, `brs` | boolean | extended ID, remote request, CAN FD, bit rate switch |
| `data` | string | the payload as lowercase hex (0-8 bytes, 0-64 for CAN FD) |

## Repeatable runs

Lock-step runs the cores on one thread, and time only moves when the co-simulator answers, so a
run with the same co-simulator and the same `--script` repeats exactly: the same frames at the
same nanoseconds. Input typed on the console is the exception: it reaches the guest at
wall-clock moments. For a repeatable run give the console no keyboard (`< /dev/null`).

## Record and replay

`--can-record FILE` writes the session's lines (hello, every step with its `out` and the `in`
of its `done`, stop) as NDJSON; `--can-replay FILE` plays a recording's `in` frames back
without a co-simulator, so a run can be repeated offline.
