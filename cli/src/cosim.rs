//! `--cosim HOST:PORT`, `--can-record FILE`, `--can-replay FILE`: a board's CAN buses in
//! lock-step with a co-simulator, which owns the clock (docs/cosim.md has the protocol).
//!
//! The run loop asks for the `horizon` (the next exchange, or an incoming frame's time, whichever
//! is first), runs the guest up to it, hands over what the buses carried (`sent`), and at each
//! period boundary calls `advance`: a `step` with those frames goes out, and the `done` that
//! answers it brings the frames other nodes send, each delivered when the guest's clock reaches
//! it (`due`). A replay takes the `done`s from a recording instead of a co-simulator, and checks
//! that the guest sends what it sent then.
use peripherals::mcp2518fd::CanFrame;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::net::TcpStream;

/// The period when the co-simulator does not choose one: 1 ms of virtual time.
pub(crate) const PERIOD_NS: u64 = 1_000_000;

enum Peer {
    Socket { reader: BufReader<TcpStream>, writer: BufWriter<TcpStream> },
    /// the recording's `done` lines, in order, and its `step` lines (what the guest sent)
    Replay { dones: VecDeque<Json>, steps: VecDeque<String> },
}

pub(crate) struct Cosim {
    peer: Peer,
    record: Option<BufWriter<File>>,
    period: u64,
    /// the end of the period running now: the next exchange
    boundary: u64,
    /// the frames the buses carried in this period, as JSON
    out: Vec<String>,
    /// frames from the other nodes, not yet delivered: (when, bus, frame)
    inbox: VecDeque<(u64, String, CanFrame)>,
    pub(crate) delivered: u64,
    pub(crate) dropped: u64,
    /// replay: the first step where the guest sent something else than in the recording
    pub(crate) diverged: Option<u64>,
    steps: u64,
    /// the latest IMU sample from a `done`, for the board to take
    pub(crate) imu: Option<ImuSample>,
    pub(crate) imu_samples: u64,
}

/// An IMU sample (`imu` in a `done`): at `t` (ns), angular rate (rad/s), specific force (m/s²),
/// die temperature (°C), in the IMU's own axes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ImuSample {
    pub t: u64,
    pub gyro: [f64; 3],
    pub accel: [f64; 3],
    pub temp: f64,
}

fn parse_imu(j: &Json) -> Option<ImuSample> {
    let v3 = |k| -> Option<[f64; 3]> {
        let a = j.get(k)?.array()?;
        Some([a.first()?.f64()?, a.get(1)?.f64()?, a.get(2)?.f64()?])
    };
    Some(ImuSample { t: j.get("t")?.u64()?, gyro: v3("gyro")?, accel: v3("accel")?, temp: j.get("temp").and_then(Json::f64).unwrap_or(25.0) })
}

impl Cosim {
    /// Connect (or open the recording) and say hello. `now`: the board's virtual time.
    pub(crate) fn start(cosim: Option<&str>, record: Option<&str>, replay: Option<&str>, node: &str, buses: &[&str], imu: Option<&str>, now: u64) -> Result<Self, String> {
        let hello = format!(
            r#"{{"v":1,"op":"hello","node":{},"time_unit":"ns","period_ns":{PERIOD_NS},"t":{now},"buses":[{}]{}}}"#,
            quote(node),
            buses.iter().map(|b| quote(b)).collect::<Vec<_>>().join(","),
            imu.map(|b| format!(r#","imu":{}"#, quote(b))).unwrap_or_default()
        );
        let mut record = record.map(|p| File::create(p).map(BufWriter::new).map_err(|e| format!("--can-record {p}: {e}"))).transpose()?;
        let (peer, reply) = match (cosim, replay) {
            (Some(_), Some(_)) => return Err("--cosim and --can-replay: give one".into()),
            (Some(addr), None) => {
                let stream = TcpStream::connect(addr).map_err(|e| format!("--cosim {addr}: {e}"))?;
                stream.set_nodelay(true).ok();
                let mut writer = BufWriter::new(stream.try_clone().map_err(|e| e.to_string())?);
                let mut reader = BufReader::new(stream);
                send(&mut writer, &hello)?;
                let reply = receive(&mut reader)?;
                (Peer::Socket { reader, writer }, reply)
            }
            (None, Some(path)) => {
                let file = File::open(path).map_err(|e| format!("--can-replay {path}: {e}"))?;
                let mut lines = Vec::new();
                for line in BufReader::new(file).lines() {
                    let line = line.map_err(|e| format!("--can-replay {path}: {e}"))?;
                    if !line.trim().is_empty() { lines.push(line) }
                }
                // the recording: our hello, the co-simulator's, then steps and dones
                let (mut dones, mut steps, mut reply) = (VecDeque::new(), VecDeque::new(), None);
                let mut hellos = 0;
                for line in &lines {
                    let j = Json::parse(line).map_err(|e| format!("--can-replay {path}: {e}: {line}"))?;
                    match j.get("op").and_then(Json::str) {
                        Some("hello") => { hellos += 1; if hellos == 2 { reply = Some(j) } }
                        Some("step") => steps.push_back(line.clone()),
                        Some("done") => dones.push_back(j),
                        _ => {}
                    }
                }
                let reply = reply.ok_or_else(|| format!("--can-replay {path}: not a recording (no co-simulator hello)"))?;
                (Peer::Replay { dones, steps }, reply)
            }
            (None, None) => return Err("lock-step needs --cosim HOST:PORT or --can-replay FILE".into()),
        };
        if reply.get("op").and_then(Json::str) != Some("hello") {
            return Err(format!("cosim: expected hello, got {}", reply.text()));
        }
        let period = reply.get("period_ns").and_then(Json::u64).unwrap_or(PERIOD_NS);
        if period == 0 { return Err("cosim: period_ns 0".into()) }
        if let Some(r) = record.as_mut() {
            writeln!(r, "{hello}").and_then(|_| writeln!(r, "{}", reply.text())).map_err(|e| format!("--can-record: {e}"))?;
        }
        Ok(Self { peer, record, period, boundary: now + period, out: Vec::new(), inbox: VecDeque::new(), delivered: 0, dropped: 0, diverged: None, steps: 0, imu: None, imu_samples: 0 })
    }

    /// Where the guest must stop next: the period's end, or an incoming frame's time.
    pub(crate) fn horizon(&self) -> u64 {
        let h = self.inbox.front().map_or(self.boundary, |f| f.0.min(self.boundary));
        // and an IMU sample's time: it reaches the chip when the guest's clock does
        self.imu.as_ref().map_or(h, |s| s.t.min(h))
    }

    /// A frame the board sent at `t` (kept inside the period: a device's clock lags the cores'
    /// by at most a slice).
    pub(crate) fn sent(&mut self, bus: &str, t: u64, f: &CanFrame) {
        let t = t.clamp(self.boundary - self.period + 1, self.boundary);
        self.out.push(frame_json(bus, t, f));
    }

    /// The incoming frames whose time has come.
    pub(crate) fn due(&mut self, now: u64) -> Vec<(String, CanFrame)> {
        let mut v = Vec::new();
        while self.inbox.front().is_some_and(|f| f.0 <= now) {
            let (_, bus, f) = self.inbox.pop_front().unwrap();
            v.push((bus, f));
        }
        v
    }

    /// At (or past) the boundary: exchange the step, as many periods as `now` has passed.
    pub(crate) fn advance(&mut self, now: u64) -> Result<(), String> {
        while now >= self.boundary {
            let t = self.boundary;
            let step = format!(r#"{{"op":"step","t":{t},"out":[{}]}}"#, std::mem::take(&mut self.out).join(","));
            self.steps += 1;
            let done = match &mut self.peer {
                Peer::Socket { reader, writer } => {
                    send(writer, &step)?;
                    receive(reader)?
                }
                Peer::Replay { dones, steps } => {
                    if steps.pop_front().is_none_or(|s| s != step) && self.diverged.is_none() {
                        self.diverged = Some(t);
                        eprintln!("\r[cosim] replay: at t={t} ns the guest sent other frames than in the recording\r");
                    }
                    dones.pop_front().unwrap_or_else(|| Json::parse(&format!(r#"{{"op":"done","t":{t},"in":[]}}"#)).unwrap())
                }
            };
            if done.get("op").and_then(Json::str) != Some("done") {
                return Err(format!("cosim: expected done, got {}", done.text()));
            }
            if let Some(r) = self.record.as_mut() {
                writeln!(r, "{step}").and_then(|_| writeln!(r, "{}", done.text())).map_err(|e| format!("--can-record: {e}"))?;
            }
            if let Some(j) = done.get("imu") {
                let s = parse_imu(j).ok_or_else(|| format!("cosim: bad imu sample {}", j.text()))?;
                // like a frame, a sample can't arrive in the past
                self.imu = Some(ImuSample { t: s.t.max(t), ..s });
                self.imu_samples += 1;
            }
            for f in done.get("in").and_then(Json::array).unwrap_or(&[]) {
                let (at, bus, frame) = parse_frame(f).ok_or_else(|| format!("cosim: bad frame {}", f.text()))?;
                // a frame can't arrive in the past: deliver it now
                self.inbox.push_back((at.max(t), bus, frame));
            }
            self.boundary += self.period;
        }
        Ok(())
    }

    /// The run ends (`now`): say so, and flush the recording.
    pub(crate) fn stop(&mut self, now: u64) {
        let line = format!(r#"{{"op":"stop","t":{now}}}"#);
        if let Peer::Socket { writer, .. } = &mut self.peer { let _ = send(writer, &line); }
        if let Some(r) = self.record.as_mut() { let _ = writeln!(r, "{line}").and_then(|_| r.flush()); }
        eprintln!("[cosim] {} steps of {} ns, {} frames delivered, {} not taken, {} IMU samples{}", self.steps, self.period, self.delivered, self.dropped, self.imu_samples,
            match self.diverged { Some(t) => format!(", replay diverged at t={t} ns"), None if matches!(self.peer, Peer::Replay { .. }) => ", replay identical".into(), None => String::new() });
    }
}

fn send(w: &mut BufWriter<TcpStream>, line: &str) -> Result<(), String> {
    w.write_all(line.as_bytes()).and_then(|_| w.write_all(b"\n")).and_then(|_| w.flush()).map_err(|e| format!("cosim: {e}"))
}

fn receive(r: &mut BufReader<TcpStream>) -> Result<Json, String> {
    let mut line = String::new();
    if r.read_line(&mut line).map_err(|e| format!("cosim: {e}"))? == 0 {
        return Err("cosim: the co-simulator closed the connection".into());
    }
    Json::parse(line.trim()).map_err(|e| format!("cosim: {e}: {}", line.trim()))
}

pub(crate) fn frame_json(bus: &str, t: u64, f: &CanFrame) -> String {
    let mut s = format!(r#"{{"bus":{},"t":{t},"id":{}"#, quote(bus), f.id);
    for (name, on) in [("ext", f.extended), ("rtr", f.rtr), ("fd", f.fd), ("brs", f.brs)] {
        if on { s += &format!(r#","{name}":true"#) }
    }
    s += r#","data":""#;
    for b in &f.data { s += &format!("{b:02x}") }
    s + "\"}"
}

fn parse_frame(j: &Json) -> Option<(u64, String, CanFrame)> {
    let flag = |k| j.get(k).and_then(Json::bool).unwrap_or(false);
    let hex = j.get("data").and_then(Json::str).unwrap_or("");
    if hex.len() % 2 != 0 { return None }
    let data = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect::<Option<Vec<u8>>>()?;
    let f = CanFrame { id: j.get("id")?.u64()? as u32, extended: flag("ext"), rtr: flag("rtr"), fd: flag("fd"), brs: flag("brs"), data };
    Some((j.get("t")?.u64()?, j.get("bus")?.str()?.to_owned(), f))
}

fn quote(s: &str) -> String {
    let mut q = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => q += "\\\"",
            '\\' => q += "\\\\",
            c if (c as u32) < 0x20 => q += &format!("\\u{:04x}", c as u32),
            c => q.push(c),
        }
    }
    q + "\""
}

/// Just enough JSON for the protocol's lines.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    /// integers stay exact (times are nanoseconds)
    Int(i128),
    Float(f64),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>, String),
}

impl Json {
    pub(crate) fn parse(s: &str) -> Result<Json, String> {
        let b = s.as_bytes();
        let mut i = 0;
        let v = Self::value(b, &mut i)?;
        Self::ws(b, &mut i);
        if i != b.len() { return Err(format!("JSON: trailing text at {i}")) }
        // keep an object's own text, to record it as it came
        Ok(match v { Json::Object(fields, _) => Json::Object(fields, s.to_owned()), v => v })
    }
    fn ws(b: &[u8], i: &mut usize) {
        while *i < b.len() && b[*i].is_ascii_whitespace() { *i += 1 }
    }
    fn value(b: &[u8], i: &mut usize) -> Result<Json, String> {
        Self::ws(b, i);
        let err = |i: usize| format!("JSON: unexpected input at {i}");
        match b.get(*i) {
            Some(b'{') => {
                *i += 1;
                let mut fields = Vec::new();
                Self::ws(b, i);
                if b.get(*i) == Some(&b'}') { *i += 1; return Ok(Json::Object(fields, String::new())) }
                loop {
                    Self::ws(b, i);
                    let Json::Str(k) = Self::value(b, i)? else { return Err(err(*i)) };
                    Self::ws(b, i);
                    if b.get(*i) != Some(&b':') { return Err(err(*i)) }
                    *i += 1;
                    fields.push((k, Self::value(b, i)?));
                    Self::ws(b, i);
                    match b.get(*i) {
                        Some(b',') => *i += 1,
                        Some(b'}') => { *i += 1; return Ok(Json::Object(fields, String::new())) }
                        _ => return Err(err(*i)),
                    }
                }
            }
            Some(b'[') => {
                *i += 1;
                let mut items = Vec::new();
                Self::ws(b, i);
                if b.get(*i) == Some(&b']') { *i += 1; return Ok(Json::Array(items)) }
                loop {
                    items.push(Self::value(b, i)?);
                    Self::ws(b, i);
                    match b.get(*i) {
                        Some(b',') => *i += 1,
                        Some(b']') => { *i += 1; return Ok(Json::Array(items)) }
                        _ => return Err(err(*i)),
                    }
                }
            }
            Some(b'"') => {
                *i += 1;
                let mut s = String::new();
                loop {
                    let c = *b.get(*i).ok_or("JSON: unterminated string")?;
                    *i += 1;
                    match c {
                        b'"' => return Ok(Json::Str(s)),
                        b'\\' => {
                            let e = *b.get(*i).ok_or("JSON: unterminated string")?;
                            *i += 1;
                            match e {
                                b'n' => s.push('\n'), b't' => s.push('\t'), b'r' => s.push('\r'), b'b' => s.push('\u{8}'), b'f' => s.push('\u{c}'),
                                b'u' => {
                                    let h = std::str::from_utf8(b.get(*i..*i + 4).ok_or("JSON: bad escape")?).map_err(|_| "JSON: bad escape")?;
                                    *i += 4;
                                    s.push(char::from_u32(u32::from_str_radix(h, 16).map_err(|_| "JSON: bad escape")?).unwrap_or('\u{fffd}'));
                                }
                                c => s.push(c as char),
                            }
                        }
                        _ => {
                            // a UTF-8 sequence as it is
                            let start = *i - 1;
                            while *i < b.len() && b[*i] & 0xc0 == 0x80 { *i += 1 }
                            s.push_str(std::str::from_utf8(&b[start..*i]).map_err(|_| "JSON: bad UTF-8")?);
                        }
                    }
                }
            }
            Some(b't') if b[*i..].starts_with(b"true") => { *i += 4; Ok(Json::Bool(true)) }
            Some(b'f') if b[*i..].starts_with(b"false") => { *i += 5; Ok(Json::Bool(false)) }
            Some(b'n') if b[*i..].starts_with(b"null") => { *i += 4; Ok(Json::Null) }
            Some(c) if *c == b'-' || c.is_ascii_digit() => {
                let start = *i;
                while *i < b.len() && (b[*i].is_ascii_digit() || b"+-.eE".contains(&b[*i])) { *i += 1 }
                let t = std::str::from_utf8(&b[start..*i]).unwrap();
                t.parse::<i128>().map(Json::Int).or_else(|_| t.parse::<f64>().map(Json::Float)).map_err(|_| err(start))
            }
            _ => Err(err(*i)),
        }
    }
    pub(crate) fn get(&self, key: &str) -> Option<&Json> {
        match self { Json::Object(f, _) => f.iter().find(|(k, _)| k == key).map(|(_, v)| v), _ => None }
    }
    pub(crate) fn str(&self) -> Option<&str> {
        match self { Json::Str(s) => Some(s), _ => None }
    }
    pub(crate) fn u64(&self) -> Option<u64> {
        match self { Json::Int(n) => u64::try_from(*n).ok(), Json::Float(f) if *f >= 0.0 && f.fract() == 0.0 => Some(*f as u64), _ => None }
    }
    pub(crate) fn f64(&self) -> Option<f64> {
        match self { Json::Int(n) => Some(*n as f64), Json::Float(f) => Some(*f), _ => None }
    }
    pub(crate) fn bool(&self) -> Option<bool> {
        match self { Json::Bool(b) => Some(*b), _ => None }
    }
    pub(crate) fn array(&self) -> Option<&[Json]> {
        match self { Json::Array(a) => Some(a), _ => None }
    }
    /// An object as it came (others: a short form, for messages).
    pub(crate) fn text(&self) -> String {
        match self { Json::Object(_, s) if !s.is_empty() => s.clone(), other => format!("{other:?}") }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn imu_samples_parse() {
        let j = Json::parse(r#"{"op":"done","t":2000000,"in":[],"imu":{"t":2000000,"gyro":[0.1,-0.25,0],"accel":[0.0,0.5,9.81],"temp":25.5}}"#).unwrap();
        let s = parse_imu(j.get("imu").unwrap()).unwrap();
        assert_eq!(s, ImuSample { t: 2_000_000, gyro: [0.1, -0.25, 0.0], accel: [0.0, 0.5, 9.81], temp: 25.5 });
        assert!(parse_imu(&Json::parse(r#"{"t":1,"gyro":[1,2],"accel":[0,0,9.8]}"#).unwrap()).is_none(), "a 2-vector is refused");
    }

    #[test]
    fn json_reads_the_protocol() {
        let j = Json::parse(r#"{"op":"done","t":1000000,"in":[{"bus":"can_left_leg","t":1500000,"id":1,"ext":false,"data":"aabb"}], "x": [1.5, null, "é\n"]}"#).unwrap();
        assert_eq!(j.get("op").and_then(Json::str), Some("done"));
        assert_eq!(j.get("t").and_then(Json::u64), Some(1_000_000));
        let f = &j.get("in").unwrap().array().unwrap()[0];
        assert_eq!(parse_frame(f), Some((1_500_000, "can_left_leg".into(), CanFrame::new(1, false, &[0xaa, 0xbb]))));
        assert_eq!(j.get("x").unwrap().array().unwrap()[2], Json::Str("é\n".into()));
        // (an open brace alone, built: a lone one in the source would upset snap_skips' scanner)
        let open = char::from(0x7b).to_string();
        for bad in [open.as_str(), r#"{"a":}"#, "[1,]", r#"{"a":1} x"#, r#""abc"#] { assert!(Json::parse(bad).is_err(), "{bad}") }
    }

    #[test]
    fn frames_round_trip_as_json() {
        let f = CanFrame { id: 0x1234_5678, extended: true, rtr: false, fd: true, brs: true, data: vec![1, 2, 0xff] };
        let s = frame_json("can_bms", 42, &f);
        assert_eq!(s, r#"{"bus":"can_bms","t":42,"id":305419896,"ext":true,"fd":true,"brs":true,"data":"0102ff"}"#);
        assert_eq!(parse_frame(&Json::parse(&s).unwrap()), Some((42, "can_bms".into(), f)));
    }

    /// A co-simulator that answers every step with an echo of its frames 0.5 ms later.
    fn echo_server() -> (String, std::thread::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            let mut seen = Vec::new();
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap() == 0 { break }
                seen.push(line.trim().to_owned());
                let j = Json::parse(line.trim()).unwrap();
                let reply = match j.get("op").and_then(Json::str).unwrap() {
                    "hello" => r#"{"v":1,"op":"hello","period_ns":1000000}"#.to_owned(),
                    "step" => {
                        let t = j.get("t").and_then(Json::u64).unwrap();
                        let echoes: Vec<String> = j.get("out").unwrap().array().unwrap().iter().map(|f| {
                            let (ft, bus, frame) = parse_frame(f).unwrap();
                            frame_json(&bus, (ft + 500_000).max(t), &frame)
                        }).collect();
                        format!(r#"{{"op":"done","t":{t},"in":[{}]}}"#, echoes.join(","))
                    }
                    _ => break,
                };
                writeln!(w, "{reply}").unwrap();
            }
            seen
        });
        (addr, h)
    }

    /// An IMU sample later in the period is a stop for the guest: it reaches the chip when the
    /// guest's clock gets there, not at the exchange.
    #[test]
    fn an_imu_sample_is_due_at_its_time() {
        let rec = std::env::temp_dir().join(format!("cosim-imu-test-{}.ndjson", std::process::id()));
        let lines = [
            r#"{"v":1,"op":"hello","node":"test","time_unit":"ns","period_ns":1000000,"t":0,"buses":["a"],"imu":"i2c7"}"#,
            r#"{"v":1,"op":"hello","period_ns":1000000}"#,
            r#"{"op":"step","t":1000000,"out":[]}"#,
            r#"{"op":"done","t":1000000,"in":[],"imu":{"t":1500000,"gyro":[0,0,0],"accel":[0,0,9.81],"temp":25}}"#,
        ];
        std::fs::write(&rec, lines.join("\n") + "\n").unwrap();
        let mut c = Cosim::start(None, None, Some(rec.to_str().unwrap()), "test", &["a"], Some("i2c7"), 0).unwrap();
        c.advance(1_000_000).unwrap();
        assert_eq!(c.horizon(), 1_500_000);
        assert_eq!(c.imu.as_ref().map(|s| s.t), Some(1_500_000));
        std::fs::remove_file(rec).unwrap();
    }

    #[test]
    fn lock_step_with_a_socket_records_and_replays() {
        let (addr, server) = echo_server();
        let rec = std::env::temp_dir().join(format!("cosim-test-{}.ndjson", std::process::id()));
        let rec = rec.to_str().unwrap();
        let mut c = Cosim::start(Some(&addr), Some(rec), None, "test", &["a", "b"], None, 0).unwrap();
        assert_eq!(c.horizon(), 1_000_000);
        let f = CanFrame::new(0x17, false, &[1, 2]);
        c.sent("b", 700_000, &f);
        c.advance(1_000_000).unwrap();
        // the echo arrives at 1.2 ms: the guest must stop there
        assert_eq!(c.horizon(), 1_200_000);
        assert!(c.due(1_199_999).is_empty());
        assert_eq!(c.due(1_200_000), vec![("b".to_owned(), f.clone())]);
        // two periods passed at once (an idle guest): two steps
        c.advance(3_000_000).unwrap();
        assert_eq!(c.horizon(), 4_000_000);
        c.stop(3_000_000);
        drop(c);
        let seen = server.join().unwrap();
        assert!(seen[0].starts_with(r#"{"v":1,"op":"hello","node":"test","time_unit":"ns","period_ns":1000000,"t":0,"buses":["a","b"]}"#));
        assert_eq!(seen[1], r#"{"op":"step","t":1000000,"out":[{"bus":"b","t":700000,"id":23,"data":"0102"}]}"#);
        assert_eq!(&seen[2..], [r#"{"op":"step","t":2000000,"out":[]}"#, r#"{"op":"step","t":3000000,"out":[]}"#, r#"{"op":"stop","t":3000000}"#]);
        // the replay delivers the same frame, and sees the same steps
        let mut r = Cosim::start(None, None, Some(rec), "test", &["a", "b"], None, 0).unwrap();
        r.sent("b", 700_000, &f);
        r.advance(1_000_000).unwrap();
        assert_eq!(r.due(1_200_000).len(), 1);
        r.advance(3_000_000).unwrap();
        assert_eq!(r.diverged, None);
        // another frame than recorded: a divergence
        let mut r = Cosim::start(None, None, Some(rec), "test", &["a", "b"], None, 0).unwrap();
        r.sent("b", 700_000, &CanFrame::new(0x18, false, &[]));
        r.advance(1_000_000).unwrap();
        assert_eq!(r.diverged, Some(1_000_000));
        std::fs::remove_file(rec).unwrap();
    }
}
