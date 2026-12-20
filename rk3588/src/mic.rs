//! A microphone's sound from outside the machine. duck-sim sends what the duck's microphones hear
//! (mono, 16-bit, at its own rate) on the camera-feed link (`camera_feed`, a `DKAF` chunk); a
//! receive FIFO recording from it takes one sample per frame at the rate the guest programmed,
//! resampled linearly. Nothing to take is silence, never a stall: the guest's clock is the one
//! that counts, and the sender's wall clock runs a little apart from it.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// The most the buffer holds (seconds of the sender's rate): past it the oldest sound goes, so a
/// guest that stopped recording, or runs slow, hears the room as it is now rather than a backlog.
const MAX_LAG_S: f64 = 0.25;

#[derive(Default)]
pub struct MicBuf {
    /// The sender's sample rate (Hz); 0 until it has sent something.
    pub rate: u32,
    buf: VecDeque<i16>,
    /// How far between `buf[0]` and `buf[1]` the next output sample falls.
    phase: f64,
    pub received: u64,
    pub dropped: u64,
    pub taken: u64,
    pub silent: u64,
}

pub type Mic = Arc<Mutex<MicBuf>>;

impl MicBuf {
    /// Samples from the sender at `rate` Hz.
    pub fn push(&mut self, rate: u32, samples: &[i16]) {
        if rate != self.rate {
            self.rate = rate;
            self.buf.clear();
            self.phase = 0.0;
        }
        self.received += samples.len() as u64;
        self.buf.extend(samples.iter().copied());
        let max = (f64::from(rate.max(1)) * MAX_LAG_S) as usize;
        if self.buf.len() > max {
            let n = self.buf.len() - max;
            self.buf.drain(..n);
            self.dropped += n as u64;
        }
    }

    /// The next `n` samples at `out_rate` Hz, appended to `out`.
    pub fn take(&mut self, out_rate: u32, n: usize, out: &mut Vec<i16>) {
        let step = if out_rate == 0 || self.rate == 0 { 1.0 } else { f64::from(self.rate) / f64::from(out_rate) };
        for _ in 0..n {
            let (Some(&a), b) = (self.buf.front(), self.buf.get(1).copied()) else {
                out.push(0);
                self.silent += 1;
                continue;
            };
            let s = match b {
                Some(b) => f64::from(a) + (f64::from(b) - f64::from(a)) * self.phase,
                None => f64::from(a),
            };
            out.push(s.round() as i16);
            self.taken += 1;
            self.phase += step;
            while self.phase >= 1.0 && !self.buf.is_empty() {
                self.buf.pop_front();
                self.phase -= 1.0;
            }
        }
    }

    pub fn report(&self) -> String {
        format!("mic: {} samples in at {} Hz, {} recorded, {} silent (nothing sent yet or behind), {} dropped (backlog)",
            self.received, self.rate, self.taken, self.silent, self.dropped)
    }
}

/// `n` samples for a FIFO at `rate` Hz: from the microphone when there is one, else silence.
pub fn samples(mic: Option<&Mic>, rate: u32, n: usize) -> Vec<i16> {
    let mut out = Vec::with_capacity(n);
    match mic.and_then(|m| m.lock().ok()) {
        Some(mut m) => m.take(rate, n, &mut out),
        None => out.resize(n, 0),
    }
    out
}

/// A sample as a FIFO word of a `bits`-wide format: LSB-aligned, the way Linux's S16/S24/S32
/// frames sit in the 32-bit words the DMA moves.
pub fn word(s: i16, bits: u32) -> u32 {
    let bits = bits.clamp(16, 32);
    let v = (i32::from(s) << (bits - 16)) as u32;
    if bits == 32 { v } else { v & ((1u32 << bits) - 1) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 16 kHz in and 16 kHz out is the same samples; 48 kHz out repeats each three times over
    /// (linearly between them); nothing in is silence and counted.
    #[test]
    fn resamples_and_goes_silent_when_empty() {
        let mut m = MicBuf::default();
        m.push(16_000, &[0, 300, 600, 900]);
        let mut out = Vec::new();
        m.take(16_000, 3, &mut out);
        assert_eq!(out, [0, 300, 600]);
        let mut m = MicBuf::default();
        m.push(16_000, &[0, 300, 600]);
        let mut out = Vec::new();
        m.take(48_000, 6, &mut out);
        assert_eq!(out, [0, 100, 200, 300, 400, 500]);
        let mut out = Vec::new();
        m.take(48_000, 4, &mut out);
        assert_eq!(out[..1], [600]);
        assert!(m.silent >= 1);
    }

    /// A backlog past a quarter second loses its oldest sound.
    #[test]
    fn a_backlog_keeps_the_newest() {
        let mut m = MicBuf::default();
        let chunk: Vec<i16> = (0..8000).map(|i| i as i16).collect();
        m.push(16_000, &chunk);
        assert_eq!(m.dropped, 4000);
        let mut out = Vec::new();
        m.take(16_000, 1, &mut out);
        assert_eq!(out, [4000]);
    }

    #[test]
    fn words_are_lsb_aligned() {
        assert_eq!(word(-1, 16), 0xffff);
        assert_eq!(word(-1, 24), 0x00ff_ff00);
        assert_eq!(word(0x1234, 32), 0x1234_0000);
    }
}
