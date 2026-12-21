//! The Asimov 1 humanoid's head computer (`--board asimov-head`): a Raspberry Pi 5 with the
//! robot's HAT and head board on it (asimov-1 `hwmap.py` and the head board's PCB, as the
//! asimov-twin plan's "Head" section has them):
//!
//! - the HAT's button on GPIO4, active low, with a 2.2 kΩ pull-up on the HAT (430 Ω in series
//!   to the pin): released, the line reads high whatever the pad's own pull;
//! - its green LED on GPIO17, active high;
//! - its buzzer on GPIO27, a GSD9605YB magnetic transducer rated at 2.8 kHz: a steady level is
//!   silent, the software has to toggle the line. The model reports a tone (its frequency) while
//!   the line toggles, and silence when it stops (`ToneDetector`);
//! - the head board's TI PCM2900C USB audio codec on the RP1's second USB host (where the plain
//!   `pi5` board has its tablet): `emu_core::usb::Audio::pcm2900c`.
//!
//! The HAT's red LED is the TPS26631 eFuse's fault output, not visible to software: not modelled.
//! What the guest does to the HAT's lines comes out as `HatEvent`s, stamped with virtual time.
use crate::rp1::gpio::Gpio;

pub const BUTTON: usize = 4;
pub const LED: usize = 17;
pub const BUZZER: usize = 27;

/// The HAT's lines and their names.
pub const PINS: [(usize, &str); 3] = [(BUTTON, "button"), (LED, "led"), (BUZZER, "buzzer")];

/// What happened on a HAT line, at `t` (ns of virtual time).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HatEvent {
    pub t: u64,
    pub pin: usize,
    pub name: &'static str,
    pub change: Change,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// the line's level (what the LED or the buzzer sees, what the button pulls it to)
    Level(bool),
    /// the line toggles at this many Hz (a tone on the buzzer); 0: it stopped
    Tone(u32),
}

/// A line toggling at an audible rate is a tone: three full periods (rising edge to rising edge)
/// within `WINDOW` of each other start one; no edge for `WINDOW` ends it. While a tone sounds
/// its edges are not reported one by one; its frequency is the mean of up to its last eight
/// periods, and a change of more than 5 % is reported, at most once every `WINDOW` (with a thread
/// per core the guest's toggling follows the host's clock and jitters with the host's load: the
/// estimate would otherwise change on almost every edge).
#[derive(Clone, Debug, Default)]
pub struct ToneDetector {
    /// the last rising edges (ns), newest last
    rises: Vec<u64>,
    last_edge: u64,
    /// the tone sounding (Hz), if any, and when it was last reported
    pub hz: Option<u32>,
    reported: u64,
}

/// Edges further apart than this are not a tone (20 Hz).
const WINDOW: u64 = 50_000_000;
/// rising edges kept for the estimate (eight periods)
const RISES: usize = 9;

impl ToneDetector {
    /// An edge at `t`; Some: the tone started or changed (Hz).
    fn edge(&mut self, t: u64, rising: bool) -> Option<u32> {
        self.last_edge = t;
        if !rising { return None; }
        self.rises.retain(|&r| t.saturating_sub(r) <= WINDOW);
        self.rises.push(t);
        if self.rises.len() > RISES { self.rises.remove(0); }
        let n = self.rises.len() - 1;
        if n < 3 { return None; }
        let period = self.rises[n].saturating_sub(self.rises[0]) / n as u64;
        let hz = (1_000_000_000 + period / 2).checked_div(period)? as u32;
        match self.hz {
            Some(old) if (hz as i64 - old as i64).unsigned_abs() * 20 <= old as u64 || t.saturating_sub(self.reported) < WINDOW => None,
            _ => { self.hz = Some(hz); self.reported = t; Some(hz) }
        }
    }

    /// Time moved to `now`: Some(t) if the tone stopped, at the time of its last edge.
    fn quiet(&mut self, now: u64) -> Option<u64> {
        if self.hz.is_some() && now.saturating_sub(self.last_edge) > WINDOW {
            self.hz = None;
            self.rises.clear();
            return Some(self.last_edge);
        }
        None
    }

    pub fn sounding(&self) -> bool { self.hz.is_some() }

    /// When silence would end the tone sounding now (ns).
    pub fn deadline(&self) -> Option<u64> { self.hz.map(|_| self.last_edge + WINDOW + 1) }
}

/// The HAT: watches its lines on the RP1's GPIO.
#[derive(Clone, Debug, Default)]
pub struct Hat {
    /// the levels last seen
    level: [bool; 3],
    seen: bool,
    pub buzzer: ToneDetector,
    pub events: Vec<HatEvent>,
}

impl Hat {
    pub fn new() -> Self { Self::default() }

    /// The HAT's pull-up on the button's line: released, it reads high.
    pub fn wire(gpio: &mut Gpio) { gpio.set_input(BUTTON, Some(true)); }

    /// The button pressed (pulls GPIO4 low) or released (the pull-up).
    pub fn press(gpio: &mut Gpio, down: bool) { gpio.set_input(BUTTON, Some(!down)); }

    /// Look at the lines at virtual time `now`: what changed becomes events.
    pub fn observe(&mut self, now: u64, gpio: &Gpio) {
        for (k, &(pin, name)) in PINS.iter().enumerate() {
            let l = gpio.pad_level(pin);
            if self.seen && l == self.level[k] { continue; }
            let first = !self.seen;
            self.level[k] = l;
            if pin == BUZZER && !first {
                if let Some(hz) = self.buzzer.edge(now, l) {
                    self.events.push(HatEvent { t: now, pin, name, change: Change::Tone(hz) });
                }
                if self.buzzer.sounding() { continue; }
            }
            // the levels at the start are a baseline, not a change (the button's pull-up)
            if !first { self.events.push(HatEvent { t: now, pin, name, change: Change::Level(l) }); }
        }
        self.seen = true;
        if let Some(t) = self.buzzer.quiet(now) {
            self.events.push(HatEvent { t, pin: BUZZER, name: "buzzer", change: Change::Tone(0) });
            // where the line was left
            let l = self.level[2];
            self.events.push(HatEvent { t, pin: BUZZER, name: "buzzer", change: Change::Level(l) });
        }
    }

    pub fn take_events(&mut self) -> Vec<HatEvent> { std::mem::take(&mut self.events) }
}

emu_core::snap_struct!(ToneDetector { rises, last_edge, hz, reported });

/// The levels last seen, the buzzer's tone and the events not yet taken.
impl emu_core::snap::Snap for Hat {
    fn save(&self, w: &mut emu_core::snap::W) {
        let Self { level, seen, buzzer, events } = self;
        level.save(w); seen.save(w); buzzer.save(w);
        w.u32(events.len() as u32);
        for e in events {
            w.u64(e.t); w.u8(e.pin as u8);
            match e.change { Change::Level(l) => { w.u8(0); w.u32(l as u32) } Change::Tone(hz) => { w.u8(1); w.u32(hz) } }
        }
    }
    fn load(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        let Self { level, seen, buzzer, events } = self;
        level.load(r)?; seen.load(r)?; buzzer.load(r)?;
        events.clear();
        for _ in 0..r.u32()? {
            let (t, pin) = (r.u64()?, r.u8()? as usize);
            let name = PINS.iter().find(|p| p.0 == pin).map(|p| p.1).ok_or_else(|| emu_core::snap::SnapError(format!("a HAT event on GPIO{pin}")))?;
            let change = match (r.u8()?, r.u32()?) { (0, l) => Change::Level(l != 0), (_, hz) => Change::Tone(hz) };
            events.push(HatEvent { t, pin, name, change });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SET: u64 = 0x2000;
    const CLR: u64 = 0x3000;
    const RIO: u64 = 0x10000;

    fn output(g: &mut Gpio, pin: usize) {
        g.write(pin as u64 * 8 + 4, 5); // FUNCSEL: GPIO
        g.write(RIO + SET + 4, 1 << pin);
    }

    /// The LED's level changes are events; the button reads high released (the pull-up beats
    /// the pad's pull-down) and low pressed.
    #[test]
    fn led_and_button() {
        let (mut g, mut h) = (Gpio::new(), Hat::new());
        Hat::wire(&mut g);
        h.observe(0, &g);
        assert!(h.take_events().is_empty(), "the starting levels are no change");
        assert_eq!(g.read(RIO + 8) >> BUTTON & 1, 1, "released: high");
        output(&mut g, LED);
        g.write(RIO + SET, 1 << LED);
        h.observe(1_000, &g);
        g.write(RIO + CLR, 1 << LED);
        h.observe(2_000, &g);
        Hat::press(&mut g, true);
        h.observe(3_000, &g);
        assert_eq!(g.read(RIO + 8) >> BUTTON & 1, 0, "pressed: low");
        let ev: Vec<(u64, &str, Change)> = h.take_events().into_iter().map(|e| (e.t, e.name, e.change)).collect();
        assert_eq!(ev, [(1_000, "led", Change::Level(true)), (2_000, "led", Change::Level(false)), (3_000, "button", Change::Level(false))]);
    }

    /// The buzzer toggled at 2.8 kHz: a few level changes, then one tone event; silence after
    /// 50 ms without an edge, with the level it was left at.
    #[test]
    fn a_toggled_buzzer_is_a_tone() {
        let (mut g, mut h) = (Gpio::new(), Hat::new());
        h.observe(0, &g);
        output(&mut g, BUZZER);
        let half = 1_000_000_000 / 2800 / 2;
        let mut t = 1_000_000;
        for k in 0..2800 {
            g.write(RIO + if k % 2 == 0 { SET } else { CLR }, 1 << BUZZER);
            h.observe(t, &g);
            t += half;
        }
        let ev = h.take_events();
        let tones: Vec<Change> = ev.iter().map(|e| e.change).filter(|c| matches!(c, Change::Tone(_))).collect();
        assert_eq!(tones.len(), 1, "{ev:?}");
        assert!(matches!(tones[0], Change::Tone(hz) if (2790..=2810).contains(&hz)), "{tones:?}");
        assert!(ev.len() < 10, "edges are not reported one by one while it sounds: {}", ev.len());
        h.observe(t + 10_000_000, &g);
        assert!(h.take_events().is_empty());
        h.observe(t + 60_000_000, &g);
        let ev: Vec<Change> = h.take_events().into_iter().map(|e| e.change).collect();
        assert_eq!(ev, [Change::Tone(0), Change::Level(false)]);
        // a steady level again is a level
        g.write(RIO + SET, 1 << BUZZER);
        h.observe(t + 70_000_000, &g);
        assert_eq!(h.take_events()[0].change, Change::Level(true));
    }

    /// A toggle whose half periods jitter between 150 and 450 us (a guest on a loaded host with a
    /// thread per core) for 0.3 s: a handful of tone events (at most one per 50 ms after the
    /// first), not one per edge.
    #[test]
    fn a_jittery_tone_is_reported_at_most_every_50_ms() {
        let (mut g, mut h) = (Gpio::new(), Hat::new());
        h.observe(0, &g);
        output(&mut g, BUZZER);
        let (mut t, mut x) = (1_000_000u64, 12345u64);
        for k in 0..1000 {
            g.write(RIO + if k % 2 == 0 { SET } else { CLR }, 1 << BUZZER);
            h.observe(t, &g);
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            t += 150_000 + (x >> 33) % 300_000;
        }
        let tones: Vec<(u64, u32)> = h.take_events().into_iter().filter_map(|e| match e.change { Change::Tone(hz) => Some((e.t, hz)), _ => None }).collect();
        assert!((2..=8).contains(&tones.len()), "{tones:?}");
        assert!(tones.windows(2).all(|w| w[1].0 - w[0].0 >= 50_000_000), "{tones:?}");
        assert!(tones.iter().all(|&(_, hz)| (1_000..=2_500).contains(&hz)), "{tones:?}");
    }
}
