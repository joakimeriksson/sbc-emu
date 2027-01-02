//! What a music program on the PC does with a gadget's USB Audio Class 2 and USB-MIDI functions
//! (`usb_pc::Pc`, `music`): it sets the clocks' rate, opens both streams, records the first two
//! channels, plays a stereo source into the board at the pace the board's feedback endpoint asks
//! for, and carries MIDI both ways as plain bytes.
use std::collections::VecDeque;

/// Stereo sound for the board: (frame rate, frames wanted, where they go).
pub type Player = Box<dyn FnMut(u32, usize, &mut Vec<[i16; 2]>) + Send>;

/// One direction of the sound: the interface's streaming setting and its endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stream {
    pub iface: u8,
    pub alt: u8,
    pub ep: u8,
    pub channels: u8,
    /// bytes per sample
    pub slot: u8,
    /// microframes per packet
    pub interval: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioFn {
    pub control: u8,
    pub clocks: Vec<u8>,
    pub record: Option<Stream>,
    pub play: Option<Stream>,
    pub feedback: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MidiFn {
    pub bulk_in: u8,
    pub bulk_out: u8,
}

/// The rates of a clock source's RANGE answer: (lowest, highest).
pub fn ranges(b: &[u8]) -> Vec<(u32, u32)> {
    let n = b.get(..2).map_or(0, |b| usize::from(u16::from_le_bytes([b[0], b[1]])));
    let w = |r: &[u8], at: usize| u32::from_le_bytes(r[at..at + 4].try_into().unwrap());
    b.get(2..).unwrap_or(&[]).chunks_exact(12).take(n).map(|r| (w(r, 0), w(r, 4))).collect()
}

#[derive(Default)]
pub struct Music {
    /// what the PC plays to the board; None: silence
    pub player: Option<Player>,
    /// the preferred frame rate, and the one in use
    pub want_rate: u32,
    pub rate: u32,
    pub streaming: [bool; 2],
    /// what the PC recorded (stereo), not taken yet
    pub recorded: Vec<i16>,
    pub packets: [u64; 2],
    pub frames: [u64; 2],
    /// packets of the wrong size, and microframes the board had nothing ready for
    pub bad: u64,
    pub missed: u64,
    /// frames a packet, from the feedback endpoint (16.16)
    feedback: Option<u32>,
    owed: u64,
    pub midi_in: Vec<u8>,
    midi_out: MidiParser,
}

/// The most sound kept for a program that does not take it (stereo samples).
const RECORD_LIMIT: usize = 48_000 * 2 * 10;

impl Music {
    pub fn reset(&mut self) {
        self.streaming = [false; 2];
        self.feedback = None;
        self.owed = 0;
    }

    pub fn choose_rate(&mut self, offered: &[(u32, u32)]) -> u32 {
        let want = if self.want_rate == 0 { 44_100 } else { self.want_rate };
        self.rate = if offered.is_empty() || offered.iter().any(|r| (r.0..=r.1).contains(&want)) { want } else { offered[0].0 };
        self.rate
    }

    /// A packet the board sent: the first two channels.
    pub fn record(&mut self, s: &Stream, data: &[u8]) {
        let (slot, frame) = (usize::from(s.slot), usize::from(s.slot) * usize::from(s.channels));
        if frame == 0 || slot < 2 || data.len() % frame != 0 { self.bad += 1; return; }
        self.packets[0] += 1;
        self.frames[0] += (data.len() / frame) as u64;
        if self.recorded.len() >= RECORD_LIMIT { return; }
        for f in data.chunks_exact(frame) {
            let top = |c: usize| i16::from_le_bytes([f[c * slot + slot - 2], f[c * slot + slot - 1]]);
            self.recorded.extend([top(0), top(usize::from(s.channels > 1))]);
        }
    }

    pub fn feedback(&mut self, data: &[u8]) {
        if let Some(b) = data.get(..4) { self.feedback = Some(u32::from_le_bytes(b.try_into().unwrap())); }
        else if let Some(b) = data.get(..3) { self.feedback = Some(u32::from_le_bytes([b[0], b[1], b[2], 0]) << 2); }
    }

    /// The next packet for the board.
    pub fn play(&mut self, s: &Stream) -> Vec<u8> {
        // microframes of 125 us
        let nominal = (u64::from(self.rate) << 16) * u64::from(s.interval) / 8000;
        // a feedback value far off the rate is not one yet
        let pace = self.feedback.map(u64::from).filter(|f| f.abs_diff(nominal) < nominal / 8).unwrap_or(nominal);
        self.owed += pace;
        let n = (self.owed >> 16) as usize;
        self.owed &= 0xffff;
        let mut frames = Vec::with_capacity(n);
        if let Some(p) = self.player.as_mut() { p(self.rate, n, &mut frames); }
        frames.resize(n, [0; 2]);
        self.packets[1] += 1;
        self.frames[1] += n as u64;
        let mut out = Vec::with_capacity(n * usize::from(s.channels) * usize::from(s.slot));
        for f in frames {
            for c in 0..usize::from(s.channels) {
                let v = f.get(c).copied().unwrap_or(0);
                out.resize(out.len() + usize::from(s.slot).saturating_sub(2), 0);
                out.extend(v.to_le_bytes());
            }
        }
        out
    }

    /// USB-MIDI packets from the board, as plain bytes.
    pub fn midi_packets(&mut self, data: &[u8]) { self.midi_in.extend(unpack(data)); }
    /// Plain MIDI bytes as USB-MIDI packets.
    pub fn midi_bytes(&mut self, bytes: &[u8]) -> Vec<u8> { bytes.iter().filter_map(|&b| self.midi_out.byte(b)).flatten().collect() }
}

/// The MIDI bytes of 4-byte USB-MIDI event packets (their code index says how many count).
pub fn unpack(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in data.chunks_exact(4) {
        let n = match p[0] & 0xf { 0x5 | 0xf => 1, 0x2 | 0x6 | 0xc | 0xd => 2, 0x3 | 0x4 | 0x7..=0xb | 0xe => 3, _ => 0 };
        out.extend(&p[1..1 + n]);
    }
    out
}

/// Plain MIDI bytes into USB-MIDI event packets (cable 0): running status, system exclusive in
/// threes, real-time bytes anywhere.
#[derive(Default)]
pub struct MidiParser { message: VecDeque<u8>, running: u8, sysex: bool }
impl MidiParser {
    pub fn byte(&mut self, b: u8) -> Option<[u8; 4]> {
        if b >= 0xf8 { return Some([0xf, b, 0, 0]); }
        let take = |m: &mut VecDeque<u8>, code: u8| {
            let mut p = [code, 0, 0, 0];
            for (d, b) in p[1..].iter_mut().zip(m.drain(..)) { *d = b; }
            Some(p)
        };
        if b == 0xf0 { self.message.clear(); self.message.push_back(b); self.sysex = true; self.running = 0; return None; }
        if self.sysex {
            if b == 0xf7 || b < 0x80 {
                self.message.push_back(b);
                if b == 0xf7 { self.sysex = false; let code = 4 + self.message.len() as u8; return take(&mut self.message, code); }
                return if self.message.len() == 3 { take(&mut self.message, 4) } else { None };
            }
            self.sysex = false; // cut off by another message
        }
        if b >= 0x80 {
            self.message.clear();
            self.running = if b < 0xf0 { b } else { 0 };
            if b == 0xf7 { return None; }
        } else if self.message.is_empty() {
            if self.running == 0 { return None; }
            self.message.push_back(self.running);
        }
        self.message.push_back(b);
        let status = self.message[0];
        let (need, code) = match status { 0xc0..=0xdf => (2, status >> 4), 0xf1 | 0xf3 => (2, 2), 0xf2 => (3, 3), 0xf4..=0xf6 => (1, 5), s => (3, s >> 4) };
        (self.message.len() == need).then(|| take(&mut self.message, code)).flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_goes_into_packets_and_back() {
        let bytes = [0x99, 36, 100, 38, 90, 0xf8, 0xc0, 5, 0xf0, 0x47, 1, 2, 3, 0xf7, 0x80, 1, 0];
        let mut m = Music::default();
        let p = m.midi_bytes(&bytes);
        assert_eq!(p, [9, 0x99, 36, 100, 9, 0x99, 38, 90, 0xf, 0xf8, 0, 0, 0xc, 0xc0, 5, 0, 4, 0xf0, 0x47, 1, 7, 2, 3, 0xf7, 8, 0x80, 1, 0]);
        m.midi_packets(&p);
        // running status is written out
        assert_eq!(m.midi_in, [0x99, 36, 100, 0x99, 38, 90, 0xf8, 0xc0, 5, 0xf0, 0x47, 1, 2, 3, 0xf7, 0x80, 1, 0]);
    }

    #[test]
    fn plays_at_the_boards_pace() {
        let s = Stream { iface: 2, alt: 1, ep: 1, channels: 2, slot: 4, interval: 8 };
        let mut m = Music { player: Some(Box::new(|_, n, out| out.resize(n, [0x1234, -2]))), ..Default::default() };
        assert_eq!(m.choose_rate(&[(44_100, 44_100), (48_000, 48_000)]), 44_100);
        for _ in 0..1000 { let p = m.play(&s); assert_eq!(p.len() % 8, 0); assert_eq!(p[..8], [0, 0, 0x34, 0x12, 0, 0, 0xfe, 0xff]); }
        assert_eq!(m.frames[1], 44_099); // a second at 44.1 kHz, the fraction owed
        m.feedback(&((44_100u32 * 65_536 / 1000) + 656).to_le_bytes()); // 0.01 of a frame more a packet
        for _ in 0..1000 { m.play(&s); }
        assert_eq!(m.frames[1], 88_209);
        m.record(&s, &[0, 0, 1, 0, 0, 0, 2, 0]);
        m.record(&s, &[0; 7]);
        assert_eq!((&m.recorded[..], m.bad), (&[1, 2][..], 1));
    }

    #[test]
    fn a_clocks_ranges() {
        let mut b = vec![1, 0];
        for v in [48_000u32, 48_000, 0] { b.extend(v.to_le_bytes()); }
        assert_eq!(ranges(&b), [(48_000, 48_000)]);
        assert_eq!(Music::default().choose_rate(&ranges(&b)), 48_000);
        assert!(ranges(&[9]).is_empty());
    }
}
