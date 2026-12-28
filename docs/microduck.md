# Microduck (RK3566, face board V1.0): Pollen's own image

`--board microduck` is Pollen Robotics' Microduck as it ships: Seeed's RK3566 board with the V1.0
face board. It boots Pollen's production image unmodified: the `.wic` of a `microduck_yocto`
release (microduck-os 1.5.0, `microduck-face-board-v1`), from the eMMC, RAUC slot A (`--slot b`
for B). [duck-sim](https://github.com/joakimeriksson/duck-sim) (the duck's MuJoCo world, a separate project) is the world: the 15 XL330 servos
and the IMU board on the bus, the body in MuJoCo, and what the head sees, hears and feels. All of
Pollen's daemons run under the image's systemd (`robotctl health`: `robotd`, `configd`,
`updaterd`, `btd`, `netpadd`, `autod`, `mediad`, `tofd`, `nfcd`, `mapd`). `padd` stays stopped
by its own start condition, as on a duck with no gamepad paired.

The machine is the Radxa Zero 3W's (`docs/radxa-zero3.md`): `Chip::Rk3566` in `rk3588/`, with the
duck's devices added. The board is `BoardModel::Microduck`.

## Run it

duck-sim's `scripts/microduck-run.sh` starts both. `scripts/microduck-image.sh` fetches and
decompresses the release first. The page is at http://127.0.0.1:8100/, and Pollen's own console
(`duckctl open`) is at `/duck-console/`. Boot takes about 80 s on an M-series Mac, and then the
world runs at the wall clock's pace. The emulator's part of the command:

```sh
sbc-emu run --board microduck --emmc microduck-image-microduck-face-board-v1.rootfs-*.wic --ram-mb 1024 \
    --dynamixel clocked:HOST:PORT        # the servo bus, UART3 (/dev/ttyS2 by the image's alias swap)
    --camera-feed tcp:HOST:PORT          # the world's senses (below) and the face LEDs back
    --audio-out tcp:HOST:PORT            # the speaker's PCM
    --usb-device-fwd udp:HOST:PORT-:4210 # the USB-C gadget's network: duck-sim's page is a netpadd gamepad
    --wifi ssid=NAME,psk=KEY             # the access point the WQ9201S finds; --wifi-fwd tcp:H:P-:22 forwards in
    --identity FILE                      # chip id, label serial and setup key, made once and kept
    --append "systemd.debug_shell=ttyS3 systemd.mask=serial-getty@ttyS3.service"   # a root shell on the console
```

The console is UART2 (`ttyS3`, 1.5 Mbaud). Every run boots the image as shipped: nothing is
written back to the `.wic`. The `--append` line is the only change, and it is on the kernel
command line: it gives the console a root shell instead of a login prompt.

## What is emulated

| Device | As Pollen's DT has it | Model |
|---|---|---|
| Servo bus | UART3, 1 Mbaud | `rk3566::ClockedPort` to duck-sim: the world steps to each burst's virtual time (`docs/radxa-zero3.md`) |
| Camera | GC2093 on I2C2 → CSI-2 D-PHY → ISP (`rkisp` v21, 3A statistics) | `duck_camera.rs`, `rkisp.rs`, `rk_iommu.rs`: duck-sim's render, through the ISP's colour pipeline, into the buffers `v4l2src` gets |
| Video encoder | RKVENC (VEPU540) through `mpp_service` | `rkvenc.rs`, `peripherals/src/h264.rs`: H.264 baseline (CAVLC), from UYVY, YUYV or NV12 |
| Sound out | I2S1 (TDM) → RK809 codec, card `rockchiprk809` | `duck_audio.rs`, `i2s_tdm.rs`: what the speaker plays goes to `--audio-out` |
| Microphones | PDM `face-mic` pair, and the RK809's ADC | `mic.rs`: what duck-sim sends (`DKAF`), resampled; a quiet room's noise until then |
| Wi-Fi | WQ9201S on SDMMC1 (`wq_sdio`) | `peripherals/src/wq9201s.rs`: firmware download, scans, WPA2, data; `sbc-net` is the access point (192.168.4.0/24) |
| Bluetooth | UART1, `hci0` | `peripherals/src/hci.rs`: BlueZ powers it and `btd` registers its service |
| USB-C | DWC3 as a gadget | `peripherals/src/dwc3.rs`: the image's own gadget (network and DHCP) |
| NFC | ST25R100 on SPI1 (`/dev/spidev1.0`) | `peripherals/src/st25r100.rs`: NTAG215s with one NDEF Text record, at the beak or the head (`DKNF`) |
| Time of flight | VL53L8CX on SPI3 (`/dev/spidev3.0`) | `peripherals/src/vl53l8cx.rs`: ST's driver ranges 8×8 at 15 Hz from duck-sim's rays (`DKTF`) |
| Face LEDs | AW21009 (9 channels) at I2C3 0x20, AW2023 (RGB flashlight) at 0x45 | `peripherals/src/awinic.rs`, `duck_face.rs`: Pollen's drivers make `/sys/class/leds/face:*`; what they show goes back (`DKLS`) |
| Head IMU | LSM6DSV16X at I2C3 0x6a, read by `robotd` from `/dev/i2c-3` | `peripherals/src/lsm6dsv.rs`: the FIFO and the SFLP game vector, fed the head's motion (`DKHI`) |
| Face button | gpio-keys `face-keys`, KEY_ENTER on GPIO4_D0 | the RK3566's GPIO banks (`rk3566::GPIO_BANKS`, `gpio.rs`) and pin controller: `configd`'s 5 s hold opens ssh on Wi-Fi (`DKBT`) |
| Identity | OTP chip id, FT24C32A EEPROM on I2C1 | `duck_board.rs`: the duck keeps its name and setup code across runs |
| Power | RK809 on I2C0 | `peripherals/src/rk808.rs`: regulators, RTC, power key |

### The world link

`--camera-feed` carries duck-sim's side of the duck's senses. Each message is a 16-byte header
(4-byte magic, u16, u16, u32 sequence, u32 payload length, little-endian) and its payload.
`rk3588/src/camera_feed.rs` is the reference:

| Magic | Direction | Payload |
|---|---|---|
| `DKCF` | to the board | a picture, RGB24 |
| `DKTF` | to the board | 64 u16 distances, mm |
| `DKNF` | to the board | an NFC tag's text, and the antenna (0 takes it away) |
| `DKAF` | to the board | microphone samples, mono i16 |
| `DKHI` | to the board | the head's orientation, angular rate and specific force, in the chip's axes |
| `DKBT` | to the board | the face button, held or let go |
| `DKLS` | to duck-sim | the 12 face LED levels, when they change |

### Lock-step

`--dynamixel lockstep` makes the duck a node of a lock-step kernel instead: the servo bus is the
kernel's `dynamixel` port, the head IMU, the depth zones and the button come as its signals, the
RTC starts at a fixed time, and two runs with the same inputs are byte-identical. The camera has
no picture there. `docs/lockstep.md` has the details; asimov-twin's
`scripts/run-duck-lockstep.sh` runs it, alone or in one world with the Asimov 1.

## Measured

All of these were measured on microduck-os 1.5.0 with daemon 0.24.2:

- **Control loop:** `robotd` is healthy at 50.0 of 50.0 Hz with 0 missed ticks. The policy stands
  the duck up and walks it.
- **Camera:** 30 fps 1280×720 UYVY captured. Pollen's console plays the H.264 over WebRTC at
  about 14 fps. `mediad` uses 0.8% of a core: frames go from the ISP to the encoder without a copy.
  The world keeps 0.99× the wall clock while streaming.
- **Head IMU:** `robotctl head-imu` read pitch +17°, yaw −24°. The physics' camera had pitch +15°,
  heading −25° (the walking head sways).
- **Face button:** a 7 s hold is two interrupts, and `configd` logs "face button held: ssh open on
  wifi for 30 min".
- **Flashlight:** `robotctl flashlight on` sets the three `face:rgb:*` LEDs to 255, and duck-sim's
  page shows them.
- **Detectors:** with `[duck_detector] enabled = true` in `/var/lib/robot/robotd.toml`, `mediad`
  tries the `.rknn` ("failed to open rknpu module") and runs the `.onnx` on the CPU, as Pollen's
  fallback intends: 211 ms a look at 2 Hz. `robotd` keeps its 50 Hz, but the emulated machine
  slows to 0.79× the wall clock. Both detectors are off by default, as Pollen ships them.

## In the browser

The WebAssembly build boots the same image in a browser tab (`wasm/src/microduck.rs`,
`sbc_boot_microduck`). duck-sim's `web/` pages run it in a worker, with the world on MuJoCo's
WebAssembly build; they are live at <https://joakimeriksson.github.io/duck-sim/?os>, where a
visitor chooses their own copy of Pollen's image (it is not hosted). The links are the native ones, carried by calls instead of sockets:

- **Servo bus:** `sbc_bus_exchange`, an import the page provides. Each burst goes out with its
  virtual time; the page steps its physics to that time and answers before the call returns.
  The same clocked exchange as `--dynamixel clocked:`.
- **Senses:** `sbc_duck_feed` takes duck-sim's `--camera-feed` messages
  (`rk3588::camera_feed::apply`, shared with the socket thread). `sbc_duck_leds` returns the face
  LEDs and `sbc_audio_take` the speaker.
- **Gamepad:** `sbc_duck_pad` sends a datagram from the USB-C PC to `netpadd` on
  192.168.42.1:4210 (`sbc_net::client::Client::send_udp`), and `sbc_duck_pad_take` returns the
  board's replies.
- **Wi-Fi:** the access point `duck-sim` with DHCP, DNS and SNTP, and nothing behind it
  (`Machine::attach_wifi_isolated`).
- **Pacing:** the `REAL_TIME` flag is `--no-catch-up`, so systemd's timers pass in real time as on
  the native board.

Build it with the `microduck` feature (`SBC_WASM_FEATURES=microduck tools/wasm-build.sh`), then
`node tools/wasm-smoke-microduck.mjs [seconds] IMAGE` boots it headless. The feature adds the
import `env.sbc_bus_exchange`, which only duck-sim's page provides; without it the build loads with
the imports every other page gives, and the Microduck's bus is silent.

Call `sbc_jit(1)` after `sbc_boot_microduck`: before it there is no machine, and the CPUs stay
interpreted.

Measured on an M-series Mac, microduck-os 1.5.0, one WebAssembly thread:

| | Node | Chrome |
|---|---|---|
| Speed (JIT) | 60–90 MIPS | 40–80 MIPS |
| Boot to `netpadd` driving | about 7 min (94 s of board time) | about 17.5 min, with a Node run competing |
| `robotd` | 50.0 of 50.0 Hz, 0 missed | 50.0 of 50.0 Hz, 0 missed |
| World while walking | 0.32× real time | about 0.3× real time |

The booted board is about 93% idle, but its four cores still execute about 260 million
instructions a second, more than one thread can run. The world follows the board's clock, so the
duck walks in slow motion instead of missing ticks. Running each core on its own thread is what
would bring it to real time.

After `reboot` the browser builds a new machine on the same disk. Its RK809 clock starts at the
page's boot time plus the old machine's uptime, so a time the guest set with `hwclock -w` before
the reboot doesn't carry over.

What the browser can't reach: Pollen's console page and SSH (no host sockets for
`--wifi-fwd`), and the image itself, which the page serves from the user's own copy.

## Not modelled

- **The NPU.** There is no `/dev/rknpu`, so the detectors run on the CPU, slowly (above).
  `librknnrt` is closed and drives undocumented hardware.
- **The RGA 2D engine.** The device tree has no RGA node, so its driver logs a bind failure. The
  camera path doesn't use it: `mpph264enc` gives the encoder UYVY directly.
- **The Mali-G52 and HDMI.** The duck has no display.
- **The CRU, and power and clock domains.** The registers keep what is written. SPI and UART DMA
  are not modelled either: the drivers say so and use interrupts.
- **Radios beyond the emulator.** Bluetooth reaches nothing outside it, so a phone can't pair. Wi-Fi
  reaches the emulated access point, and the internet only with `--wifi-nat on`. Without that,
  `updaterd`'s Hub fetches fail.
- **Parts of the face board's chips.** The AW2023's breathing patterns and interrupt, and the
  AW21009's patterns (Pollen's drivers use neither). The LSM6DSV16X's gravity and gyro-bias SFLP
  words, compression, the sensor hub, MLC and FSM.
- **Snapshots of the duck's own devices.** `--snapshot` saves the CPUs, memory and the shared SoC
  blocks, but not the duck's own devices: servo bus, camera, audio, radios, SPI and I2C3.
