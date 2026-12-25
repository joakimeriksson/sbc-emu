# Radxa Zero 3W (RK3566): the Microduck's computer

`--board radxa-zero3` is the Radxa Zero 3W, the computer in Pollen Robotics' Microduck biped. It
boots Armbian's own image for the board, unmodified, from its microSD card. With
`--dynamixel`, UART2 is the duck's servo bus: [duck-sim](https://github.com/joakimeriksson/duck-sim) (the duck's MuJoCo world, a separate project)
emulates the 15 XL330 servos, the IMU board and the body in MuJoCo, and Pollen's `robotd` runs
under the guest's systemd and drives them. The duck as it ships, Seeed's RK3566 board running
Pollen's own image, is `--board microduck`: `docs/microduck.md`.

The RK3566 is the RK3588's generation, so this is the Orange Pi 5's machine (`rk3588/`) with
`Chip::Rk3566`. It has four Cortex-A55 (the RK3588's little cores), the same GIC-600, and the
DesignWare UARTs and DW MSHC SD host at the RK3566's addresses (`rk3588/src/rk3566.rs`; the
addresses are checked against Armbian's `rk3566-radxa-zero3.dtb`). Nothing of the RK3588's own is
mapped. The generated device tree carries the root `compatible` of Armbian's
(`radxa,zero3-aic8800ds2`, `rockchip,rk3566`), so userland that detects the board sees a Zero 3.

## Run it

```sh
# Armbian 26.8.1, Trixie, vendor 6.1.115 (archive.armbian.com, radxa-zero3), decompressed:
sbc-emu run --board radxa-zero3 --sd cache/radxa-zero3/Armbian_26.8.1_Radxa-zero3_trixie_vendor_6.1.115_minimal.img \
    --script scripts/radxa-zero3-armbian.txt --timeout 240
```

It reaches `radxa-zero3 login:` (root, logged in automatically) after about 14 s of virtual time.
That takes about 50 s on an M-series Mac. The console is UART2 (`ttyS2`, 1.5 Mbaud). Options:
`--smp N` (1..4, all four by default), `--threads single|multi`, `--ram-mb` (1024 by default),
`--dump-dtb`, `--restore`/`--snapshot`, `--script`, `--timeout`, `--sd-persist`, `--kernel`/`--initrd`.

## The Microduck: UART2 as the servo bus

```sh
--dynamixel HOST:PORT            # raw bytes over TCP: duck-sim --tcp, or socat to a real bus
--dynamixel clocked:HOST:PORT    # duck-sim's clocked link (duck-sim --sbc): the world on this machine's clock
--uart4 HOST:PORT                # UART4 (ttyS4) as raw TCP: duck-sim's remote line (--remote) to robotd
```

With a bus, UART2's bytes go to the port, and the console moves to UART3 (`ttyS3`). On the robot,
Pollen's `setup-board.sh` takes the console off UART2 as well, to HDMI. duck-sim's
`scripts/zero3-image.sh` builds the card: Armbian plus `robotd` and the rest of what Pollen's
installer adds. `scripts/zero3-run.sh` starts duck-sim and this board together.
`scripts/radxa-zero3-microduck.txt` is the check: `robotctl health` healthy at 50 Hz, then
`duck enable` and `duck walk`.

The clocked link (`rk3566::ClockedPort`) is one exchange per burst:

```text
board -> sim   u64 t_ns  u32 len  bytes      the burst, stamped with the virtual time it left at
                                             (len 0: the time alone, every 10 ms of a quiet bus)
sim -> board   u32 busy_ns  u32 len  bytes   the answer, and when (from t) the wire has carried it
```

The machine stands still until the answer arrives: the call blocks in the SoC's service. The
answer enters UART2's receive FIFO at `t + busy`. A Dynamixel bus speaks only when spoken to, so
this is all the synchronisation the duck needs. The emulator's speed never makes a 50 Hz tick late:
a slow stretch of emulation is a slow stretch of the world too. Two more things make it work:

- **The bus poll.** While a bus is attached, an idle machine wakes at least every 100 µs
  (`rk3566::BUS_POLL_NS`, ten bytes at 1 Mbaud) to pump the port. Without it, the host's idle wait
  slept through replies until the guest's next timer, and `robotd` timed out a quarter of its
  reads.
- **One exchange per burst.** The 8250 driver writes a packet a few bytes per interrupt. The port
  holds the bytes until a pump finds no new ones, then sends the burst stamped with its last
  byte's time. One exchange per piece cost about 76 round trips per tick.
- **`--no-catch-up`** (implied by `clocked:`, or `SBC_IDLE=no-catch-up`): time the guest lost while
  computing, beyond `pacing::CATCH_UP` (100 ms), is never raced back through idle time. So after
  the slow boot the world moves at the wall clock's pace, not in fast-forward. Smaller lags, which
  are mostly the host's idle sleeps overshooting, are still made up. Forgiving those too slowed
  the guest's clock to 0.73× (`cli/src/pacing.rs` `without_lag`).

Measured with `robotd` 0.25.0, the v11 policy set, and the clocked link: healthy, 50.0 of
50.0 Hz, 0 missed ticks, the bus ok, the IMU board ready. Once booted, the guest's clock and the
world run at 1.00× the wall clock. The policy stands the duck up from sitting and walks it.

## Not modelled

UART2's bus state is not in snapshots. Not modelled: the Zero 3W's AIC8800 Wi-Fi and Bluetooth,
USB, HDMI, the Mali-G52, the CRU, pinctrl and GPIO, I²C (the Microduck HAT's BMI088 and ToF), and
I²S (its TLV320AIC3104 codec). Armbian brings these drivers up and finds no device.
`serial-getty@ttyFIQ0` times out after 90 s: the reduced DT has no FIQ debugger. Device-tree
overlays from `armbianEnv.txt` are not applied (the DT is generated).
