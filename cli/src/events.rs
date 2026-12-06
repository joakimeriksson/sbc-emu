//! `--events FILE`: what a serial board's run shows, as NDJSON stamped with the guest's own
//! clock, for tools that line the run up with other simulators (the event shape of the Agent
//! Simulation Protocol, github.com/joakimeriksson/agent-sim-protocol, `events.ndjson`).
//!
//! One object per line, fields `type`, `t` (guest nanoseconds), `node` (always 1) and `seq`
//! (0, 1, 2, ...), then:
//! - `log`: a console line (`line`, without its line ending, invalid UTF-8 replaced),
//!   stamped when the run loop collected it, at most one 1M-instruction slice after the
//!   guest wrote it;
//! - `script`: a `--script` step completed (`step`, the step's text);
//! - `reset`: the machine was made afresh (guest reset or the script's `reset`);
//! - `gpio`: a line the board watches changed (the Asimov 1 head's LED, buzzer and button):
//!   `pin` (`GPIO17`), `name` (`led`), and `level` (0 or 1) or `tone_hz` (a toggling line's
//!   frequency, 0 when it stops), stamped with the time of the change.
//!
//! `t` never decreases: after a reset the new machine's clock continues from where the old one
//! stopped. A line still open at the end of the run is written as it is.
use std::fs::File;
use std::io::{BufWriter, Write};

pub(crate) struct Events {
    out: BufWriter<File>,
    seq: u64,
    /// added to the machine's clock: what earlier machines of this run had reached
    base: u64,
    last: u64,
    line: Vec<u8>,
}

impl Events {
    pub(crate) fn create(path: &str) -> Result<Self, String> {
        let file = File::create(path).map_err(|e| format!("--events {path}: {e}"))?;
        Ok(Self { out: BufWriter::new(file), seq: 0, base: 0, last: 0, line: Vec::new() })
    }

    /// Console bytes the guest wrote, collected at machine time `now`.
    pub(crate) fn serial(&mut self, now: u64, bytes: &[u8]) -> std::io::Result<()> {
        for &b in bytes {
            if b == b'\n' {
                let line = std::mem::take(&mut self.line);
                self.log(now, &line)?;
            } else {
                self.line.push(b);
            }
        }
        Ok(())
    }

    pub(crate) fn script(&mut self, now: u64, step: &str) -> std::io::Result<()> {
        self.emit(now, "script", Some(("step", step)))
    }

    /// A watched GPIO line changed (at the event's own time): `pin`, `name`, and `level` (0 or 1)
    /// or `tone_hz` (0: the tone stopped).
    pub(crate) fn gpio(&mut self, ev: &crate::serial_board::GpioEvent) -> std::io::Result<()> {
        let t = self.stamp(ev.t);
        let (key, value) = match ev.change {
            crate::serial_board::GpioChange::Level(l) => ("level", l as u32),
            crate::serial_board::GpioChange::Tone(hz) => ("tone_hz", hz),
        };
        writeln!(self.out, "{{\"type\":\"gpio\",\"t\":{t},\"node\":1,\"seq\":{},\"pin\":\"{}\",\"name\":\"{}\",\"{key}\":{value}}}",
                 self.seq, escape(&ev.pin), escape(ev.name))?;
        self.seq += 1;
        Ok(())
    }

    /// The machine was made afresh; `now` is the old machine's clock at the end.
    pub(crate) fn reset(&mut self, now: u64) -> std::io::Result<()> {
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() {
            self.log(now, &line)?;
        }
        self.base = self.stamp(now);
        self.emit(0, "reset", None)
    }

    /// The end of the run: the open line, and everything to disk.
    pub(crate) fn finish(&mut self, now: u64) -> std::io::Result<()> {
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() {
            self.log(now, &line)?;
        }
        self.out.flush()
    }

    fn log(&mut self, now: u64, line: &[u8]) -> std::io::Result<()> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        self.emit(now, "log", Some(("line", &String::from_utf8_lossy(line))))
    }

    fn stamp(&mut self, now: u64) -> u64 {
        self.last = self.last.max(self.base.saturating_add(now));
        self.last
    }

    fn emit(&mut self, now: u64, kind: &str, field: Option<(&str, &str)>) -> std::io::Result<()> {
        let t = self.stamp(now);
        write!(self.out, "{{\"type\":\"{kind}\",\"t\":{t},\"node\":1,\"seq\":{}", self.seq)?;
        if let Some((name, text)) = field {
            write!(self.out, ",\"{name}\":\"{}\"", escape(text))?;
        }
        self.seq += 1;
        writeln!(self.out, "}}")
    }
}

/// A JSON string's contents.
fn escape(text: &str) -> String {
    let mut s = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            '\n' => s.push_str("\\n"),
            '\r' => s.push_str("\\r"),
            '\t' => s.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => s.push_str(&format!("\\u{:04x}", c as u32)),
            c => s.push(c),
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(f: impl FnOnce(&mut Events) -> std::io::Result<()>) -> Vec<String> {
        let path = std::env::temp_dir().join(format!("sbc-emu-events-{}-{:?}.ndjson", std::process::id(), std::thread::current().id()));
        let path = path.to_str().unwrap();
        let mut e = Events::create(path).unwrap();
        f(&mut e).unwrap();
        drop(e);
        let text = std::fs::read_to_string(path).unwrap();
        std::fs::remove_file(path).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    #[test]
    fn lines_are_split_stamped_and_escaped() {
        let out = written(|e| {
            e.serial(10, b"Linux version\r\nlog")?;
            e.serial(25, b"in: \"root\"\t\x1b\xff\n")?;
            e.script(30, "wait-serial login:")?;
            e.finish(40)
        });
        assert_eq!(out, [
            r#"{"type":"log","t":10,"node":1,"seq":0,"line":"Linux version"}"#,
            r#"{"type":"log","t":25,"node":1,"seq":1,"line":"login: \"root\"\t\u001b�"}"#,
            r#"{"type":"script","t":30,"node":1,"seq":2,"step":"wait-serial login:"}"#,
        ]);
    }

    #[test]
    fn a_reset_keeps_time_running_forward_and_closes_the_open_line() {
        let out = written(|e| {
            e.serial(1_000, b"before\nhalf a li")?;
            e.reset(5_000)?;          // the old machine reached 5 us
            e.serial(200, b"after\n")?; // the new machine's clock starts again at 0
            e.finish(300)?;
            Ok(())
        });
        assert_eq!(out, [
            r#"{"type":"log","t":1000,"node":1,"seq":0,"line":"before"}"#,
            r#"{"type":"log","t":5000,"node":1,"seq":1,"line":"half a li"}"#,
            r#"{"type":"reset","t":5000,"node":1,"seq":2}"#,
            r#"{"type":"log","t":5200,"node":1,"seq":3,"line":"after"}"#,
        ]);
    }

    #[test]
    fn time_never_decreases_even_if_the_clock_does() {
        let out = written(|e| {
            e.serial(500, b"a\n")?;
            e.serial(400, b"b\n")?;
            e.finish(0)
        });
        assert!(out[1].contains(r#""t":500"#), "{out:?}");
    }
    #[test]
    fn gpio_changes_carry_the_pin_and_the_level_or_tone() {
        use crate::serial_board::{GpioChange, GpioEvent};
        let out = written(|e| {
            e.gpio(&GpioEvent { t: 1_000, pin: "GPIO17".into(), name: "led", change: GpioChange::Level(true) })?;
            e.gpio(&GpioEvent { t: 2_000, pin: "GPIO27".into(), name: "buzzer", change: GpioChange::Tone(2800) })?;
            e.finish(3_000)
        });
        assert_eq!(out, [
            r#"{"type":"gpio","t":1000,"node":1,"seq":0,"pin":"GPIO17","name":"led","level":1}"#,
            r#"{"type":"gpio","t":2000,"node":1,"seq":1,"pin":"GPIO27","name":"buzzer","tone_hz":2800}"#,
        ]);
    }
}
