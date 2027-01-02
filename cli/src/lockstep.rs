//! `--lockstep tcp:HOST:PORT|unix:PATH`, `--lockstep-record FILE`, `--lockstep-replay FILE`: a
//! serial board as a node of a lock-step kernel, which owns the clock. The protocol is csim's
//! external-node protocol v1 with the co-simulation extensions (ports, `frame`, `signal`; see
//! docs/lockstep.md and agent-sim-protocol's COSIM_PLAN.md § "A2 contract").
//!
//! The node connects; the kernel speaks first. `hello` is answered with a `done` that declares
//! the board's ports and signals; then every `step {t: T, in}` runs the machine to exactly `T`
//! (idle time skipped, one thread), delivers each input when the guest's clock reaches its `t`,
//! and is answered with `done {t: T, wake, out}`; `stop` ends the run. Nothing here knows a
//! board: the run loop (`serial_board::run_with_io`) asks the board for its ports, signals and
//! next deadline, and hands this module what the guest did.
//!
//! Times on the wire are the kernel's: integer ns from the kernel's `t` in `hello`. The machine's
//! own clock is offset from that (`off`): a `--restore`d machine starts at the snapshot's time,
//! and a guest reset makes a new machine whose clock starts at 0 again; the kernel's time goes on.
use crate::json::{quote, Json};
use peripherals::mcp2518fd::CanFrame;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};

/// A port a board offers the kernel (`ports` in the hello's `done`): `kind` is `can`, `serial`
/// or `eth`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Port {
    pub name: String,
    pub kind: &'static str,
}

impl Port {
    pub(crate) fn new(name: &str, kind: &'static str) -> Self {
        Self { name: name.to_owned(), kind }
    }
}

/// The board's console as a serial port: guest output out, scheduled input in.
pub(crate) const CONSOLE: &str = "console";
/// Serial bytes this close after a port's last ones join their event (`Lockstep::serial`): five
/// byte times at 1 Mbit/s, under the turnaround between a request and its answer.
const SERIAL_GAP_NS: u64 = 50_000;

/// A signal a board takes in (or gives out): its name and the layout and units of its value.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Signal {
    pub name: &'static str,
    pub layout: &'static [&'static str],
    pub units: &'static [&'static str],
}

/// An inertial measurement unit's sample: angular rate (rad/s), specific force (m/s², +9.81 on
/// the up axis at rest), both in the chip's axes, and its die temperature.
pub(crate) const IMU: Signal = Signal {
    name: "imu",
    layout: &["gx", "gy", "gz", "ax", "ay", "az", "temp"],
    units: &["rad/s", "rad/s", "rad/s", "m/s2", "m/s2", "m/s2", "degC"],
};

/// The Asimov 1 head's button (`--board asimov-head`, GPIO4): 1 pressed, 0 released.
pub(crate) const BUTTON: Signal = Signal { name: "button", layout: &["pressed"], units: &["bool"] };
/// What the head's HAT shows the world: its LED (GPIO17), the buzzer's line (GPIO27) and the
/// buzzer's tone (Hz, 0 when it stops), as `signal` events when they change.
pub(crate) const HEAD_OUT: [Signal; 3] = [
    Signal { name: "led", layout: &["on"], units: &["bool"] },
    Signal { name: "buzzer", layout: &["level"], units: &["bool"] },
    Signal { name: "buzzer_hz", layout: &["hz"], units: &["Hz"] },
];

/// The Microduck's face board as the world moves it (`--board microduck` with `--lockstep`): its
/// LSM6DSV16X's orientation (w, x, y, z: chip -> world, z up), angular rate and specific force,
/// in the chip's own axes (the world applies the mount, as duck-sim's `--camera-feed` does).
pub(crate) const HEAD_IMU: Signal = Signal {
    name: "head_imu",
    layout: &["qw", "qx", "qy", "qz", "gx", "gy", "gz", "ax", "ay", "az"],
    units: &["1", "1", "1", "1", "rad/s", "rad/s", "rad/s", "m/s2", "m/s2", "m/s2"],
};
/// What the Microduck's VL53L8CX measures: 64 zones, row-major as the chip numbers them, in mm
/// (0: nothing within range).
pub(crate) const TOF: Signal = Signal {
    name: "tof",
    layout: &["z0", "z1", "z2", "z3", "z4", "z5", "z6", "z7", "z8", "z9", "z10", "z11", "z12", "z13", "z14", "z15", "z16", "z17", "z18", "z19", "z20", "z21", "z22", "z23", "z24", "z25", "z26", "z27", "z28", "z29", "z30", "z31", "z32", "z33", "z34", "z35", "z36", "z37", "z38", "z39", "z40", "z41", "z42", "z43", "z44", "z45", "z46", "z47", "z48", "z49", "z50", "z51", "z52", "z53", "z54", "z55", "z56", "z57", "z58", "z59", "z60", "z61", "z62", "z63"],
    units: &["mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm", "mm"],
};

/// Something another node sent, for the board when its clock reaches the input's time.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Input {
    Frame { port: String, frame: CanFrame },
    /// a whole Ethernet frame (destination, source, EtherType, payload; no preamble, no FCS)
    Eth { port: String, data: Vec<u8> },
    /// bytes on a serial wire: `t` (the input's time) is when the first was complete, `t_end`
    /// when the last was (a paced wire's line rate), machine time once `due` hands it out
    Serial { port: String, data: Vec<u8>, t_end: Option<u64> },
    Signal { name: String, value: Vec<f64> },
}

/// What the run loop gives `start`: where the kernel is, or the recording to replay.
#[derive(Clone, Debug, Default)]
pub(crate) struct Options {
    pub connect: Option<String>,
    pub record: Option<String>,
    pub replay: Option<String>,
    /// `--lockstep-live`: the board also talks to the host on the wall clock (boards that allow it:
    /// the Microduck's Wi-Fi forwards and camera feed), so it tells the kernel its run does not repeat
    pub live: bool,
}

impl Options {
    pub(crate) fn active(&self) -> bool {
        self.connect.is_some() || self.replay.is_some()
    }
}

enum Peer {
    Stream { reader: Box<dyn BufRead>, writer: Box<dyn Write> },
    /// the kernel's messages from a recording, and the `done`s the node answered then
    Replay { kernel: VecDeque<String>, dones: VecDeque<Json>, answered: u64 },
}

/// What came after a `done`.
#[derive(Debug, PartialEq)]
pub(crate) enum Next {
    /// a `step`: run on
    Run,
    /// `stop` (or the end of a recording): the run is over
    Stop(String),
    /// `snapshot`: save the machine to this file now (between steps, at the step's end), then
    /// answer with `snapshot_saved`
    Snapshot(String),
}

pub(crate) struct Lockstep {
    peer: Peer,
    record: Option<BufWriter<File>>,
    /// the kernel's slice: how far ahead a busy guest asks to be woken
    slice: u64,
    /// kernel time = machine time + off
    off: i128,
    /// the step running now: from `t_prev` to `boundary` (kernel ns)
    t_prev: u64,
    boundary: u64,
    /// the `done` for `boundary` has been sent (the hello's, at first)
    answered: bool,
    /// this step's outputs: (stamp, what)
    out: Vec<(u64, OutEv)>,
    /// the fast path (`FAST_PATH.md`): the kernel offered it and the node asked for it
    want_fast: bool,
    /// the ring the kernel's first step confirmed, in use from the next step on
    pending_fast: Option<crate::lockstep_fast::Ring>,
    fast: Option<crate::lockstep_fast::Ring>,
    fast_buf: Vec<u8>,
    /// inputs not yet delivered, in time order: (kernel ns, input)
    inbox: VecDeque<(u64, Input)>,
    /// the console line being written
    line: Vec<u8>,
    /// bytes on a serial port not yet made an event: (port, machine time of the first byte and
    /// of the last, the bytes); see `serial`
    burst: Option<(String, u64, u64, Vec<u8>)>,
    pub(crate) steps: u64,
    pub(crate) delivered: u64,
    /// inputs the board did not take (a CAN controller not up or full, a port it cannot feed)
    pub(crate) dropped: u64,
    /// inputs stamped before the step they came in (delivered at once)
    pub(crate) late: u64,
    pub(crate) frames_out: u64,
    /// replay: the first `done` that differs from the recording
    pub(crate) diverged: Option<String>,
    pub(crate) stopped: Option<String>,
}

impl Lockstep {
    /// Connect to the kernel (or open the recording), take its hello and answer it with the
    /// board's ports and signals (those it takes in, those it gives out). `now`: the machine's clock.
    pub(crate) fn start(opts: &Options, ports: &[Port], signals_in: &[Signal], signals_out: &[Signal], now: u64) -> Result<Self, String> {
        let mut record = opts.record.as_deref().map(|p| File::create(p).map(BufWriter::new).map_err(|e| format!("--lockstep-record {p}: {e}"))).transpose()?;
        let mut peer = match (opts.connect.as_deref(), opts.replay.as_deref()) {
            (Some(_), Some(_)) => return Err("--lockstep and --lockstep-replay: give one".into()),
            (Some(addr), None) => connect(addr)?,
            (None, Some(path)) => load_replay(path)?,
            (None, None) => return Err("lock-step needs --lockstep ADDR or --lockstep-replay FILE".into()),
        };
        let (hello, text) = receive(&mut peer)?;
        if hello.get("type").and_then(Json::str) != Some("hello") {
            return Err(format!("lockstep: expected hello from the kernel, got {}", short(&text)));
        }
        if let Some(p) = hello.get("proto").and_then(Json::u64).filter(|&p| p != 1) {
            return Err(format!("lockstep: the kernel speaks protocol {p}; this node speaks 1"));
        }
        let t = hello.get("t").and_then(Json::u64).unwrap_or(0);
        let slice = hello.get("slice_ns").and_then(Json::u64).filter(|&s| s > 0).unwrap_or(1_000_000);
        if let Some(r) = record.as_mut() {
            writeln!(r, "{text}").map_err(|e| format!("--lockstep-record: {e}"))?;
        }
        let mut ls = Self {
            peer, record, slice, off: t as i128 - now as i128, t_prev: t, boundary: t, answered: false,
            out: Vec::new(), want_fast: false, pending_fast: None, fast: None, fast_buf: Vec::new(), inbox: VecDeque::new(), line: Vec::new(), burst: None,
            steps: 0, delivered: 0, dropped: 0, late: 0, frames_out: 0, diverged: None, stopped: None,
        };
        // the fast path: when the kernel offers layout 1 over shared memory and we talk over a
        // socket (SBC_LOCKSTEP_FAST=0 keeps to JSON)
        let offered = hello.get("fast").is_some_and(|f| {
            let has = |k: &str, v: &dyn Fn(&Json) -> bool| f.get(k).and_then(Json::array).is_some_and(|a| a.iter().any(|x| v(x)));
            has("layouts", &|x| x.u64() == Some(crate::lockstep_fast::LAYOUT as u64)) && has("transports", &|x| x.str() == Some("shm"))
        });
        ls.want_fast = cfg!(unix) && offered && matches!(ls.peer, Peer::Stream { .. }) && std::env::var("SBC_LOCKSTEP_FAST").map_or(true, |v| v != "0");
        // the guest has only just started: it is busy
        let done = hello_done(t, t.saturating_add(slice), ports, signals_in, signals_out, !opts.live);
        if ls.want_fast {
            // a recording keeps the done without `fast`, as the kernel's session.ndjson does: a
            // replay (which never asks for the fast path) then answers the same
            if let Some(r) = ls.record.as_mut() {
                writeln!(r, "{done}").map_err(|e| format!("--lockstep-record: {e}"))?;
            }
            let wire = format!(r#"{},"fast":{{"layout":1,"transport":"shm"}}}}"#, &done[..done.len() - 1]);
            let Peer::Stream { writer, .. } = &mut ls.peer else { unreachable!("the fast path runs over a socket") };
            writer.write_all(wire.as_bytes()).and_then(|_| writer.write_all(b"\n")).and_then(|_| writer.flush()).map_err(|e| format!("lockstep: the kernel went away ({e})"))?;
        } else {
            ls.send_done(&done)?;
        }
        ls.answered = true;
        Ok(ls)
    }

    /// The run's (the kernel's) time at machine time `machine`. It goes on across a reset, where
    /// the new machine's clock starts again at 0.
    pub(crate) fn kernel(&self, machine: u64) -> u64 {
        (machine as i128 + self.off).clamp(0, u64::MAX as i128) as u64
    }

    fn machine(&self, kernel: u64) -> u64 {
        (kernel as i128 - self.off).clamp(0, u64::MAX as i128) as u64
    }

    /// Machine time the guest must not run past: the step's end, or the next input's time.
    pub(crate) fn horizon(&self) -> u64 {
        let k = self.inbox.front().map_or(self.boundary, |i| i.0.min(self.boundary));
        self.machine(k)
    }

    /// A stamp for an output at machine time `t`: inside the step running now.
    fn stamp(&self, t: u64) -> u64 {
        self.kernel(t).clamp(self.t_prev, self.boundary)
    }

    /// A frame the board sent at machine time `t`.
    pub(crate) fn frame(&mut self, port: &str, t: u64, f: &CanFrame) {
        let t = self.stamp(t);
        self.frames_out += 1;
        self.out.push((t, OutEv::Can(port.to_owned(), f.clone())));
    }

    /// An Ethernet frame the board's MAC sent at machine time `t` (whole, without FCS).
    pub(crate) fn eth_frame(&mut self, port: &str, t: u64, data: &[u8]) {
        let t = self.stamp(t);
        self.frames_out += 1;
        self.out.push((t, OutEv::Eth(port.to_owned(), data.to_vec())));
    }

    /// A signal the board gives out changed at machine time `t` (one of the hello's
    /// `signals.out`, a single number).
    pub(crate) fn signal(&mut self, t: u64, name: &str, value: f64) {
        let t = self.stamp(t);
        self.out.push((t, OutEv::Text(format!(r#"{{"type":"signal","t":{t},"name":{},"value":{value}}}"#, quote(name)))));
    }

    /// Bytes the guest sent at machine time `t` on a serial port other than the console (the
    /// Microduck's servo bus): a `serial` event on that port.
    ///
    /// A UART hands its bytes over as they leave, one every 10 µs at 1 Mbit/s: bytes that follow
    /// the port's last ones within `SERIAL_GAP_NS` join their event, stamped with the first
    /// byte's time, so a packet is one event and not one per byte. The kernel paces an event's
    /// bytes at the wire's baud from that time, as the line would. A burst ends with the step.
    pub(crate) fn serial(&mut self, port: &str, t: u64, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Some(b) = self.burst.as_mut().filter(|b| b.0 == port && t.saturating_sub(b.2) <= SERIAL_GAP_NS) {
            b.2 = b.2.max(t);
            b.3.extend_from_slice(bytes);
            return;
        }
        self.end_burst();
        self.burst = Some((port.to_owned(), t, t, bytes.to_vec()));
    }

    fn end_burst(&mut self) {
        if let Some((port, t, _, bytes)) = self.burst.take() {
            let t = self.stamp(t);
            self.out.push((t, OutEv::Text(format!(r#"{{"type":"serial","t":{t},"port":{},"data":"{}"}}"#, quote(&port), hex(&bytes)))));
        }
    }

    /// Console bytes the guest wrote, collected at machine time `now`: a `serial` event on the
    /// console port and a `log` event per completed line.
    pub(crate) fn console(&mut self, now: u64, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let t = self.stamp(now);
        self.out.push((t, OutEv::Text(format!(r#"{{"type":"serial","t":{t},"port":"{CONSOLE}","data":"{}"}}"#, hex(bytes)))));
        for &b in bytes {
            if b == b'\n' {
                let line = std::mem::take(&mut self.line);
                self.log(t, &line);
            } else {
                self.line.push(b);
            }
        }
    }

    fn log(&mut self, t: u64, line: &[u8]) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        self.out.push((t, OutEv::Text(format!(r#"{{"type":"log","t":{t},"line":{}}}"#, quote(&String::from_utf8_lossy(line))))));
    }

    /// A `--script` step completed at machine time `now`.
    pub(crate) fn script(&mut self, now: u64, step: &str) {
        let t = self.stamp(now);
        self.out.push((t, OutEv::Text(format!(r#"{{"type":"script","t":{t},"step":{}}}"#, quote(step)))));
    }

    /// The machine is made afresh (a guest reset, the script's `reset`); `now` is the old
    /// machine's clock at the end. The kernel's time goes on: the new machine's 0 is here.
    pub(crate) fn reset(&mut self, now: u64, cause: &str) {
        self.end_burst();
        let t = self.stamp(now);
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() {
            self.log(t, &line);
        }
        self.out.push((t, OutEv::Text(format!(r#"{{"type":"reset","t":{t},"cause":{}}}"#, quote(cause)))));
        self.off = t as i128;
    }

    /// The inputs whose time has come by machine time `now`, each with its machine time.
    pub(crate) fn due(&mut self, now: u64) -> Vec<(u64, Input)> {
        let now = self.kernel(now);
        let mut v = Vec::new();
        while self.inbox.front().is_some_and(|i| i.0 <= now) {
            let (t, mut input) = self.inbox.pop_front().unwrap();
            if let Input::Serial { t_end: Some(e), .. } = &mut input {
                *e = self.machine(*e);
            }
            v.push((self.machine(t), input));
        }
        v
    }

    /// At (or past) the step's end, machine time `now`: answer the step with what the guest did
    /// and take the next. `wake`: machine time the guest next needs to run (its next timer
    /// deadline), `None` if the board cannot tell; a guest that needs to run before the end of
    /// the step just run asks for the next slice. So does one that needs to run at once: a
    /// running guest's `wake` is its clock, which a step overshoots by a few ns, and that must
    /// not ask for a round a few ns long. Returns `Next::Run` while there is a step to run
    /// (also when `now` is still short of it).
    pub(crate) fn exchange(&mut self, now: u64, wake: Option<u64>) -> Result<Next, String> {
        let now = self.kernel(now);
        while now >= self.boundary {
            if !self.answered {
                let t = self.boundary;
                let wake = wake.map(|w| self.kernel(w)).filter(|&w| w > now).unwrap_or(t.saturating_add(self.slice));
                self.answer(t, Some(wake))?;
                self.answered = true;
            }
            match self.next_message()? {
                Next::Run => {}
                stop => return Ok(stop),
            }
        }
        Ok(Next::Run)
    }

    /// This step's outputs in time order (stable: what was collected together stays in order),
    /// as a `done`'s `out`: a node's events never go back in time. A frame is stamped when the
    /// controller sent it, console bytes when the run loop collected them, so the two
    /// interleave out of order as collected.
    fn take_out(&mut self) -> Vec<(u64, OutEv)> {
        self.end_burst();
        let mut out = std::mem::take(&mut self.out);
        out.sort_by_key(|o| o.0);
        out
    }

    /// Answer the step that ends at `t` with what the guest did: a JSON `done`, or on the fast
    /// path its record (and the JSON to a recording).
    fn answer(&mut self, t: u64, wake: Option<u64>) -> Result<(), String> {
        let out = self.take_out();
        let json = |out: &[(u64, OutEv)]| {
            let w = wake.map_or("null".to_owned(), |w| w.to_string());
            format!(r#"{{"type":"done","t":{t},"wake":{w},"out":[{}]}}"#, out.iter().map(|(t, e)| e.json(*t)).collect::<Vec<_>>().join(","))
        };
        let Some(ring) = self.fast.as_mut() else {
            self.send_done(&json(&out))?;
            // the kernel confirmed the fast path in this step: its next step comes by the ring
            if let Some(r) = self.pending_fast.take() {
                self.fast = Some(r);
            }
            return Ok(());
        };
        use crate::lockstep_fast::Out;
        let outs: Vec<Out> = out.iter().map(|(t, e)| match e {
            OutEv::Can(port, frame) => Out::Can { t: *t, port, frame },
            OutEv::Eth(port, data) => Out::Eth { t: *t, port, data },
            OutEv::Text(s) => Out::Json(s),
        }).collect();
        crate::lockstep_fast::encode_done(&mut self.fast_buf, t, wake, &outs, ring.ports());
        if !ring.fits(self.fast_buf.len()) {
            // too long for the ring: the kernel takes it as one JSON line on the socket instead
            // (FAST_PATH.md); the ring's head stays 0, so no doorbell
            return self.send_done(&json(&out));
        }
        let Peer::Stream { writer, .. } = &mut self.peer else { unreachable!("the fast path runs over a socket") };
        ring.send(&self.fast_buf, writer.as_mut())?;
        if let Some(r) = self.record.as_mut() {
            writeln!(r, "{}", json(&out)).map_err(|e| format!("--lockstep-record: {e}"))?;
        }
        Ok(())
    }

    /// Read the kernel's next message: a step (its inputs into the inbox) or a stop.
    fn next_message(&mut self) -> Result<Next, String> {
        if let Some(ring) = self.fast.as_mut() {
            let Peer::Stream { reader, .. } = &mut self.peer else { unreachable!("the fast path runs over a socket") };
            match ring.recv(reader.as_mut())? {
                crate::lockstep_fast::Msg::Step { t, inputs } => {
                    if let Some(r) = self.record.as_mut() {
                        let ins: Vec<String> = inputs.iter().map(|(t, i)| input_json(*t, i)).collect();
                        writeln!(r, r#"{{"type":"step","t":{t},"in":[{}]}}"#, ins.join(",")).map_err(|e| format!("--lockstep-record: {e}"))?;
                    }
                    return self.begin_step(t, inputs);
                }
                crate::lockstep_fast::Msg::Stop { t, reason } => {
                    if let Some(r) = self.record.as_mut() {
                        writeln!(r, r#"{{"type":"stop","t":{t},"reason":{}}}"#, quote(&reason)).map_err(|e| format!("--lockstep-record: {e}"))?;
                    }
                    return Ok(self.stop_with(reason));
                }
                crate::lockstep_fast::Msg::Json(text) => {
                    let msg = Json::parse(&text).map_err(|e| format!("lockstep: {e}: {}", short(&text)))?;
                    if let Some(r) = self.record.as_mut() {
                        writeln!(r, "{text}").map_err(|e| format!("--lockstep-record: {e}"))?;
                    }
                    return self.message(msg, &text);
                }
            }
        }
        let (msg, text) = match receive(&mut self.peer) {
            Ok(m) => m,
            // a recording that ends without a stop (the kernel was killed): the run ends there
            Err(e) if e == END_OF_RECORDING => return Ok(self.stop_with("end of the recording".into())),
            Err(e) => return Err(e),
        };
        if let Some(r) = self.record.as_mut() {
            writeln!(r, "{text}").map_err(|e| format!("--lockstep-record: {e}"))?;
        }
        self.message(msg, &text)
    }

    /// A message from the kernel in JSON.
    fn message(&mut self, msg: Json, text: &str) -> Result<Next, String> {
        match msg.get("type").and_then(Json::str) {
            Some("step") => {
                let t = msg.get("t").and_then(Json::u64).ok_or_else(|| format!("lockstep: a step without t: {}", short(text)))?;
                let mut inputs = Vec::new();
                for j in msg.get("in").and_then(Json::array).unwrap_or(&[]) {
                    inputs.push(parse_input(j).ok_or_else(|| format!("lockstep: cannot read input {}", short(&j.text())))?);
                }
                // the kernel's confirmation of the fast path (FAST_PATH.md §1.3): used from the next step
                if let Some(f) = msg.get("fast").filter(|_| self.want_fast && self.fast.is_none()) {
                    let list = |k: &str| f.get(k).and_then(Json::array).unwrap_or(&[]).iter().filter_map(|x| x.str().map(str::to_owned)).collect::<Vec<_>>();
                    if f.get("layout").and_then(Json::u64) != Some(crate::lockstep_fast::LAYOUT as u64) {
                        return Err(format!("lockstep: the kernel confirmed a fast path this node did not ask for: {}", short(text)));
                    }
                    let path = f.get("shm").and_then(Json::str).ok_or("lockstep: a fast-path confirmation without shm")?;
                    self.pending_fast = Some(crate::lockstep_fast::Ring::open(path, list("ports"), list("signals_in"))?);
                }
                self.begin_step(t, inputs)
            }
            Some("stop") => Ok(self.stop_with(msg.get("reason").and_then(Json::str).unwrap_or("").to_owned())),
            Some("snapshot") => {
                let t = msg.get("t").and_then(Json::u64);
                if t != Some(self.boundary) {
                    return Err(format!("lockstep: a snapshot at t={t:?} ns, but the node stands at {} ns", self.boundary));
                }
                let path = msg.get("path").and_then(Json::str).ok_or_else(|| format!("lockstep: a snapshot without path: {}", short(text)))?;
                Ok(Next::Snapshot(path.to_owned()))
            }
            _ => Err(format!("lockstep: expected step, stop or snapshot from the kernel, got {}", short(text))),
        }
    }

    /// A step to `t` with its inputs (kernel time, in the kernel's order): into the inbox.
    fn begin_step(&mut self, t: u64, given: Vec<(u64, Input)>) -> Result<Next, String> {
        {
            {
                if t < self.boundary {
                    return Err(format!("lockstep: a step to t={t} ns, before where the node stands ({} ns)", self.boundary));
                }
                let mut inputs = Vec::new();
                for (k, (at, input)) in given.into_iter().enumerate() {
                    // an input stamped before this step (v1: at T_prev at the latest) is delivered at once
                    if at < self.boundary {
                        self.late += 1;
                    }
                    inputs.push((at.clamp(self.boundary, t), k, input));
                }
                inputs.sort_by_key(|i| (i.0, i.1));
                let mut all: Vec<(u64, Input)> = std::mem::take(&mut self.inbox).into();
                all.extend(inputs.into_iter().map(|(t, _, i)| (t, i)));
                all.sort_by_key(|i| i.0);
                self.inbox = all.into();
                self.t_prev = self.boundary;
                self.boundary = t;
                self.answered = false;
                self.steps += 1;
                Ok(Next::Run)
            }
        }
    }

    /// The answer to a `snapshot`: a `done` at the step's end with the file saved, or the reason
    /// there is none (`error`). Always a JSON line, also on the fast path (a kernel takes a line
    /// where it waits for a record).
    pub(crate) fn snapshot_saved(&mut self, saved: Result<&str, String>) -> Result<(), String> {
        // what the guest is still to be given cannot be in the machine's file
        let saved = saved.and_then(|p| if self.inbox.is_empty() { Ok(p) } else { Err(format!("{} inputs not yet delivered", self.inbox.len())) });
        let t = self.boundary;
        let done = match saved {
            Ok(p) => format!(r#"{{"type":"done","t":{t},"saved":{}}}"#, quote(p)),
            Err(e) => format!(r#"{{"type":"done","t":{t},"error":{}}}"#, quote(&e)),
        };
        self.send_done(&done)
    }

    fn stop_with(&mut self, reason: String) -> Next {
        self.stopped = Some(reason.clone());
        Next::Stop(reason)
    }

    fn send_done(&mut self, done: &str) -> Result<(), String> {
        if let Some(r) = self.record.as_mut() {
            writeln!(r, "{done}").map_err(|e| format!("--lockstep-record: {e}"))?;
        }
        match &mut self.peer {
            Peer::Stream { writer, .. } => writer
                .write_all(done.as_bytes())
                .and_then(|_| writer.write_all(b"\n"))
                .and_then(|_| writer.flush())
                .map_err(|e| format!("lockstep: the kernel went away ({e})")),
            Peer::Replay { dones, answered, .. } => {
                *answered += 1;
                let n = *answered;
                let ours = Json::parse(done).map_err(|e| format!("lockstep: {e}"))?;
                let theirs = dones.pop_front();
                if self.diverged.is_none() && !theirs.as_ref().is_some_and(|r| same(r, &ours)) {
                    let what = format!("done #{n} (t={} ns): recorded {}, now {}", ours.get("t").and_then(Json::u64).unwrap_or(0),
                        theirs.map_or("nothing".into(), |r| short(&r.text())), short(done));
                    eprintln!("\r[lockstep] replay diverges at {what}\r");
                    self.diverged = Some(what);
                }
                Ok(())
            }
        }
    }

    /// The guest is gone (the script quit, it powered off, a limit was reached) but the kernel
    /// still runs: answer the step running now with what was left, then every later step with
    /// nothing and `wake: null` until the kernel's stop. Inputs that arrive are dropped.
    pub(crate) fn finish_quiet(&mut self) -> Result<(), String> {
        if self.stopped.is_some() {
            return Ok(());
        }
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() {
            self.log(self.boundary, &line);
        }
        loop {
            if !self.answered {
                let t = self.boundary;
                self.dropped += self.inbox.len() as u64;
                self.inbox.clear();
                self.answer(t, None)?;
                self.answered = true;
            }
            match self.next_message()? {
                Next::Stop(_) => return Ok(()),
                Next::Snapshot(_) => self.snapshot_saved(Err("the guest is done".into()))?,
                Next::Run => {}
            }
        }
    }

    /// The end of the run: a summary line, and the recording to disk.
    pub(crate) fn report(&mut self, tag: &str) {
        if let Some(r) = self.record.as_mut() {
            let _ = r.flush();
        }
        let replay = match (&self.peer, &self.diverged) {
            (Peer::Replay { .. }, None) => ", replay identical",
            (Peer::Replay { .. }, Some(_)) => ", replay DIVERGED",
            _ => "",
        };
        eprintln!(
            "\r[{tag} lockstep] {} steps to t={} ns ({}), {} frames out, {} inputs delivered, {} not taken, {} stamped before their step{replay}\r",
            self.steps, self.boundary, self.stopped.as_deref().map_or("no stop from the kernel".to_owned(), |r| format!("stop: {r}")),
            self.frames_out, self.delivered, self.dropped, self.late
        );
    }
}

/// The answer to the kernel's hello: what the board has.
fn hello_done(t: u64, wake: u64, ports: &[Port], signals_in: &[Signal], signals_out: &[Signal], deterministic: bool) -> String {
    let ports: Vec<String> = ports.iter().map(|p| format!(r#"{{"name":{},"kind":{}}}"#, quote(&p.name), quote(p.kind))).collect();
    let list = |v: &[&str]| v.iter().map(|s| quote(s)).collect::<Vec<_>>().join(",");
    let signals = |v: &[Signal]| v.iter().map(|s| format!(r#"{{"name":{},"layout":[{}],"units":[{}]}}"#, quote(s.name), list(s.layout), list(s.units))).collect::<Vec<_>>().join(",");
    format!(r#"{{"type":"done","t":{t},"wake":{wake},"out":[],"ports":[{}],"signals":{{"in":[{}],"out":[{}]}},"deterministic":{deterministic}}}"#, ports.join(","), signals(signals_in), signals(signals_out))
}

const END_OF_RECORDING: &str = "lockstep: end of the recording";

fn receive(peer: &mut Peer) -> Result<(Json, String), String> {
    let text = match peer {
        Peer::Stream { reader, .. } => {
            let mut line = String::new();
            if reader.read_line(&mut line).map_err(|e| format!("lockstep: {e}"))? == 0 {
                return Err("lockstep: the kernel closed the connection".into());
            }
            line.trim_end().to_owned()
        }
        Peer::Replay { kernel, .. } => kernel.pop_front().ok_or(END_OF_RECORDING)?,
    };
    let j = Json::parse(&text).map_err(|e| format!("lockstep: {e}: {}", short(&text)))?;
    Ok((j, text))
}

fn connect(addr: &str) -> Result<Peer, String> {
    let bad = || format!("--lockstep {addr}: expected tcp:HOST:PORT or unix:PATH");
    if let Some(path) = addr.strip_prefix("unix:") {
        #[cfg(unix)]
        {
            let s = std::os::unix::net::UnixStream::connect(path).map_err(|e| format!("--lockstep {addr}: {e}"))?;
            let w = s.try_clone().map_err(|e| e.to_string())?;
            return Ok(Peer::Stream { reader: Box::new(BufReader::new(s)), writer: Box::new(BufWriter::new(w)) });
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            return Err(format!("--lockstep {addr}: no Unix sockets on this host"));
        }
    }
    let hostport = addr.strip_prefix("tcp:").unwrap_or(addr);
    if !hostport.contains(':') {
        return Err(bad());
    }
    let s = std::net::TcpStream::connect(hostport).map_err(|e| format!("--lockstep {addr}: {e}"))?;
    s.set_nodelay(true).ok();
    let w = s.try_clone().map_err(|e| e.to_string())?;
    Ok(Peer::Stream { reader: Box::new(BufReader::new(s)), writer: Box::new(BufWriter::new(w)) })
}

/// A recording to replay: this node's own (`--lockstep-record`: the kernel's lines and the
/// node's `done`s as they went), or a kernel's `session.ndjson` (lines with `dir` and `node`),
/// as `FILE#NODE` when it has more than one node.
fn load_replay(spec: &str) -> Result<Peer, String> {
    let (path, node) = match spec.rsplit_once('#') {
        Some((p, n)) if !std::path::Path::new(spec).exists() => (p, Some(n)),
        _ => (spec, None),
    };
    let file = File::open(path).map_err(|e| format!("--lockstep-replay {path}: {e}"))?;
    let mut lines = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|e| format!("--lockstep-replay {path}: {e}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let j = Json::parse(&line).map_err(|e| format!("--lockstep-replay {path}: {e}: {}", short(&line)))?;
        lines.push((j, line));
    }
    let session = lines.first().is_some_and(|(j, _)| j.get("dir").is_some());
    let node = if session {
        let mut names: Vec<&str> = lines.iter().filter_map(|(j, _)| j.get("node").and_then(Json::str)).collect();
        names.dedup();
        names.sort_unstable();
        names.dedup();
        match node {
            Some(n) if names.contains(&n) => Some(n.to_owned()),
            Some(n) => return Err(format!("--lockstep-replay {spec}: no node {n} in the session (it has {})", names.join(", "))),
            None if names.len() == 1 => Some(names[0].to_owned()),
            None => return Err(format!("--lockstep-replay {path}: a kernel session with several nodes: give FILE#NODE, NODE one of {}", names.join(", "))),
        }
    } else {
        None
    };
    let (mut kernel, mut dones) = (VecDeque::new(), VecDeque::new());
    for (j, line) in lines {
        let from_kernel = match &node {
            Some(n) => {
                if j.get("node").and_then(Json::str) != Some(n) {
                    continue;
                }
                j.get("dir").and_then(Json::str) == Some("out")
            }
            None => j.get("type").and_then(Json::str) != Some("done"),
        };
        if from_kernel {
            // the kernel's line without the session's own fields
            kernel.push_back(if node.is_some() { without_session_fields(&j) } else { line });
        } else {
            dones.push_back(j);
        }
    }
    if kernel.is_empty() {
        return Err(format!("--lockstep-replay {spec}: not a lock-step recording (no message from a kernel)"));
    }
    Ok(Peer::Replay { kernel, dones, answered: 0 })
}

/// A kernel session line's message, without `dir` and `node`, as JSON text.
fn without_session_fields(j: &Json) -> String {
    match j {
        Json::Object(fields, _) => {
            let kept: Vec<String> = fields.iter().filter(|(k, _)| k != "dir" && k != "node").map(|(k, v)| format!("{}:{}", quote(k), to_text(v))).collect();
            format!("{{{}}}", kept.join(","))
        }
        other => to_text(other),
    }
}

/// JSON text for a value (integers exact; floats as Rust prints them, which round-trip).
fn to_text(v: &Json) -> String {
    match v {
        Json::Null => "null".into(),
        Json::Bool(b) => b.to_string(),
        Json::Int(n) => n.to_string(),
        Json::Float(f) => format!("{f:?}"),
        Json::Str(s) => quote(s),
        Json::Array(a) => format!("[{}]", a.iter().map(to_text).collect::<Vec<_>>().join(",")),
        Json::Object(fields, _) => format!("{{{}}}", fields.iter().map(|(k, v)| format!("{}:{}", quote(k), to_text(v))).collect::<Vec<_>>().join(",")),
    }
}

/// Whether two `done`s say the same (a kernel session's `dir` and `node` aside).
fn same(a: &Json, b: &Json) -> bool {
    fn fields(j: &Json) -> Option<Vec<&(String, Json)>> {
        match j {
            Json::Object(f, _) => Some(f.iter().filter(|(k, _)| k != "dir" && k != "node").collect()),
            _ => None,
        }
    }
    match (fields(a), fields(b)) {
        (Some(x), Some(y)) => x.len() == y.len() && x.iter().zip(&y).all(|(p, q)| p.0 == q.0 && strip(&p.1) == strip(&q.1)),
        _ => false,
    }
}

/// A value without the text objects keep of themselves.
fn strip(j: &Json) -> Json {
    match j {
        Json::Object(f, _) => Json::Object(f.iter().map(|(k, v)| (k.clone(), strip(v))).collect(), String::new()),
        Json::Array(a) => Json::Array(a.iter().map(strip).collect()),
        other => other.clone(),
    }
}

fn short(text: &str) -> String {
    match text.char_indices().nth(200) {
        Some((i, _)) => format!("{}...", &text[..i]),
        None => text.to_owned(),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// A CAN frame as a `frame` event (false booleans left out).
pub(crate) fn frame_event(port: &str, t: u64, f: &CanFrame) -> String {
    let mut s = format!(r#"{{"type":"frame","t":{t},"port":{},"kind":"can","can_id":{}"#, quote(port), f.id);
    for (name, on) in [("ext", f.extended), ("rtr", f.rtr), ("fd", f.fd), ("brs", f.brs)] {
        if on {
            s += &format!(r#","{name}":true"#);
        }
    }
    s + &format!(r#","data":"{}"}}"#, hex(&f.data))
}

/// An Ethernet frame as a `frame` event: the whole L2 frame as hex.
pub(crate) fn eth_event(port: &str, t: u64, data: &[u8]) -> String {
    format!(r#"{{"type":"frame","t":{t},"port":{},"kind":"eth","data":"{}"}}"#, quote(port), hex(data))
}

/// One of a step's inputs: its time and what it is.
pub(crate) fn parse_input(j: &Json) -> Option<(u64, Input)> {
    let t = j.get("t")?.u64()?;
    let input = match j.get("type")?.str()? {
        "frame" if j.get("kind").and_then(Json::str) == Some("eth") => {
            // at least the header: destination, source, EtherType
            let data = unhex(j.get("data")?.str()?).filter(|d| d.len() >= 14)?;
            Input::Eth { port: j.get("port")?.str()?.to_owned(), data }
        }
        "frame" => {
            if j.get("kind").and_then(Json::str).is_some_and(|k| k != "can") {
                return None;
            }
            let flag = |k| j.get(k).and_then(Json::bool).unwrap_or(false);
            let frame = CanFrame { id: j.get("can_id")?.u64()? as u32, extended: flag("ext"), rtr: flag("rtr"), fd: flag("fd"), brs: flag("brs"), data: unhex(j.get("data").and_then(Json::str).unwrap_or(""))? };
            Input::Frame { port: j.get("port")?.str()?.to_owned(), frame }
        }
        "serial" => {
            let t_end = match j.get("t_end") {
                Some(e) => Some(e.u64()?),
                None => None,
            };
            Input::Serial { port: j.get("port")?.str()?.to_owned(), data: unhex(j.get("data")?.str()?)?, t_end }
        }
        "signal" => {
            let value = match j.get("value")? {
                Json::Array(a) => a.iter().map(Json::f64).collect::<Option<Vec<f64>>>()?,
                v => vec![v.f64()?],
            };
            Input::Signal { name: j.get("name")?.str()?.to_owned(), value }
        }
        _ => return None,
    };
    Some((t, input))
}

/// Options that need the host clock (or a person) to drive the guest, refused with lock-step.
pub(crate) fn refused(args: &[String]) -> Result<(), String> {
    let has = |o: &str| args.iter().any(|a| a == o);
    for o in ["--gdb", "--gdb-wait", "--vnc", "--timeout", "--fast-time", "--camera-source", "--cosim", "--can-replay", "--can-record"] {
        if has(o) {
            return Err(format!("{o} cannot be used with lock-step (--lockstep, --lockstep-replay): {}", match o {
                "--gdb" | "--gdb-wait" => "a debugger halts the guest at wall-clock moments",
                "--vnc" => "a viewer's input reaches the guest at wall-clock moments",
                "--timeout" => "it ends the run on wall time; the kernel ends a lock-step run",
                "--fast-time" => "it paces idle time by the wall clock; the kernel's steps do",
                "--camera-source" => "its frames arrive at wall-clock moments (--camera, the test pattern, can be used)",
                _ => "--cosim is the older lock-step protocol; use one",
            }));
        }
    }
    if crate::arg(args, "--threads") == Some("multi") {
        return Err("--threads multi cannot be used with lock-step: the cores take turns on one thread, or runs would not repeat".into());
    }
    if crate::arg(args, "--lockstep-record").is_some() && crate::arg(args, "--lockstep").is_none() {
        return Err("--lockstep-record records a session with a kernel: give --lockstep ADDR too".into());
    }
    if has("--lockstep-live") && crate::arg(args, "--lockstep").is_none() {
        return Err("--lockstep-live is for a run with a kernel: give --lockstep ADDR too".into());
    }
    Ok(())
}

#[cfg(test)]
#[path = "lockstep_tests.rs"]
mod tests;

/// An output of the step running now, kept as what it is until the `done` is written.
enum OutEv {
    Text(String),
    Can(String, CanFrame),
    Eth(String, Vec<u8>),
}

impl OutEv {
    fn json(&self, t: u64) -> String {
        match self {
            OutEv::Text(s) => s.clone(),
            OutEv::Can(port, f) => frame_event(port, t, f),
            OutEv::Eth(port, d) => eth_event(port, t, d),
        }
    }
}

/// An input as the kernel's JSON would carry it (for a recording made on the fast path).
fn input_json(t: u64, i: &Input) -> String {
    match i {
        Input::Frame { port, frame } => frame_event(port, t, frame),
        Input::Eth { port, data } => eth_event(port, t, data),
        Input::Serial { port, data, t_end } => {
            let end = t_end.map_or(String::new(), |e| format!(r#","t_end":{e}"#));
            format!(r#"{{"type":"serial","t":{t},"port":{},"data":"{}"{end}}}"#, quote(port), hex(data))
        }
        Input::Signal { name, value } => format!(r#"{{"type":"signal","t":{t},"name":{},"value":[{}]}}"#, quote(name), value.iter().map(|v| format!("{v:?}")).collect::<Vec<_>>().join(",")),
    }
}
