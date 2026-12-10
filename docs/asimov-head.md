# Asimov 1 head computer (`asimov-head`)

`--board asimov-head` is the Asimov 1 humanoid's head computer: a Raspberry Pi 5 (see
[raspberry-pi-5.md](raspberry-pi-5.md), everything there holds) with the robot's HAT on its
GPIO header and the head board's USB audio codec. It is phase 8d of the
[asimov-twin](https://github.com/joakimeriksson/asimov-twin) plan. The hardware facts come from
the robot's open hardware files as the plan's "Head" section has them (the HAT's `hwmap.py`, the
head board's PCB) and from Texas Instruments' PCM2900C datasheet (SBFS039).

It is the same machine as `pi5` (`bcm2712::Machine`) with `Machine::wire_asimov_head`
(`bcm2712/src/asimov_head.rs`), as `asimov-mcb` is the `radxa-cm5` with its carrier wired in.

| Part | Where | Model |
|---|---|---|
| Button | GPIO4, active low; a 2.2 kΩ pull-up on the HAT (430 Ω in series) | released, the line reads high whatever the pad's own pull; `button press` pulls it low |
| Green LED | GPIO17, active high | every level the guest drives is logged on the host |
| Buzzer | GPIO27, a GSD9605YB magnetic transducer (2.8 kHz) | a steady level is silent: the software has to toggle the line. Levels are logged; a line toggling at an audible rate is logged as a tone with its frequency, and `tone off` when it stops (50 ms without an edge) |
| Red LED | the TPS26631 eFuse's fault output | not visible to software: not modelled |
| Audio | TI PCM2900C (USB 1.1 audio codec, VID 08bb, PID 29c0) on the RP1's second USB host, in place of the `pi5` board's tablet | `emu_core::usb::Audio::pcm2900c` (below) |
| Camera | 2 MP; CSI-2 or USB is not known (the plan's open question 7) | `--camera` plugs sbc-emu's UVC webcam into the first USB host in place of the keyboard, for software that wants a `/dev/video0`; if the real one is CSI-2, it is missing |

## Run it

```sh
scripts/quickstart.sh asimov-head
# or, by hand, direct boot (Raspberry Pi's kernel and an Alpine initramfs with ALSA and libgpiod):
sh scripts/pi5-head-fixture.sh
sbc-emu run --board asimov-head --kernel cache/pi5-head/Image --dtb cache/pi5-head/bcm2712-rpi-5-b.dtb \
  --initrd cache/pi5-head/initramfs.cpio.gz --audio-in voice.wav --audio-out speaker.wav
# or Raspberry Pi OS Lite from the SD card (scripts/pi5-fixture.sh's card, as for the pi5 board)
sbc-emu run --board asimov-head --sd cache/os/pi5-lite-work.img --threads multi
```

`scripts/pi5-head-fixture.sh` takes the kernel, its device tree and its `snd-usb-audio` and
`uvcvideo` modules from the same raspberrypi/firmware release (1.20260915, kernel
`6.18.50-v8-16k+`), Alpine 3.24's `alsa-lib`, `alsa-utils`, `libgpiod` and `pciutils`, all
pinned by SHA-256; `/init` loads the modules, as udev would. Raspberry Pi OS's own kernel is a
different build (`6.18.50+rpt-rpi-2712`), so these modules are for the fixture's kernel only;
on Raspberry Pi OS from the card the image's own udev, modules and `alsa-utils` do the same.

Options: the `pi5` board's (an SD card or direct boot, `--threads single|multi`, `--net`,
`--hostfwd`, `--ram-mb`, a USB stick with `--usb-drive IMAGE` on the first USB host's second
USB 2.0 port, next to the keyboard or the camera), and

- `--audio-in FILE.wav`: what the codec's line input hears, a 16-bit PCM WAV file (mono or
  stereo, any rate: it is resampled to the recording's rate), from its start each time the
  guest starts a recording, silence after it;
- `--audio-out FILE.wav`: what the guest plays on the codec, 16-bit stereo at 48 kHz (raw PCM to
  any path that does not end in `.wav`), after the codec's mute and volume;
- `--camera`, or `--camera-source avfoundation:N|v4l2:DEV|VIDEO`: the USB webcam (a test
  pattern, or pictures from the host), as on the Jetson boards;
- `--events FILE`: the run as NDJSON (`cli/src/events.rs`), with a `gpio` event for every change
  on the HAT: `{"type":"gpio","t":4801846000,"node":1,"seq":12,"pin":"GPIO17","name":"led","level":1}`,
  or `"tone_hz":2115` (0 when the tone stops).

On the console the HAT's changes show as they happen, stamped with virtual time:

```
[asimov-head] gpio GPIO17 (led) -> 1 at t=4.922636s
[asimov-head] gpio GPIO27 (buzzer) tone 2116 Hz at t=5.327292s
[asimov-head] gpio GPIO27 (buzzer) tone off at t=5.625607s
[asimov-head] gpio GPIO4 (button) -> 0 at t=6.765355s
```

The machine looks at the HAT's lines after every device access (`Soc::device_lines`), so each
GPIO register write the guest makes is seen at the time of the access that made it, on one
thread and with a thread per core (`--threads multi`). A tone's frequency is the mean of up to
its last eight periods; a change of more than 5 % is reported, at most once every 50 ms. With
one thread the guest's toggling follows virtual time and is repeatable (`gpioset -t 179us`
toggles at 2116 Hz: its sleeps overshoot); with `--threads multi` virtual time follows the
host's clock, so the guest toggles as fast as the host lets it, slower and unevenly on a loaded
host (1100 to 1800 Hz in one run at load 13), and the reported tone changes with it.

In a `--script`: `button press` and `button release`; `gpio GPIO4 0|1` also works (`gpio GPIO4
float` leaves the line to the pad's own pull, as if the HAT's pull-up were gone); `wait-gpio TEXT` waits for a change whose line has `TEXT` (`GPIO17 (led) -> 1`,
`GPIO27 (buzzer) tone`).

In the guest (`libgpiod` and `alsa-utils` are in the fixture):

```sh
gpioset -c gpiochip0 17=1                  # the LED on (until gpioset ends)
gpioset -c gpiochip0 -t 179us 27=1         # the buzzer: toggled, a tone
gpiomon -c gpiochip0 -e falling 4          # button presses
aplay -l; arecord -l                       # card 0: CODEC [USB AUDIO CODEC]
arecord -D hw:CODEC -f S16_LE -c 2 -r 48000 -d 5 rec.wav
aplay -D hw:CODEC rec.wav
amixer -c CODEC sset PCM 50%
```

## The PCM2900C

`emu_core::usb::Audio` is sbc-emu's USB Audio Class 1 sound card (the Jetson Orin Nano's
`--usb-audio`, a "USB PnP Audio Device" dongle); `AudioChip::Pcm2900c` gives it the PCM2900C's
descriptors and controls, as the datasheet's "Device configuration" describes them:

- the device: USB 1.1 at full speed, an 8-byte EP0, VID 0x08bb, PID 0x29c0, bcdDevice 1.00, the
  strings "BurrBrown from Texas Instruments" and "USB AUDIO CODEC", no serial number; bus
  powered, 100 mA;
- four interfaces: 0 AudioControl, 1 playback (endpoint 2 OUT, isochronous, adaptive), 2
  recording (endpoint 4 IN, isochronous, asynchronous; synchronous at 11.025 kHz), 3 HID
  (consumer control: mute, volume up, volume down on endpoint 5; nothing is pressed, the head
  board's HID pins are not wired as far as is known);
- the topology: input terminal 1 (USB streaming, stereo) -> feature unit 3 -> output terminal 2
  (speaker); input terminal 4 (line connector, stereo) -> output terminal 5 (USB streaming);
- feature unit 3: master mute and a volume per channel, 0 to -64 dB in 1 dB steps (master
  volume and per-channel mute stall, as the datasheet says). Linux shows them as `PCM` in
  `amixer`. Recording has no controls;
- playback settings 1-4: 16-bit stereo, 16-bit mono, 8-bit stereo, 8-bit mono, each at 32, 44.1
  or 48 kHz (a sampling-frequency control on the endpoint); recording settings 1-18: 16- and
  8-bit, stereo and mono, at 48, 44.1, 32, 22.05, 16, 8 and 11.025 kHz, one rate each.

Linux binds it with `snd-usb-audio` (a module of the stock kernel: the fixture adds it, from the
same firmware release, and `/init` loads it) and `usbhid` (the HID interface). ALSA calls the
card `CODEC`.

Recording starts the line input from the start of `--audio-in` when the guest selects a
streaming setting; snd-usb-audio drops the packets that come before its trigger (a millisecond
or a few), so a recording can begin that far into the file.

## Tested

`scripts/pi5-head.sh` passes, with one thread and with `--threads multi` (`scripts/pi5-head.sh
target/release/sbc-emu --threads multi`): about 7 s of virtual time, paced to the wall clock (7.3
and 6.9 s of host time on an M-series Mac at load 13 to 15). It makes a known WAV
(`tools/pi5-head-audio.py make`: 1 s of 48 kHz stereo, integer-only, so the same bytes on every
host), runs `scripts/pi5-head.txt` on the fixture's direct boot with it as `--audio-in` and
`--audio-out` and `--events` to temporary files, and compares:

- `lsusb` shows `08bb:29c0 BurrBrown from Texas Instruments USB AUDIO CODEC`; `aplay -l` and
  `arecord -l` show `card 0: CODEC [USB AUDIO CODEC], device 0: USB Audio`; `amixer` shows the
  `PCM` control with 65 steps;
- the guest records 1.1 s of the line input (`arecord -D hw:CODEC -f S16_LE -c 2 -r 48000`) and
  plays the recording back (`aplay`); `tools/pi5-head-audio.py compare` finds the input in what
  was played, sample for sample (`ROUNDTRIP_OK: 47952 of 48000 frames sample for sample (the
  recording started 48 frames into IN.wav)`; with threads also `48000 of 48000`, started 0
  frames in);
- `gpioset` on GPIO17 shows `GPIO17 (led) -> 1` and `-> 0` on the host; `gpioset -t 179us` on
  GPIO27 shows a tone (2116 Hz with one thread; 1100 to 1800 Hz with threads, above) and `tone
  off`; `gpioget` reads GPIO4 high (released), a `button press` is a falling edge `gpiomon` sees,
  `gpioget` reads it low, and high again after `button release`;
- `--events` has the LED's change.

`scripts/pi5-head-sd.txt` runs the board on Raspberry Pi OS Lite from the SD card
(`scripts/pi5-fixture.sh`'s card): the image's udev loads `snd-usb-audio`, its `aplay -l` and
`arecord -l` list the card, a one-second recording is played back, and the LED, the buzzer's tone
and the button work as above (56 s of host time with `--threads multi` at load 6 to 8; 66 s on one thread at load 6 to 10,
where the tone is 2098 Hz).

By hand: `--camera` (`uvcvideo` binds it, `/dev/video0` is `Virtual USB Camera`, `lsusb` shows
it and the codec).

Unit tests: `emu-core/src/usb.rs` (`pcm2900c_descriptors`, `pcm2900c_controls_and_streams`:
the descriptors, the feature unit's requests and stalls, playback in its four formats, recording
in a setting's own rate, stereo, mono mixed down and 8-bit; the dongle's own tests, and
GET_INTERFACE stalling for an interface the chip does not have), `bcm2712/src/asimov_head.rs`
(the LED's and the button's events, the button's pull-up, a buzzer toggled at 2.8 kHz as one tone
event and silence after 50 ms, a jittery toggle reported at most every 50 ms),
`bcm2712/src/machine.rs` (`the_asimov_head_hat_on_the_rp1s_gpio`: GPIO writes through the RP1's
BAR1 seen by the HAT, the tone's silence as a device deadline, the button, a snapshot round trip and the plain
`pi5` refusing it),
`cli/src/events.rs` (the `gpio` events), `cli/src/wav.rs` (stereo files), `cli/tests/boards.rs`
(the board's options).

## Snapshots

`--snapshot`, `--restore`, a script's `save` and a lock-step kernel's `snapshot` (docs/lockstep.md)
keep the HAT (the lines' last levels, the buzzer's tone, events not yet taken) and the PCM2900C
(streaming settings, controls, where its streams are) since the snapshot layout
`pi5-machine-v4`. What the host has not yet taken from the speaker (`--audio-out` is written
by the run that played it) and the `--audio-in` file (given again to the restored run) are not
in it. Not with `--camera` (the USB camera is not in the format).

## Not done

- The PCM2900C's HID buttons (the head board does not seem to wire them), its 8-bit formats are
  modelled but untested in a guest; the codec's analog side (the NS4110B amplifier, the
  GTA2718B microphones) is what `--audio-in` and `--audio-out` stand for.
- snd-usb-audio drops the capture packets that come before its trigger, so a recording can
  begin a millisecond or a few into `--audio-in`; about 5 ms at the end of a playback is still in
  flight when `aplay` stops.
- The camera's real interface (open question 7). If it is CSI-2, it needs the RP1's MIPI
  receiver and the ISP: out of scope.
- The RP1's I2C, SPI and PWM (still from 8b) and Wi-Fi (8c); Menlo's own image has not been
  tried. A Pi 5 OS image on a USB stick boots too (`--usb-drive`, the `pi5` board's option; see
  [raspberry-pi-5.md](raspberry-pi-5.md), "An OS image on a USB stick").
