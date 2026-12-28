# Working in this repository (all agents: Claude Code, Codex, others)

Several agents work on sbc-emu at the same time. Everything reaches `main` through a pull
request; nobody pushes to `main` directly. GitHub cannot enforce this on this plan, so it is
the rule here. [CONTRIBUTING.md](CONTRIBUTING.md) has the rules for everyone; this file adds
what agents working in parallel need.

## Branches and worktrees

- One agent, one branch, one git worktree. Never work in another agent's worktree or commit
  to its branch: `git worktree list` shows who is where.
- Branch names: `<agent>/<topic>`, e.g. `claude/firefox-glyphs`, `codex/orangepi5-usb`.
- Start from the current `main`:
  ```sh
  git fetch origin
  git worktree add ../sbc-emu-<topic> -b <agent>/<topic> origin/main
  ```
- Keep a branch small and about one thing; several small PRs merge more easily than one big
  one.

## Pull requests

1. Rebase on `origin/main` before opening (and again if `main` moved): `git rebase origin/main`.
2. Before pushing, check that nothing broke:
   - `cargo test --workspace`
   - `cargo build --release`
   - the browser build: `"$(rustup which cargo)" check --target wasm32-unknown-unknown -p sbc-emu-wasm`
   - for changes to a board, its boot scripts (`scripts/*.txt`); for GPU changes, the GL suite
     (`scripts/gpu-gltest.txt` with `tools/gpu_server.py`, and `tests/gpu/run-snap-mesa.sh`)
3. Open the PR with `gh pr create --base main`. In the description, say:
   - what changed and why;
   - how it was tested (commands and results);
   - what is known not to work.
4. Merge with a merge commit or rebase, never a force-push to `main`. Delete the branch after.
5. A PR that touches shared crates (`emu-core`, `arm-a64`, `sbc-net`, `cli`, the board
   facade) names the other agents' areas it affects, so their owners can look before merging.

## Areas

Who is working where right now (update this table when you start or finish something):

| Area | Crates / paths | Agent |
|---|---|---|
| Raspberry Pi 4: SoC, GPU (V3D), display, Ubuntu | `bcm2711/`, `v3d/`, `cli/src/vnc*.rs`, `web/` | Claude Code |
| Raspberry Pi 3 (BCM2837), plan: `docs/rpi3-plan.md` | `bcm2837/` (its H.264 decoder behind the `h264` feature: `docs/h264-decoder-eval.md`), `cli/src/pi3.rs`, `scripts/rpi3-*`, `tools/rpi3-h264-play.c`, its VideoCore IV 3D GPU `vc4-3d/` (`docs/raspberry-pi-3-gpu.md`); its browser page `web/rpi3.html` (`tools/wasm-smoke-rpi3.mjs`); the 3B's LAN9514 Ethernet `emu-core/src/smsc95xx.rs` and the 3B+'s LAN7515 (its USB hub `emu-core/src/usb_hub.rs`, its LAN7800 Ethernet `emu-core/src/lan78xx.rs`); uses `bcm2711/`'s blocks (changes there go through the Raspberry Pi 4 row) | Claude Code |
| Cortex-A53 timing model (`--timing` on the Pi 3 boards and the Zero 2 W, docs/a53-timing.md): cycle-approximate issue, branch prediction, caches, TLBs, DRAM | `arm-a64/src/timing.rs` and its hooks in `arm-a64/src/exec.rs`, `cpu.rs`, `mmu.rs` (each a no-op without a model: the other `arm-a64` boards are unaffected), `bcm2837::Machine::enable_timing`/`timing_command`, `--timing` and `--timing-paused` in `cli/src/pi3.rs`, the `timing` script command (`SerialBoard::timing`), the markers (`HINT #124`..`#127`; the JITs leave them to the interpreter), `tools/sbc-timing.c`, `arm-a64/tests/timing.rs`; uses the Raspberry Pi 3 row's `bcm2837/` | Claude Code (`claude/a53-timing`) |
| Raspberry Pi 5 (BCM2712), the Asimov 1 robot's head computer (`docs/raspberry-pi-5.md`): step a, the board to a shell on the debug UART; step b, PCIe and the RP1's Ethernet, USB and GPIO; the head's HAT and PCM2900C codec as `--board asimov-head` (`docs/asimov-head.md`; both in its snapshots since `pi5-machine-v4`, the sound card's state in `emu_core::usb::Devices`' flags byte); a USB stick (`--usb-drive`) on the RP1's USB; step c, the CYW43455's Wi-Fi on `sdio2` (the Pi 4's chip model, `bcm2711/src/wifi.rs`) with the SoC's GPIO bank (WL_ON) and its L2 interrupt controller; the RP1's I2C/SPI/PWM and Bluetooth follow | `bcm2712/` (`pcie.rs`, `rp1/`, `asimov_head.rs`, `periph.rs`), `cli/src/pi5.rs`, `scripts/pi5-*`, `tools/pi5-head-audio.py`; the PCM2900C chip of `emu_core::usb::Audio` (the sound card is shared with the Jetson Orin Nano's `--usb-audio`) and the stick of `emu_core::usb::Storage`; `peripherals::xhci` (its snapshots) and `sbc-net`; uses `bcm2711/`'s blocks (changes there go through the Raspberry Pi 4 row) and `arm-a64`'s 16 KiB granule | Claude Code (`claude/pi5-usb-drive-main`, `claude/cosim-snapshot`, `claude/pi5-wifi`) |
| The QPU shader JIT shared by the Raspberry Pi 3 (VideoCore IV, `vc4-3d/src/jit.rs`) and the Raspberry Pi 4 (V3D 4.2, `v3d/`): the IR, its `eval`, the AArch64 NEON and WebAssembly SIMD backends | `simd-jit/` | Claude Code (the Pi 3 and Pi 4 rows together: an API change is announced to both) |
| Multi-board foundation, Orange Pi 5 (RK3588S) and its Mali-G610 GPU (`docs/orangepi5.md`, `docs/orangepi5-gpu.md`) | `sbc-machine/`, `rk3588/` | Claude Code |
| Radxa CM5 (`docs/radxa-cm5.md`) and the Asimov 1 motion control board (`docs/asimov-mcb.md`; next: running Menlo's own firmware; plan in [asimov-twin](https://github.com/joakimeriksson/asimov-twin)) | `rk3588::BoardModel::RadxaCm5`/`AsimovMcb` and their branch of `rk3588/src/boot.rs`, `rk3588/src/gpio.rs`, `spi.rs` and `asimov_mcb.rs`, `peripherals/src/spi.rs`, `mcp2518fd.rs` and `lsm6dsv.rs`, I2C7 (`rk3588/src/lib.rs`), `cli/src/orangepi.rs` (`run_cm5`, `run_asimov_mcb`), `cli/src/cosim.rs` and `docs/cosim.md` (the first lock-step protocol, until asimov-twin moves off it), `scripts/radxa-cm5-*`, `scripts/asimov-mcb-*`, `scripts/cosim-echo.py`; uses the Orange Pi 5 row's `rk3588/` (changes there go through it); its speed: interrupt lines kept as they change instead of computed at every machine update (the MCP2518FD's INT pin, `peripherals/src/gicv3.rs`'s ready sets, the GMAC's DMA registers, the 24 MHz counter arithmetic in `arm-a64/src/sysreg.rs`; only the GIC's own system registers mark the SoC dirty, not DAIF or the counter), lock-step runs byte-identical | Claude Code (`claude/asimov-imu`, `claude/mcb-fast`, `claude/speed`) |
| Radxa Zero 3W (RK3566), the Pollen Robotics Microduck's computer (`docs/radxa-zero3.md`): Armbian from its card; UART2 as the Microduck's Dynamixel bus, raw or on duck-sim's clocked link. The Microduck itself (`docs/microduck.md`): Pollen's `microduck_yocto` image from the eMMC, with its camera, encoder, sound, Wi-Fi, Bluetooth, NFC, ToF, face LEDs, head IMU and button; also in the browser (`wasm/src/microduck.rs`, driven by duck-sim's `web/`), and as a lock-step node (`--dynamixel lockstep`: the servo bus as the kernel's `dynamixel` port, the face board's senses as signals; `docs/lockstep.md`) | `rk3588::Chip::Rk3566`, `BoardModel::RadxaZero3` and `BoardModel::Microduck`, `rk3588/src/rk3566.rs` and its branch of `rk3588/src/boot.rs`, the duck's devices (`rk3588/src/duck_*.rs`, `camera_feed.rs`, `mic.rs`, `rkisp.rs`, `rkvenc.rs`, `rk_iommu.rs`, `i2s_tdm.rs`; `peripherals/src/` `awinic.rs`, `wq9201s.rs`, `hci.rs`, `st25r100.rs`, `vl53l8cx.rs`, `h264.rs`), `cli/src/orangepi.rs` (`run_zero3`, `run_microduck`), `--no-catch-up` in `cli/src/pacing.rs`, `scripts/radxa-zero3-*`, `wasm/src/microduck.rs`, `tools/wasm-smoke-microduck.mjs`, `rk3566::LockstepPort`; uses the Orange Pi 5 row's `rk3588/` (changes there go through it) and the shared lock-step code (`cli/src/lockstep.rs`, `serial_board.rs`: named serial ports) | Claude Code (`claude/rk3566-zero3`, `claude/microduck-wasm`, `claude/microduck-lockstep`) |
| Lock-step: any serial board as a node of the Agent Simulation Protocol's co-simulation kernel (`--lockstep`, `docs/lockstep.md`) | `cli/src/lockstep.rs`, `cli/src/lockstep_fast.rs` (the fast path: binary records over a shared-memory ring after a JSON hello, agent-sim-protocol `tools/cosim/FAST_PATH.md`; `SBC_LOCKSTEP_FAST=0` keeps to JSON), `cli/src/json.rs`, the lock-step hooks in `cli/src/serial_board.rs` (`SerialBoard::lockstep_ports`, `lockstep_signals_in`, `signal_in`, `next_wake`), `rk3588::Machine::next_wake` (a running guest asks for the next slice, never a round of a few ns), `scripts/lockstep-can-echo.py`, `scripts/asimov-mcb-lockstep.yaml`; the kernel's `snapshot` message (`Next::Snapshot`, `Lockstep::snapshot_saved`, docs/lockstep.md "Snapshots") | Claude Code (`claude/lockstep-main`, `claude/speed`, `claude/cosim-snapshot`) |
| Lock-step Ethernet: a board's NIC as a lock-step kernel's `eth` port (`--net lockstep`, `docs/lockstep.md` "Ethernet"); the Raspberry Pi 5's horizon and `next_wake` | the `eth` events in `cli/src/lockstep.rs`, `SerialBoard::eth_ports`, `eth_send`, `take_eth_frames` (`cli/src/serial_board.rs`) and their implementations in `cli/src/orangepi.rs` and `cli/src/pi5.rs`; `connect_wire`, `wire_receive`, `take_wire_sent` and `Soc::wire` in `rk3588/src/lib.rs` and `bcm2712/src/machine.rs`, `bcm2712::Machine::horizon` and `next_wake` (changes there go through the Orange Pi 5 and Raspberry Pi 5 rows) | Claude Code (`claude/lockstep-main`) |
| Orange Pi One (H3), its Mali-400 GPU and the 32-bit core | `allwinner-h3/`, `mali400/`, `arm-a32/`, `cli/src/orangepi_one.rs` | Claude Code |
| RK3288 / Tinker Board (`docs/tinkerboard.md`; plan: `docs/history/rk3288-tinker-board-plan.md`) | `rockchip-rk3288/` (storage, I²C, PMIC: `dwmmc.rs`, `i2c.rs`, `rk808.rs`), `cli/src/tinkerboard.rs`, the RK3288's display (`vop.rs`, `dsi.rs`), RGA, audio (`i2s.rs`, `peripherals/src/pl330.rs`), GPIO, and its browser page `web/tinker.html` (with `wasm/`); `arm-a32` changes (also its WebAssembly JIT, `jit_wasm.rs`) go through its owner | Claude Code (the Orange Pi One session, through a sub-agent on `claude/tinkerboard-*` branches) |
| Shared device models (`peripherals/`: GIC, UART, I²C chips, timebase); used by the H3 and RK3288 machines, open to every board | `peripherals/` | Claude Code (the Orange Pi One session); changes affect the H3 and RK3288 boards |
| Orange Pi RV (StarFive JH7110) and the RV64 core (and its JIT to AArch64, x86-64 and WebAssembly, `riscv64/src/jit*.rs`) | `riscv64/`, `starfive-jh7110/`, `powervr/`, `tests/gpu/pvr/`, `cli/src/orangepi_rv.rs`, `docs/orangepi-rv.md` | Claude Code |
| Mali-T760 (Midgard) GPU of the RK3288 (`docs/mali-t760.md`) | `midgard/`, its hookup in `rockchip-rk3288/src/machine.rs`, `scripts/mali-t760-*` | Claude Code (the Orange Pi One session) |
| StarFive VisionFive 2 v1.3B: the JH7110 machine wired as this board (`starfive_jh7110::Board::VisionFive2`); changes to the shared JH7110 code go through the Orange Pi RV row's owner | `cli` board `visionfive2`, `scripts/visionfive2-*`, `docs/visionfive2.md`; its browser page (`web/board.html?b=visionfive2`, `sbc_boot_vf2` in `wasm/`; it shares the Orange Pi RV page's files) | Claude Code (the Jetson Nano session) |
| RISC-V: RV32 core (M/S/U, Sv32) and the ESP32-S31-Function-CoreBoard-1 Linux board (`docs/esp32s31.md`); the RV64 boards are in the Orange Pi RV row | `riscv-rv32/`, `espressif/` | Claude Code |
| NVIDIA Jetson Nano / Tegra X1 (`docs/jetson-nano.md`; plan: `docs/history/jetson-nano-plan.md`); the `ram_base` of `arm-a64` (RAM above physical 0) | `tegra210/`, its GPU `maxwell/`, `maxwell-shader/`, `maxwell-tex/` (`docs/jetson-nano-gpu.md`), `cli/src/jetson_nano.rs`, `scripts/jetson-nano-*`, its GPU demos (`demos/nano-gl/`, `tools/stub_library.py`) | Claude Code |
| NVIDIA Jetson Orin Nano 4GB / Tegra234 and its GA10B (Ampere) GPU (`docs/jetson-orin-nano.md`) | `tegra234/` (its GPU in `tegra234/src/gpu/`; the SM70 decoder in `maxwell-shader/src/decode_sm70.rs`), `cli/src/jetson_orin_nano.rs`, `scripts/jetson-orin-nano-*`, `tests/gpu/orin/`, `tests/gpu/run-orin-*.sh`, `demos/orin-copy/`, `demos/orin-gl/` | Codex (`codex/tegra234-direct-boot`), continued by Claude Code (`claude/orin-cuda`) |

## Never

- Force-push to `main`, or rewrite history others have pulled.
- Commit OS images, snapshots or build output (`cache/`, `target/`, `out/`, `web/assets/` are
  ignored for that reason).
- Run two emulators with `--sd-persist` on the same image (the emulator refuses).
