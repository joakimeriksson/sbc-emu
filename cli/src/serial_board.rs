//! Serial-console run loop shared by the direct-boot bring-up boards (Orange Pi 5,
//! Orange Pi One): option validation, `--script` automation, host stdin with the
//! Ctrl-A x escape, wall-clock pacing of idle time and guest reset/power-off, and for
//! boards with a display `--screenshot`, `--vnc` and the `screenshot FILE` script command.
use crate::{arg, events::Events, gdb::{self, Gdb}, lockstep::{self, Lockstep}, vnc::{Screen, Vnc}};
use peripherals::mcp2518fd::CanFrame;
use sbc_machine::{Machine as HostMachine, Stop};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::mpsc,
    time::{Duration, Instant},
};

/// A board machine as the serial loop needs it.
pub(crate) trait SerialBoard: gdb::Target {
    fn host(&mut self) -> HostMachine<'_>;
    /// Virtual time in nanoseconds.
    fn now(&self) -> u64;
    fn instret(&self) -> u64;
    /// One-line execution summary plus any unmodelled-hardware notes.
    fn report(&self, tag: &str);
    /// The machine as a snapshot file, and back (into a machine made with the same options).
    fn save(&self) -> Result<Vec<u8>, String> {
        Err("snapshots are not implemented for this board".into())
    }
    fn restore(&mut self, _file: &[u8]) -> Result<(), String> {
        Err("snapshots are not implemented for this board".into())
    }
    /// The board's display, if it has one.
    fn screen(&mut self) -> Option<&mut dyn Screen> {
        None
    }
    /// Start keeping what the board plays (for `--audio-out`); false: it has no audio.
    fn capture_audio(&mut self) -> bool {
        false
    }
    /// The samples played since the last call: the rate (Hz) and 16-bit stereo.
    fn take_audio(&mut self) -> (u32, Vec<i16>) {
        (0, Vec::new())
    }
    /// Start keeping what the board plays on HDMI (for `--hdmi-audio-out`), when that is a
    /// separate output from `--audio-out`'s; false: it has none.
    fn capture_hdmi_audio(&mut self) -> bool {
        false
    }
    /// The HDMI samples played since the last call: the rate (Hz) and 16-bit stereo.
    fn take_hdmi_audio(&mut self) -> (u32, Vec<i16>) {
        (0, Vec::new())
    }
    /// The timing model (the `timing on|off|reset|report` script command; docs/a53-timing.md):
    /// a report to print, if asked for one. Err: the board has no model, or `what` is unknown.
    fn timing(&mut self, _what: &str) -> Result<Option<String>, String> {
        Err("this board has no timing model".into())
    }
    /// Plug the HDMI monitor in or out (the `hdmi connect|disconnect` script command); false:
    /// the board has no such port.
    fn set_hdmi_connected(&mut self, _on: bool) -> bool {
        false
    }
    /// Drive a GPIO pin from outside (the `gpio PIN 0|1|float` script command): `None` lets it
    /// float. Err: the board has no such pin, or no GPIO command.
    fn set_gpio(&mut self, pin: &str, _level: Option<bool>) -> Result<(), String> {
        Err(format!("this board has no gpio script command (pin {pin})"))
    }
    /// Press or release the board's button (the `button press|release` script command). Err:
    /// the board has none.
    fn press_button(&mut self, _down: bool) -> Result<(), String> {
        Err("this board has no button".into())
    }
    /// What the guest did to the lines the board watches (an LED, a buzzer, a button) since the
    /// last call.
    fn take_gpio_events(&mut self) -> Vec<GpioEvent> {
        Vec::new()
    }
    /// The board's CAN buses, by name (none: no CAN).
    fn can_buses(&self) -> &'static [&'static str] {
        &[]
    }
    /// A frame from another node onto a CAN bus (the `can BUS FRAME` script command, a
    /// co-simulator). Ok(false): the controller did not take it. Err: no such bus.
    fn can_send(&mut self, bus: &str, _frame: &CanFrame) -> Result<bool, String> {
        Err(format!("this board has no CAN buses ({bus})"))
    }
    /// What the board's buses carried since the last call: (bus, when (ns), frame).
    fn take_can_frames(&mut self) -> Vec<(&'static str, u64, CanFrame)> {
        Vec::new()
    }
    /// The board's Ethernet ports given to a lock-step kernel (`--net lockstep`), by name; none
    /// when its network goes elsewhere (or nowhere).
    fn eth_ports(&self) -> &'static [&'static str] {
        &[]
    }
    /// A frame from another node for Ethernet port `port` (whole, without FCS), now. Ok(false):
    /// the MAC did not take it (receiver off, queue full). Err: no such port.
    fn eth_send(&mut self, port: &str, _frame: &[u8]) -> Result<bool, String> {
        Err(format!("this board has no Ethernet port {port} given to lock-step (--net lockstep)"))
    }
    /// The frames the board's MACs sent on those ports since the last call: (port, when (ns),
    /// frame).
    fn take_eth_frames(&mut self) -> Vec<(&'static str, u64, Vec<u8>)> {
        Vec::new()
    }
    /// The board's serial lines given to a lock-step kernel besides its console (the Microduck's
    /// servo bus with `--dynamixel lockstep`), by name; none by default.
    fn serial_ports(&self) -> &'static [&'static str] {
        &[]
    }
    /// Bytes from a lock-step kernel on one of them: the first complete at `t`, the last at
    /// `t_end` (machine ns; None: at the line's own pace). False: the line dropped some.
    fn serial_send(&mut self, port: &str, _t: u64, _t_end: Option<u64>, _data: &[u8]) -> Result<bool, String> {
        Err(format!("this board has no serial port {port} given to lock-step"))
    }
    /// What the guest sent on them since the last call: (port, machine ns, bytes).
    fn take_serial_sent(&mut self) -> Vec<(&'static str, u64, Vec<u8>)> {
        Vec::new()
    }
    /// Virtual time (ns) the next `run` does not go past (a co-simulation's next exchange).
    fn set_horizon(&mut self, _t: u64) {}
    /// The bus of the board's IMU a co-simulator can feed (`imu` in the hello), if it has one.
    fn imu_bus(&self) -> Option<&'static str> {
        None
    }
    /// A sample for the IMU at `t` (ns): angular rate (rad/s), specific force (m/s²), °C.
    fn imu_sample(&mut self, _t: u64, _gyro: [f64; 3], _accel: [f64; 3], _temp: f64) {}
    /// The ports the board offers a lock-step kernel (`--lockstep`, lockstep.rs): its CAN buses,
    /// its Ethernet ports given to it (`--net lockstep`), its serial lines given to it and its
    /// console.
    fn lockstep_ports(&self) -> Vec<lockstep::Port> {
        let can = self.can_buses().iter().map(|b| lockstep::Port::new(b, "can"));
        let eth = self.eth_ports().iter().map(|p| lockstep::Port::new(p, "eth"));
        let serial = self.serial_ports().iter().map(|p| lockstep::Port::new(p, "serial"));
        can.chain(eth).chain(serial).chain([lockstep::Port::new(lockstep::CONSOLE, "serial")]).collect()
    }
    /// The signals it takes in: its IMU's samples as `imu`, if it has one.
    fn lockstep_signals_in(&self) -> Vec<lockstep::Signal> {
        if self.imu_bus().is_some() { vec![lockstep::IMU] } else { Vec::new() }
    }
    /// The signals it gives out (`signal` events when they change): none here; the Asimov 1
    /// head's LED and buzzer (`take_gpio_events`, `GpioEvent::signal`).
    fn lockstep_signals_out(&self) -> Vec<lockstep::Signal> {
        Vec::new()
    }
    /// A signal's value from a lock-step kernel at `t` (machine ns), in its declared layout.
    fn signal_in(&mut self, t: u64, name: &str, value: &[f64]) -> Result<(), String> {
        match (name, value) {
            ("imu", [gx, gy, gz, ax, ay, az, rest @ ..]) if self.imu_bus().is_some() && rest.len() <= 1 => {
                self.imu_sample(t, [*gx, *gy, *gz], [*ax, *ay, *az], rest.first().copied().unwrap_or(25.0));
                Ok(())
            }
            ("imu", _) if self.imu_bus().is_some() => Err(format!("signal imu: expected [gx, gy, gz, ax, ay, az, temp], got {} values", value.len())),
            _ => Err(format!("this board takes no signal {name}")),
        }
    }
    /// The earliest virtual time (ns) the guest needs to run again: now or earlier while a core
    /// is runnable, else its next timer or device deadline. None: the board cannot tell (a
    /// lock-step kernel then wakes it every slice).
    fn next_wake(&mut self) -> Option<u64> {
        None
    }
}

/// A watched GPIO line changed (`SerialBoard::take_gpio_events`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GpioEvent {
    /// virtual time (ns)
    pub t: u64,
    /// the board's name for the line (GPIO17) and what is on it (led)
    pub pin: String,
    pub name: &'static str,
    pub change: GpioChange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GpioChange {
    Level(bool),
    /// the line toggles at this many Hz (0: it stopped)
    Tone(u32),
}

impl GpioEvent {
    /// As a lock-step signal: a level by the line's name (`led` 1), a tone as `NAME_hz`.
    pub(crate) fn signal(&self) -> (String, f64) {
        match self.change {
            GpioChange::Level(l) => (self.name.to_owned(), l as u8 as f64),
            GpioChange::Tone(hz) => (format!("{}_hz", self.name), hz as f64),
        }
    }
}

impl std::fmt::Display for GpioEvent {
    /// `GPIO17 (led) -> 1`, `GPIO27 (buzzer) tone 2800 Hz`, `GPIO27 (buzzer) tone off`
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self.change {
            GpioChange::Level(l) => write!(f, "{} ({}) -> {}", self.pin, self.name, l as u8),
            GpioChange::Tone(0) => write!(f, "{} ({}) tone off", self.pin, self.name),
            GpioChange::Tone(hz) => write!(f, "{} ({}) tone {hz} Hz", self.pin, self.name),
        }
    }
}

/// Under lock-step, `--audio-out` as a timeline: the samples written so far (stereo, interleaved),
/// and silence put in before a sound that starts after a pause of more than 20 ms of virtual time.
#[derive(Default)]
struct AudioClock {
    written: u64,
}

impl AudioClock {
    /// `n` samples (interleaved) the board made up to virtual time `now_ns` at `rate` Hz are about
    /// to be written: first the silence since the last ones, if there was a pause.
    fn pad(&mut self, out: &mut AudioOut, rate: u32, now_ns: u64, n: usize) {
        if rate == 0 || n == 0 { return; }
        let due = (u128::from(now_ns) * u128::from(rate) / 1_000_000_000) as u64 * 2;
        let start = due.saturating_sub(n as u64);
        let gap = start.saturating_sub(self.written) & !1;
        if gap > u64::from(rate) / 50 * 2 {
            let zeros = vec![0i16; 1 << 16];
            let mut left = gap;
            while left > 0 {
                let k = left.min(zeros.len() as u64) as usize;
                out.push(rate, &zeros[..k]);
                left -= k as u64;
            }
            self.written += gap;
        }
        self.written += n as u64;
    }
}

/// Where `--audio-out` goes: a WAV file, raw 16-bit little-endian stereo for any other
/// path (a named pipe for a live player such as `ffplay -f s16le -ar RATE -ch_layout stereo`),
/// or, for `tcp:HOST:PORT`, a TCP connection to a listener that plays it live: each chunk is
/// its sample rate and sample count (u32 little-endian) and then the samples. A listener that
/// falls behind loses chunks rather than slowing the board.
enum AudioOut {
    Wav(crate::wav::Wav),
    Raw(std::fs::File),
    Tcp(std::net::TcpStream),
}

impl AudioOut {
    fn open(path: &str) -> std::io::Result<Self> {
        if let Some(addr) = path.strip_prefix("tcp:") {
            let s = std::net::TcpStream::connect(addr)?;
            s.set_nodelay(true)?;
            s.set_nonblocking(true)?;
            return Ok(AudioOut::Tcp(s));
        }
        Ok(if path.ends_with(".wav") {
            AudioOut::Wav(crate::wav::Wav::create(path)?)
        } else {
            AudioOut::Raw(std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(path)?)
        })
    }

    fn push(&mut self, rate: u32, samples: &[i16]) {
        match self {
            AudioOut::Wav(w) => w.push(rate, samples),
            AudioOut::Raw(f) => {
                let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                let _ = f.write_all(&bytes);
            }
            AudioOut::Tcp(s) if !samples.is_empty() => {
                let mut chunk = Vec::with_capacity(8 + samples.len() * 2);
                chunk.extend_from_slice(&rate.to_le_bytes());
                chunk.extend_from_slice(&(samples.len() as u32).to_le_bytes());
                chunk.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
                // a whole chunk or none: a partial write would leave the stream out of step
                let mut sent = 0;
                while sent < chunk.len() {
                    match s.write(&chunk[sent..]) {
                        Ok(0) => break,
                        Ok(n) => sent += n,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && sent > 0 => std::thread::yield_now(),
                        Err(_) => break,
                    }
                }
            }
            AudioOut::Tcp(_) => {}
        }
    }
}

/// Save what the display shows as a PNG.
fn screenshot<B: SerialBoard>(m: &mut B, tag: &str, path: &str) {
    let mut rgba = Vec::new();
    match m.screen().and_then(|s| s.render(&mut rgba)) {
        Some((w, h)) => match std::fs::write(path, bcm2711::png::encode_rgba(w, h, &rgba)) {
            Ok(()) => eprintln!("[{tag}] screenshot {w}x{h} -> {path}"),
            Err(e) => eprintln!("[{tag}] screenshot {path}: {e}"),
        },
        None => eprintln!("[{tag}] the display is off: no screenshot"),
    }
}

/// How long a snapshot waits for a guest that takes none of the input typed before it.
const PATIENCE: Duration = Duration::from_secs(2);

/// How often (guest time) `wait-pixel` composes the screen to look at its pixel.
const PIXEL_CHECK_NS: u64 = 20_000_000;

/// Write a snapshot; `typed` bytes of input have not reached the guest.
fn save<B: SerialBoard>(m: &B, tag: &str, path: &str, typed: usize) -> Result<(), String> {
    let file = m.save()?;
    // never half a snapshot under the name
    let part = format!("{path}.part");
    if let Err(e) = std::fs::write(&part, &file).and_then(|()| std::fs::rename(&part, path)) {
        let _ = std::fs::remove_file(&part);
        return Err(format!("{path}: {e}"));
    }
    eprintln!("\r[{tag}] snapshot at {:.3} s, {:.1} MiB -> {path}\r", m.now() as f64 / 1e9, file.len() as f64 / (1 << 20) as f64);
    if typed > 0 {
        eprintln!("\r[{tag}] the guest has not taken {typed} bytes typed before it: they are not in the snapshot\r");
    }
    Ok(())
}

/// The moment a guest at virtual time `now` would have started for its clock to be the wall's.
fn anchored(now: u64) -> Instant {
    let t = Instant::now();
    t.checked_sub(Duration::from_nanos(now)).unwrap_or(t)
}

/// Options every serial board accepts; `extra` lists board-specific valued options. A board
/// that lists `--smp` there checks its core count itself; the others run one core.
pub(crate) fn validate_options(args: &[String], extra: &[&str]) -> Result<(), String> {
    const COMMON: [&str; 14] = [
        "--board", "--kernel", "--initrd", "--append", "--script", "--timeout", "--max-insns",
        "--ram-mb", "--smp", "--gdb", "--events", "--lockstep", "--lockstep-record", "--lockstep-replay",
    ];
    let mut index = 1;
    while index < args.len() {
        let a = args[index].as_str();
        // flags; a board's own (--can-log, --lockstep-live) only where it offers them
        if a.starts_with("--board=") || matches!(a, "--no-jit" | "--no-display" | "--sd-persist" | "--gdb-wait" | "--fast-time" | "--no-catch-up") || matches!(a, "--can-log" | "--lockstep-live") && extra.contains(&a) {
            index += 1;
            continue;
        }
        if !COMMON.contains(&a) && !extra.contains(&a) {
            return Err(format!(
                "unsupported option '{a}'; this machine provides direct boot and serial only"
            ));
        }
        if args.get(index + 1).is_none_or(|v| v.starts_with("--")) {
            return Err(format!("{a} requires a value"));
        }
        index += 2;
    }
    if !extra.contains(&"--smp") && arg(args, "--smp").is_some_and(|s| s != "1") {
        return Err("only --smp 1 is implemented for this board".into());
    }
    Ok(())
}

pub(crate) struct RunConfig {
    pub tag: &'static str,
    pub script: VecDeque<String>,
    pub timeout: Option<Duration>,
    pub max_insns: u64,
    /// Screenshot at the end of the run (`--screenshot`).
    pub screenshot: Option<String>,
    /// VNC server for the display (`--vnc :N` or `--vnc stdio`).
    pub vnc: Option<String>,
    /// What the board plays (`--audio-out FILE.wav`, or raw PCM to any other path).
    pub audio_out: Option<String>,
    /// What the board plays on HDMI, for boards where that is a separate output.
    pub hdmi_audio_out: Option<String>,
    /// The gdb stub's port (`--gdb PORT`), and whether to wait for a debugger before starting.
    pub gdb: Option<u16>,
    pub gdb_wait: bool,
    /// Continue from this snapshot (`--restore`).
    pub restore: Option<String>,
    /// Where Ctrl-A s writes one (`--snapshot`, else BOARD.snap).
    pub snapshot: String,
    /// `--fast-time` (or `SBC_IDLE=fast-time`): an idle wait does not sleep off the guest's lead
    /// over the wall clock (`crate::pacing`).
    pub fast_time: bool,
    /// `--no-catch-up` (or `SBC_IDLE=no-catch-up`): idle time passes one for one with the wall
    /// clock and lost time is never raced back (`crate::pacing`).
    pub no_catch_up: bool,
    /// `--can-log`: print the CAN buses' traffic (boards with CAN)
    pub can_log: bool,
    /// `--cosim HOST:PORT`, `--can-record FILE`, `--can-replay FILE` (`crate::cosim`)
    pub cosim: Option<String>,
    pub can_record: Option<String>,
    pub can_replay: Option<String>,
    /// The console and script as NDJSON on the guest's clock (`--events`, see events.rs).
    pub events: Option<String>,
    /// `--lockstep ADDR`, `--lockstep-record FILE`, `--lockstep-replay FILE`: a node of a
    /// lock-step kernel (`crate::lockstep`)
    pub lockstep: lockstep::Options,
}

impl RunConfig {
    pub(crate) fn from_args(tag: &'static str, args: &[String]) -> Result<Self, String> {
        let max_insns = arg(args, "--max-insns")
            .unwrap_or("18446744073709551615")
            .parse::<u64>()
            .map_err(|_| "invalid --max-insns")?;
        let timeout = arg(args, "--timeout")
            .map(|v| v.parse::<f64>().map_err(|_| "invalid --timeout"))
            .transpose()?
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|_| "invalid --timeout")?;
        let script = crate::script::load(arg(args, "--script")).map_err(|e| e.to_string())?;
        for line in &script {
            if !matches!(line.split_whitespace().next(), Some("wait-serial" | "serial" | "quit" | "reset" | "screenshot" | "timing" | "type" | "sleep" | "pointer" | "save" | "wait-pixel" | "wait-idle" | "hdmi" | "gpio" | "can" | "wait-can" | "button" | "wait-gpio")) {
                return Err(format!("unsupported script command: {line}"));
            }
        }
        let (screenshot, vnc) = (arg(args, "--screenshot").map(str::to_owned), arg(args, "--vnc").map(str::to_owned));
        let audio_out = arg(args, "--audio-out").map(str::to_owned);
        let hdmi_audio_out = arg(args, "--hdmi-audio-out").map(str::to_owned);
        let gdb = arg(args, "--gdb").map(|p| p.trim_start_matches("tcp::").parse::<u16>()).transpose().map_err(|_| "--gdb needs a port number")?;
        let gdb_wait = args.iter().any(|a| a == "--gdb-wait");
        if gdb_wait && gdb.is_none() {
            return Err("--gdb-wait needs --gdb PORT".into());
        }
        let restore = arg(args, "--restore").map(str::to_owned);
        let snapshot = arg(args, "--snapshot").map_or_else(|| format!("{tag}.snap"), str::to_owned);
        let fast_time = crate::pacing::fast_time(args);
        let no_catch_up = crate::pacing::no_catch_up(args);
        let can_log = args.iter().any(|a| a == "--can-log");
        let events = arg(args, "--events").map(str::to_owned);
        let lockstep = lockstep::Options { connect: arg(args, "--lockstep").map(str::to_owned), record: arg(args, "--lockstep-record").map(str::to_owned), replay: arg(args, "--lockstep-replay").map(str::to_owned), live: args.iter().any(|a| a == "--lockstep-live") };
        if arg(args, "--net") == Some("lockstep") && !lockstep.active() {
            return Err("--net lockstep gives the Ethernet port to a lock-step kernel: give --lockstep ADDR (or --lockstep-replay FILE) too".into());
        }
        if lockstep.active() || lockstep.record.is_some() {
            lockstep::refused(args)?;
            if script.iter().any(|l| l.starts_with("wait-idle")) {
                return Err("wait-idle cannot be used with lock-step: it waits on wall time".into());
            }
        }
        Ok(Self { lockstep, tag, script, timeout, max_insns, screenshot, vnc, audio_out, hdmi_audio_out, gdb, gdb_wait, restore, snapshot, fast_time, no_catch_up, can_log, events, cosim: arg(args, "--cosim").map(str::to_owned), can_record: arg(args, "--can-record").map(str::to_owned), can_replay: arg(args, "--can-replay").map(str::to_owned) })
    }
}

/// RAM size from `--ram-mb`, with a board default.
pub(crate) fn ram_bytes(args: &[String], default_mb: usize) -> Result<usize, String> {
    match arg(args, "--ram-mb") {
        Some(v) => v.parse::<usize>().map_err(|_| "invalid --ram-mb")?,
        None => default_mb,
    }
    .checked_mul(1 << 20)
    .ok_or_else(|| "RAM size overflow".into())
}

/// The machine for a reset, the guest's or the script's: a new one, armed with what the old one
/// had, the debugger's breakpoints and the taps of `--audio-out` and `--hdmi-audio-out`. A board
/// keeps no samples until it is asked to, so without them the files would stop at the reset.
fn remake<B: SerialBoard>(
    make_machine: &impl Fn() -> Result<B, String>,
    gdb: Option<&Gdb>,
    audio: bool,
    hdmi_audio: bool,
) -> Result<B, String> {
    let mut m = make_machine()?;
    if let Some(g) = gdb {
        g.rearm(&mut m);
    }
    if audio {
        m.capture_audio();
    }
    if hdmi_audio {
        m.capture_hdmi_audio();
    }
    Ok(m)
}

/// Run a freshly made machine on the host terminal until the script completes, the
/// guest powers off, the user quits (Ctrl-A x) or a limit is reached.
pub(crate) fn run<B: SerialBoard>(
    config: RunConfig,
    make_machine: impl Fn() -> Result<B, String>,
) -> Result<(), String> {
    run_with_io(config, make_machine, |_| Ok(()))
}

pub(crate) fn run_with_io<B: SerialBoard>(
    mut config: RunConfig,
    make_machine: impl Fn() -> Result<B, String>,
    mut poll_io: impl FnMut(&mut B) -> Result<(), String>,
) -> Result<(), String> {
    let tag = config.tag;
    let mut m = make_machine()?;
    let vnc_stdio = config.vnc.as_deref() == Some("stdio");
    let mut vnc = match config.vnc.as_deref() {
        Some("stdio") => Some(Vnc::stdio().map_err(|e| format!("--vnc stdio: {e}"))?),
        Some(spec) => Some(Vnc::listen(spec).map_err(|e| format!("--vnc {spec}: {e}"))?),
        None => None,
    };
    let mut audio = match config.audio_out.as_deref() {
        Some(path) if m.capture_audio() => Some(AudioOut::open(path).map_err(|e| format!("--audio-out {path}: {e}"))?),
        Some(_) => return Err("--audio-out: this board has no modelled audio output".into()),
        None => None,
    };
    let mut hdmi_audio = match config.hdmi_audio_out.as_deref() {
        Some(path) if m.capture_hdmi_audio() => Some(AudioOut::open(path).map_err(|e| format!("--hdmi-audio-out {path}: {e}"))?),
        Some(_) => return Err("--hdmi-audio-out: this board has no separate HDMI audio output".into()),
        None => None,
    };
    let mut events = config.events.as_deref().map(Events::create).transpose()?;
    let mut audio_clock = AudioClock::default();
    let mut gdb = match config.gdb {
        Some(port) => Some(Gdb::listen(port).map_err(|e| format!("--gdb {port}: {e}"))?),
        None => None,
    };
    // lock-step: the console takes no keyboard (a keystroke lands at a wall-clock moment and the
    // run would not repeat); scripted input and the kernel's `serial` on `console` stay
    let lockstep_mode = config.lockstep.active();
    if lockstep_mode {
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() {
            return Err("lock-step: standard input is a terminal; typed input would make the run unrepeatable: run with < /dev/null (console input comes from --script or the kernel's serial events on port console)".into());
        }
    }
    let _terminal = (!vnc_stdio && !lockstep_mode).then(crate::terminal::RawTty::enable);
    let (tx, rx) = mpsc::channel();
    if !vnc_stdio && !lockstep_mode {
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut b = [0];
            while let Ok(1) = stdin.read(&mut b) {
                if tx.send(b[0]).is_err() {
                    break;
                }
            }
        });
    }
    let script = &mut config.script;
    let mut idle_input = Vec::new();
    let mut pending = VecDeque::new();
    let mut output: Box<dyn Write> = if vnc_stdio {
        Box::new(std::io::stderr())
    } else {
        Box::new(std::io::stdout())
    };
    let mut serial = String::new();
    // the CAN buses' traffic, for wait-can (and --can-log)
    let mut can_log = String::new();
    let print_can = config.can_log;
    // the watched GPIO lines' changes, for wait-gpio
    let mut gpio_log = String::new();
    // how much of `serial` the current wait-serial has searched without a match (searching
    // all of it again on every pass made long boots quadratic)
    let mut searched = 0usize;
    if let Some(path) = config.restore.as_deref() {
        let file = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        m.restore(&file).map_err(|e| format!("--restore {path}: {e}"))?;
        eprintln!("[{tag}] restored {path}: {:.3} s, {} instructions", m.now() as f64 / 1e9, m.instret());
    }
    let mut start = Instant::now();
    let mut anchor = anchored(m.now());
    let mut escape = false;
    // Ctrl-A s: a snapshot, once the guest has taken what was typed before it
    let mut save_asked = false;
    // how much typed input waits, and since when it has not become less: a guest that takes none
    // (it crashed, say) does not hold up a snapshot for ever
    let mut waiting = (0, Instant::now());
    // `sleep SECS`: the script waits until this virtual time (ns)
    let mut sleep_until: Option<u64> = None;
    // what the guest asked for while a debugger stepped it
    let mut owed: Option<Stop> = None;
    // the last wall time the guest ran a full slice without going idle (`wait-idle`)
    let mut last_busy = Instant::now();
    // `wait-pixel`: the guest time (ns) of its next look at the screen
    let mut next_pixel_check = 0u64;
    if let Some(g) = gdb.as_mut().filter(|_| config.gdb_wait) {
        g.wait_for_client();
        let core = m.stopped_core();
        match g.halted(&mut m, core, 5, false) {
            gdb::Resume::Kill => return Ok(()),
            gdb::Resume::Stopped(stop) => owed = Some(stop),
            _ => {}
        }
        start = Instant::now();
        anchor = anchored(m.now());
    }
    // lock-step with a co-simulator (or a recording of one): it owns the clock
    let mut cosim = if config.cosim.is_some() || config.can_replay.is_some() {
        if m.can_buses().is_empty() { return Err("--cosim/--can-replay: this board has no CAN buses".into()) }
        Some(crate::cosim::Cosim::start(config.cosim.as_deref(), config.can_record.as_deref(), config.can_replay.as_deref(), tag, m.can_buses(), m.imu_bus(), m.now())?)
    } else if config.can_record.is_some() {
        return Err("--can-record records a lock-step session: give --cosim HOST:PORT too".into());
    } else {
        None
    };
    // a node of a lock-step kernel (or a recording of one): the kernel owns the clock
    let mut lockstep = if lockstep_mode || config.lockstep.record.is_some() {
        Some(Lockstep::start(&config.lockstep, &m.lockstep_ports(), &m.lockstep_signals_in(), &m.lockstep_signals_out(), m.now())?)
    } else {
        None
    };
    let result = 'run: loop {
        if let Err(error) = poll_io(&mut m) {
            break Err(error);
        }
        if let Some(c) = cosim.as_mut() {
            if let Err(e) = c.advance(m.now()) { break Err(e); }
            // an IMU sample reaches the chip when the guest's clock reaches its time
            if c.imu.as_ref().is_some_and(|s| s.t <= m.now()) {
                let s = c.imu.take().unwrap();
                m.imu_sample(s.t, s.gyro, s.accel, s.temp);
            }
            for (bus, f) in c.due(m.now()) {
                match m.can_send(&bus, &f) {
                    Ok(true) => c.delivered += 1,
                    Ok(false) => c.dropped += 1,
                    Err(e) => break 'run Err(format!("cosim: {e}")),
                }
            }
            m.set_horizon(c.horizon());
        }
        let mut input = std::mem::take(&mut idle_input);
        while let Ok(b) = rx.try_recv() {
            input.push(b);
        }
        for b in input {
            if escape {
                escape = false;
                if b == b'x' {
                    break 'run Ok(());
                }
                if b == b's' {
                    save_asked = true;
                    continue;
                }
                // Ctrl-A Ctrl-A sends one Ctrl-A; Ctrl-A and another key sends both
                if b != 1 {
                    pending.push_back(1);
                }
            } else if b == 1 {
                escape = true;
                continue;
            }
            pending.push_back(b);
        }
        if sleep_until.is_some_and(|t| m.now() >= t) {
            sleep_until = None;
        }
        if let Some(line) = script.front().cloned().filter(|_| sleep_until.is_none()) {
            let (cmd, rest) = line.split_once(' ').unwrap_or((&line, ""));
            let mut consumed = 0;
            let done = match cmd {
                "wait-serial" => {
                    let mut from = searched.saturating_sub(rest.len());
                    while !serial.is_char_boundary(from) {
                        from -= 1;
                    }
                    match serial[from..].find(rest) {
                        // Keep output after the match: the next wait may already be in it.
                        Some(position) => {
                            consumed = from + position + rest.len();
                            true
                        }
                        None => {
                            searched = serial.len();
                            false
                        }
                    }
                }
                "serial" => {
                    // \x03 is Ctrl-C (SIGINT through the guest's tty)
                    pending.extend(
                        crate::script::unescape(rest).replace("\\x03", "\x03").bytes(),
                    );
                    true
                }
                "reset" => {
                    if let Some(e) = events.as_mut() {
                        e.reset(m.now()).map_err(|e| format!("--events: {e}"))?;
                    }
                    if let Some(ls) = lockstep.as_mut() {
                        ls.reset(m.now(), "script");
                    }
                    m = remake(&make_machine, gdb.as_ref(), audio.is_some(), hdmi_audio.is_some())?;
                    owed = None; // it was the old machine's
                    if std::mem::take(&mut save_asked) {
                        eprintln!("\r[{tag}] no snapshot: the machine was reset\r");
                    }
                    anchor = Instant::now();
                    serial.clear();
                    searched = 0;
                    pending.clear();
                    true
                }
                // once the guest has what was typed: the rest of it is not the machine's
                "save" if !pending.is_empty() && waiting.1.elapsed() < PATIENCE => false,
                "save" => {
                    if let Err(e) = save(&m, tag, rest, pending.len()) {
                        break Err(e);
                    }
                    true
                }
                "timing" => {
                    match m.timing(rest.trim()) {
                        Ok(Some(r)) => for l in r.lines() { eprintln!("\r[{tag}] timing: {l}\r"); },
                        Ok(None) => eprintln!("\r[{tag}] timing {}\r", rest.trim()),
                        Err(e) => break Err(e),
                    }
                    true
                }
                "screenshot" => {
                    screenshot(&mut m, tag, rest);
                    true
                }
                // wait-idle SECS: the guest has been idle (every core waiting) for SECS of wall time
                "wait-idle" => last_busy.elapsed().as_secs_f64() >= rest.trim().parse().unwrap_or(5.0),
                // wait-pixel X Y RRGGBB: the screen shows that colour at (X, Y), each channel
                // within 8 (a 16-bit console framebuffer rounds colours)
                "wait-pixel" => {
                    let a: Vec<&str> = rest.split_whitespace().collect();
                    let (x, y, rgb) = match (a.first().and_then(|v| v.parse::<u32>().ok()), a.get(1).and_then(|v| v.parse::<u32>().ok()), a.get(2).and_then(|v| u32::from_str_radix(v, 16).ok())) {
                        (Some(x), Some(y), Some(c)) => (x, y, c),
                        _ => return Err(format!("script: {line} (wait-pixel X Y RRGGBB)")),
                    };
                    // the whole picture is composed for one pixel: look every 20 ms of guest
                    // time, not after every slice (that was a third of a single-threaded Pi 3's
                    // host time while it booted to the desktop at 1920x1080)
                    if m.now() < next_pixel_check {
                        false
                    } else {
                        next_pixel_check = m.now().saturating_add(PIXEL_CHECK_NS);
                        let mut rgba = Vec::new();
                        match m.screen().and_then(|s| s.render(&mut rgba)) {
                            Some((w, h)) if x < w && y < h => {
                                let o = ((y * w + x) * 4) as usize;
                                (0..3).all(|k| (rgba[o + k] as i32 - ((rgb >> (16 - 8 * k)) & 0xff) as i32).abs() <= 8)
                            }
                            _ => false,
                        }
                    }
                }
                // hdmi connect|disconnect: plug the monitor in or out
                "hdmi" => {
                    let on = match rest.trim() { "connect" => true, "disconnect" => false, _ => return Err(format!("script: {line} (hdmi connect|disconnect)")) };
                    if !m.set_hdmi_connected(on) { eprintln!("[{tag}] script: this board has no HDMI hot-plug; '{line}' ignored"); }
                    true
                }
                // can BUS FRAME: a frame from another node (cansend syntax: 123#DEADBEEF)
                "can" => {
                    let (Some(bus), Some(frame)) = (rest.split_whitespace().next(), rest.split_whitespace().nth(1)) else { return Err(format!("script: {line} (can BUS FRAME)")) };
                    let f = CanFrame::parse(frame).ok_or_else(|| format!("script: {line}: not a frame (cansend syntax: 123#DEADBEEF)"))?;
                    if !m.can_send(bus, &f).map_err(|e| format!("script: {line}: {e}"))? {
                        eprintln!("\r[{tag}] {bus}: the controller did not take {f} (not up, or its FIFO is full)\r");
                    }
                    true
                }
                // wait-can TEXT: until a line of the CAN log has TEXT ("can_left_leg  123   [2]  01 02")
                "wait-can" => match can_log.find(rest) {
                    Some(position) => {
                        can_log.drain(..position + rest.len());
                        true
                    }
                    None => false,
                },
                // gpio PIN 0|1|float: drive a pin from outside the board
                "gpio" => {
                    let usage = || format!("script: {line} (gpio PIN 0|1|float)");
                    let mut words = rest.split_whitespace();
                    let (Some(pin), Some(level), None) = (words.next(), words.next(), words.next()) else { return Err(usage()) };
                    let level = match level { "0" | "low" => Some(false), "1" | "high" => Some(true), "float" => None, _ => return Err(usage()) };
                    m.set_gpio(pin, level).map_err(|e| format!("script: {line}: {e}"))?;
                    true
                }
                // button press|release: the board's button (the Asimov 1 head's HAT: GPIO4 low while pressed)
                "button" => {
                    let down = match rest.trim() { "press" | "down" => true, "release" | "up" => false, _ => return Err(format!("script: {line} (button press|release)")) };
                    m.press_button(down).map_err(|e| format!("script: {line}: {e}"))?;
                    true
                }
                // wait-gpio TEXT: until a watched line's change has TEXT ("GPIO17 (led) -> 1")
                "wait-gpio" => match gpio_log.find(rest) {
                    Some(position) => {
                        gpio_log.drain(..position + rest.len());
                        true
                    }
                    None => false,
                },
                "sleep" => {
                    let seconds: f64 = rest.trim().parse().map_err(|_| format!("script: {line}"))?;
                    sleep_until = Some(m.now().saturating_add((seconds * 1e9) as u64));
                    true
                }
                // the pointer (a touch on touchscreen boards): "pointer BUTTONS X Y", X and Y
                // in pixels of the picture shown, passed on as absolute 0..32767 like a viewer's
                "pointer" => {
                    let v: Vec<u32> = rest.split_whitespace().filter_map(|w| w.parse().ok()).collect();
                    match (m.screen(), v.as_slice()) {
                        (Some(screen), [b, x, y]) => {
                            let (w, h) = screen.display_size();
                            let scale = |v: u32, n: u32| (v.min(n.saturating_sub(1)) * 32767 / n.saturating_sub(1).max(1)) as u16;
                            screen.pointer(*b as u8, scale(*x, w), scale(*y, h), 0)
                        }
                        _ => return Err(format!("script: {line}")),
                    }
                    true
                }
                // keystrokes on the board's USB keyboard (\n is Enter)
                "type" => {
                    match m.screen() {
                        Some(screen) => {
                            for b in rest.replace("\\n", "\r").bytes() {
                                screen.type_byte(b);
                            }
                        }
                        None => eprintln!("[{tag}] script: this board has no keyboard; 'type' ignored"),
                    }
                    true
                }
                "quit" => break Ok(()),
                _ => unreachable!(),
            };
            if done {
                next_pixel_check = 0;
                // guest time and host time since the run started, as the Pi 4's runner prints them
                eprintln!("[{tag} script] t={:.1}s wall={:.1}s {line}", m.now() as f64 / 1e9, start.elapsed().as_secs_f64());
                if let Some(e) = events.as_mut() {
                    e.script(m.now(), &line).map_err(|e| format!("--events: {e}"))?;
                }
                if let Some(ls) = lockstep.as_mut() {
                    ls.script(m.now(), &line);
                }
                script.pop_front();
                searched = 0;
                if cmd == "wait-serial" {
                    serial.drain(..consumed);
                }
            }
        }
        while let Some(&b) = pending.front() {
            if !m.host().serial_input(b) {
                break;
            }
            pending.pop_front();
        }
        if pending.len() != waiting.0 {
            waiting = (pending.len(), Instant::now());
        }
        if save_asked && (pending.is_empty() || waiting.1.elapsed() >= PATIENCE) {
            save_asked = false;
            if let Err(e) = save(&m, tag, &config.snapshot, pending.len()) {
                eprintln!("\r[{tag}] no snapshot: {e}\r");
            }
        }
        // --timeout and --max-insns end a run normally, unless a --script is still running
        if config.timeout.is_some_and(|t| start.elapsed() >= t) {
            break match script.front() {
                None => {
                    eprintln!("\r\n[{tag}] --timeout reached\r");
                    Ok(())
                }
                Some(step) => Err(format!("host timeout before the script completed (at: {step})")),
            };
        }
        if m.instret() >= config.max_insns {
            break if script.is_empty() {
                Ok(())
            } else {
                Err("instruction limit before script completed".into())
            };
        }
        if let (Some(v), Some(screen)) = (vnc.as_mut(), m.screen()) {
            v.poll(screen);
            if v.stdio_disconnected() {
                break if script.is_empty() {
                    Ok(())
                } else {
                    Err("VNC client disconnected before the script completed".into())
                };
            }
        }
        if let Some(g) = gdb.as_mut() {
            let p = g.poll(&mut m);
            if !matches!(p, gdb::Poll::Running) {
                let halted = Instant::now();
                let core = m.stopped_core();
                match g.halted(&mut m, core, 2, matches!(p, gdb::Poll::Interrupt)) {
                    gdb::Resume::Kill => break Ok(()),
                    gdb::Resume::Stopped(stop) => owed = Some(stop),
                    _ => {}
                }
                // halted time is neither guest idle time nor part of --timeout
                start += halted.elapsed();
                anchor += halted.elapsed();
            }
        }
        if let Some(ls) = lockstep.as_mut() {
            // at the step's end: answer it and take the next. The guest needs to run at once if
            // typed input waits or the script has a step to take; else at its next deadline
            // (or the script's sleep's end)
            let busy = !pending.is_empty() || script.front().is_some_and(|l| !l.starts_with("wait-") && sleep_until.is_none());
            let wake = if busy { Some(m.now()) } else { [m.next_wake(), sleep_until].into_iter().flatten().min() };
            let mut next = ls.exchange(m.now(), wake);
            // the kernel's snapshot: the machine as it stands at the step's end, then the next message
            while let Ok(lockstep::Next::Snapshot(path)) = &next {
                // what the run loop holds is not in the machine's file: the script's place, input
                // the guest has not taken yet
                let saved = if !script.is_empty() {
                    Err(format!("the script has {} steps to go (they are not in a snapshot)", script.len()))
                } else if !pending.is_empty() {
                    Err(format!("the guest has not taken {} bytes of console input", pending.len()))
                } else {
                    save(&m, tag, path, 0)
                };
                if let Err(e) = &saved {
                    eprintln!("\r[{tag}] no snapshot: {e}\r");
                }
                next = ls.snapshot_saved(saved.as_ref().map(|()| path.as_str()).map_err(Clone::clone)).and_then(|()| ls.exchange(m.now(), wake));
            }
            match next {
                Ok(lockstep::Next::Snapshot(_)) => unreachable!("taken above"),
                Ok(lockstep::Next::Run) => {}
                Ok(lockstep::Next::Stop(reason)) => {
                    if let Some(step) = script.front() {
                        eprintln!("\r[{tag}] the lock-step kernel stopped the run ({reason}) before the script completed (at: {step})\r");
                    }
                    break Ok(());
                }
                Err(e) => break Err(e),
            }
            for (t, input) in ls.due(m.now()) {
                match input {
                    lockstep::Input::Frame { port, frame } => match m.can_send(&port, &frame) {
                        Ok(true) => ls.delivered += 1,
                        Ok(false) => ls.dropped += 1,
                        Err(e) => break 'run Err(format!("lockstep: {e}")),
                    },
                    lockstep::Input::Eth { port, data } => match m.eth_send(&port, &data) {
                        Ok(true) => ls.delivered += 1,
                        Ok(false) => ls.dropped += 1,
                        Err(e) => break 'run Err(format!("lockstep: {e}")),
                    },
                    lockstep::Input::Serial { port, data, .. } if port == lockstep::CONSOLE => {
                        pending.extend(data);
                        ls.delivered += 1;
                    }
                    lockstep::Input::Serial { port, data, t_end } => match m.serial_send(&port, t, t_end, &data) {
                        Ok(true) => ls.delivered += 1,
                        Ok(false) => ls.dropped += 1,
                        Err(e) => break 'run Err(format!("lockstep: {e}")),
                    },
                    lockstep::Input::Signal { name, value } => match m.signal_in(t, &name, &value) {
                        Ok(()) => ls.delivered += 1,
                        Err(e) => break 'run Err(format!("lockstep: {e}")),
                    },
                }
            }
            // console input from the kernel goes in now, as typed input would
            while let Some(&b) = pending.front() {
                if !m.host().serial_input(b) {
                    break;
                }
                pending.pop_front();
            }
            m.set_horizon(ls.horizon());
        }
        let budget = (config.max_insns.saturating_sub(m.instret())).min(1_000_000);
        let mut stop = match owed.take() {
            Some(stop) => stop,
            None => m.host().run(budget),
        };
        if let Some(a) = audio.as_mut() {
            let (rate, samples) = m.take_audio();
            // lock-step: the gaps between sounds are filled with silence, so that the file's
            // position is the run's virtual time (from 0) and a sound lines up with what caused it.
            // The kernel's time, not the machine's: after a reset the machine's starts again at 0
            if lockstep_mode {
                let now = lockstep.as_ref().map_or(m.now(), |ls| ls.kernel(m.now()));
                audio_clock.pad(a, rate, now, samples.len());
            }
            a.push(rate, &samples);
        }
        if let Some(a) = hdmi_audio.as_mut() {
            let (rate, samples) = m.take_hdmi_audio();
            a.push(rate, &samples);
        }
        for (bus, t, f) in m.take_can_frames() {
            if let Some(c) = cosim.as_mut() { c.sent(bus, t, &f); }
            if let Some(ls) = lockstep.as_mut() { ls.frame(bus, t, &f); }
            let line = format!("{bus}  {f}");
            if print_can { eprintln!("\r[{tag} can] {line}\r"); }
            if can_log.len() > 1 << 20 { can_log.drain(..can_log.len() / 2); }
            can_log.push_str(&line);
            can_log.push('\n');
        }
        for (port, t, f) in m.take_eth_frames() {
            if let Some(ls) = lockstep.as_mut() { ls.eth_frame(port, t, &f); }
        }
        for (port, t, bytes) in m.take_serial_sent() {
            if let Some(ls) = lockstep.as_mut() { ls.serial(port, t, &bytes); }
        }
        for ev in m.take_gpio_events() {
            let line = ev.to_string();
            eprintln!("\r[{tag}] gpio {line} at t={:.6}s\r", ev.t as f64 / 1e9);
            if gpio_log.len() > 1 << 20 { gpio_log.drain(..gpio_log.len() / 2); }
            gpio_log.push_str(&line);
            gpio_log.push('\n');
            if let Some(e) = events.as_mut() {
                e.gpio(&ev).map_err(|e| format!("--events: {e}"))?;
            }
            // the lines the board declared as signals out (the head's LED and buzzer)
            if let Some(ls) = lockstep.as_mut() {
                let (name, value) = ev.signal();
                if m.lockstep_signals_out().iter().any(|s| s.name == name) { ls.signal(ev.t, &name, value); }
            }
        }
        let bytes = m.host().take_serial_output();
        if !bytes.is_empty() {
            output.write_all(&bytes).map_err(|e| e.to_string())?;
            output.flush().map_err(|e| e.to_string())?;
            crate::script::append_serial(&mut serial, &bytes);
            if let Some(e) = events.as_mut() {
                e.serial(m.now(), &bytes).map_err(|e| format!("--events: {e}"))?;
            }
            if let Some(ls) = lockstep.as_mut() {
                ls.console(m.now(), &bytes);
            }
        }
        // a debugger looks at its own stops and at those that would end the run
        if let Some(g) = gdb.as_mut().filter(|g| g.connected()) {
            if let Some((core, sig)) = g.stop_signal(&stop, m.stopped_core()) {
                let halted = Instant::now();
                let resume = g.halted(&mut m, core, sig, true);
                start += halted.elapsed();
                anchor += halted.elapsed();
                stop = match resume {
                    gdb::Resume::Kill => break Ok(()),
                    gdb::Resume::Stopped(stop) => stop,
                    _ => Stop::Budget,
                };
            }
        }
        if let Stop::Breakpoint(_) | Stop::Watchpoint(..) = stop {
            // the debugger went away while the guest ran
            stop = Stop::Budget;
        }
        match stop {
            Stop::Budget => last_busy = Instant::now(),
            // lock-step: no wall clock; idle time runs to the next exchange or frame at once
            Stop::Idle(deadline) if cosim.is_some() || lockstep.is_some() => {
                while let Ok(b) = rx.try_recv() {
                    idle_input.push(b);
                }
                let h = cosim.as_ref().map_or(deadline, |c| c.horizon()).min(lockstep.as_ref().map_or(deadline, |l| l.horizon()));
                let now = m.now();
                m.host().idle_until(deadline.min(h).max(now));
            }
            Stop::Idle(deadline) if idle_skip() => {
                // SBC_IDLE=skip: an idle guest's time jumps to its next deadline (a batch job
                // that waits on timers, like CUDA's synchronization, need not wait them out)
                while let Ok(b) = rx.try_recv() {
                    idle_input.push(b);
                }
                m.host().idle_until(deadline);
            }
            Stop::Idle(deadline) => {
                // --fast-time: a lead the guest built up while it computed counts as passed
                if config.fast_time {
                    anchor = crate::pacing::without_lead(anchor, Instant::now(), m.now());
                }
                if config.no_catch_up {
                    anchor = crate::pacing::without_lag(anchor, Instant::now(), m.now());
                }
                // Virtual time never runs ahead of the wall clock while idle: sleep until the
                // deadline's wall time. (Not only while the guest is ahead: after each turn its
                // time is the wall clock a moment ago, and the loop would spin.)
                let wall = anchor.elapsed().as_nanos() as u64;
                if wall < deadline {
                    let wait = Duration::from_nanos(deadline.saturating_sub(wall).min(20_000_000).max(1));
                    match rx.recv_timeout(wait) {
                        Ok(b) => idle_input.push(b),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        // standard input ended: there is nothing to wait on but time
                        Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(wait),
                    }
                }
                let target = deadline.min((anchor.elapsed().as_nanos() as u64).max(m.now()));
                m.host().idle_until(target);
            }
            Stop::Reset if cosim.is_some() => break Err("the guest reset: a lock-step co-simulation cannot follow a new machine's clock".into()),
            Stop::Reset => {
                // lock-step: the kernel's clock goes on; the new machine's 0 is here
                if let Some(ls) = lockstep.as_mut() {
                    ls.reset(m.now(), "guest");
                }
                if std::mem::take(&mut save_asked) {
                    eprintln!("\r[{tag}] no snapshot: the guest has reset\r");
                }
                if let Some(e) = events.as_mut() {
                    if let Err(e) = e.reset(m.now()) {
                        break Err(format!("--events: {e}"));
                    }
                }
                m = match remake(&make_machine, gdb.as_ref(), audio.is_some(), hdmi_audio.is_some()) {
                    Ok(m) => m,
                    Err(e) => break Err(e),
                };
                anchor = Instant::now();
                serial.clear();
                searched = 0;
                pending.clear();
            }
            Stop::PowerOff => {
                break if script.is_empty() {
                    Ok(())
                } else {
                    Err("guest powered off before script completed".into())
                }
            }
            other => break Err(format!("stopped: {other:x?}")),
        }
    };
    if let Some(c) = cosim.as_mut() {
        c.stop(m.now());
    }
    // the guest is done (or failed) but the kernel runs on: answer its steps until it stops
    let mut result = result;
    if let Some(ls) = lockstep.as_mut() {
        if result.is_ok() {
            if ls.stopped.is_none() {
                eprintln!("\r[{tag}] the guest is done; answering the lock-step kernel until it stops\r");
            }
            result = ls.finish_quiet();
        }
        ls.report(tag);
    }
    // asked for just before the end (Ctrl-A s, Ctrl-A x)
    if save_asked {
        if let Err(e) = save(&m, tag, &config.snapshot, pending.len()) {
            eprintln!("[{tag}] no snapshot: {e}");
        }
    }
    if let Some(e) = events.as_mut() {
        if let Err(e) = e.finish(m.now()) {
            eprintln!("[{tag}] --events: {e}");
        }
    }
    m.report(tag);
    if let Some(path) = config.screenshot.as_deref() {
        screenshot(&mut m, tag, path);
    }
    result
}

/// SBC_IDLE=skip: idle time passes at once instead of at the wall clock's pace.
fn idle_skip() -> bool {
    static SKIP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SKIP.get_or_init(|| std::env::var("SBC_IDLE").is_ok_and(|v| v == "skip"))
}

#[cfg(test)]
mod reset_tests {
    use super::{remake, HostMachine, SerialBoard, Stop};
    use crate::gdb::{Layout, Target};

    /// A board that only counts the audio taps it is asked for: remake runs no machine.
    #[derive(Default)]
    struct Taps {
        audio: u32,
        hdmi: u32,
    }
    impl Target for Taps {
        fn cores(&self) -> usize { 1 }
        fn layout(&self) -> Layout { unreachable!() }
        fn reg(&self, _: usize, _: usize) -> Option<Vec<u8>> { None }
        fn set_reg(&mut self, _: usize, _: usize, _: &[u8]) -> bool { false }
        fn read(&mut self, _: usize, _: u64, _: usize) -> Option<Vec<u8>> { None }
        fn write(&mut self, _: usize, _: u64, _: &[u8]) -> bool { false }
        fn breakpoint(&mut self, _: u64, _: bool) {}
        fn watchpoint(&mut self, _: u64, _: u64, _: u8, _: bool) {}
        fn step(&mut self, _: usize) -> Option<Stop> { None }
        fn describe(&self, _: usize) -> String { String::new() }
    }
    impl SerialBoard for Taps {
        fn host(&mut self) -> HostMachine<'_> { unreachable!("remake runs no machine") }
        fn now(&self) -> u64 { 0 }
        fn instret(&self) -> u64 { 0 }
        fn report(&self, _: &str) {}
        fn capture_audio(&mut self) -> bool {
            self.audio += 1;
            true
        }
        fn capture_hdmi_audio(&mut self) -> bool {
            self.hdmi += 1;
            true
        }
    }

    /// `remake`, the one way both resets (the guest's, a script's `reset`) get their new machine,
    /// asks it for the sound that --audio-out and --hdmi-audio-out record, and only that. (The run
    /// loop itself needs a real machine, so this checks `remake`, not the loop around it.)
    #[test]
    fn a_machine_made_for_a_reset_keeps_the_sound_the_run_records() {
        for (audio, hdmi) in [(false, false), (true, false), (false, true), (true, true)] {
            let m = remake(&|| Ok(Taps::default()), None, audio, hdmi).unwrap();
            assert_eq!((m.audio, m.hdmi), (audio as u32, hdmi as u32), "--audio-out {audio}, --hdmi-audio-out {hdmi}");
        }
        assert_eq!(remake(&|| Err::<Taps, _>("no image".into()), None, true, true).err().as_deref(), Some("no image"));
    }
}

#[cfg(test)]
mod audio_clock_tests {
    use super::{AudioClock, AudioOut};

    /// Samples (i16, interleaved) the raw file holds.
    fn len(path: &std::path::Path) -> u64 {
        std::fs::metadata(path).unwrap().len() / 2
    }

    #[test]
    fn silence_fills_a_pause_so_the_file_keeps_the_run_s_time() {
        let path = std::env::temp_dir().join(format!("sbc-emu-audio-clock-{}.raw", std::process::id()));
        let mut out = AudioOut::open(path.to_str().unwrap()).unwrap();
        let mut clock = AudioClock::default();
        let rate = 48_000;
        // a 10 ms sound ending at 10 ms: written as it is, nothing before it
        let sound = vec![1i16; 960];
        clock.pad(&mut out, rate, 10_000_000, sound.len());
        out.push(rate, &sound);
        // the next one ends at 1.010 s, after a pause of 990 ms: silence first, so it starts at 1 s
        clock.pad(&mut out, rate, 1_010_000_000, sound.len());
        out.push(rate, &sound);
        drop(out);
        assert_eq!(len(&path), 1_010 * 96, "1.010 s of stereo at 48 kHz");
        // and a short gap (under 20 ms) is not padded: a stream that runs on keeps its samples
        let mut out = AudioOut::open(path.to_str().unwrap()).unwrap();
        let mut clock = AudioClock::default();
        clock.pad(&mut out, rate, 10_000_000, sound.len());
        out.push(rate, &sound);
        clock.pad(&mut out, rate, 25_000_000, sound.len());
        out.push(rate, &sound);
        drop(out);
        assert_eq!(len(&path), 2 * 960);
        let _ = std::fs::remove_file(&path);
    }
}
