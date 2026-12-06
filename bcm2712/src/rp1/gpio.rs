//! The RP1's GPIO (Linux `pinctrl-rp1`, "raspberrypi,rp1-gpio"): 54 lines in three banks
//! (0-27: the 40-pin header's GPIO0-27; 28-33; 34-53), each bank with its IO_BANK block (per
//! line a STATUS and a CTRL register, the bank's interrupt enable and status), its SYS_RIO block
//! (OUT, OE, IN) and its PADS block (per line pull, drive, input enable).
//!
//! Every block has the RP1's atomic aliases: +0x1000 XOR, +0x2000 SET, +0x3000 CLR.
//!
//! A line's level: driven by the SoC when its function is GPIO (FUNCSEL 5) and its RIO OE bit is
//! set (OUTOVER may force it), else what drives it from outside (the `gpio` script command),
//! else its pad's pull (none reads low); INOVER may force or invert what the SoC reads. Edges
//! latch in STATUS (events 20/21, filtered 24/25) until CTRL IRQRESET; levels show live (22/23,
//! 26/27). A line interrupts when an event it enables in CTRL is there; the bank's line to the
//! RP1's interrupt controller (IO_BANK0..2) is high while INTS = INTE & those is not zero.

pub const NGPIO: usize = 54;
/// (first line, lines) of each bank
pub const BANKS: [(usize, usize); 3] = [(0, 28), (28, 6), (34, 20)];
const FSEL_GPIO: u32 = 5;
const FSEL_NONE: u32 = 0x1f;
const CTRL_IRQRESET: u32 = 1 << 28;
/// the default pad: input enabled, 4 mA, Schmitt trigger, pull-down
const PAD_DEFAULT: u32 = 0x56;

pub struct Gpio {
    ctrl: [u32; NGPIO],
    pads: [u32; NGPIO],
    /// each bank's pad voltage select (PADS offset 0)
    vsel: [u32; 3],
    out: [u32; 3],
    oe: [u32; 3],
    inte: [u32; 3],
    /// latched edge events per line: bit 0 falling, bit 1 rising (raw = filtered here)
    edges: [u8; NGPIO],
    /// the levels last seen (for edges)
    level: [bool; NGPIO],
    /// what drives each line from outside (None: nothing, the pull decides)
    pub external: [Option<bool>; NGPIO],
}

impl Default for Gpio {
    fn default() -> Self { Self::new() }
}

impl Gpio {
    pub fn new() -> Self {
        let mut g = Gpio { ctrl: [FSEL_NONE; NGPIO], pads: [PAD_DEFAULT; NGPIO], vsel: [0; 3], out: [0; 3], oe: [0; 3], inte: [0; 3],
                           edges: [0; NGPIO], level: [false; NGPIO], external: [None; NGPIO] };
        g.level = std::array::from_fn(|n| g.compute(n));
        g
    }

    fn bank_of(n: usize) -> (usize, usize) {
        let b = BANKS.iter().rposition(|&(first, _)| n >= first).unwrap();
        (b, n - BANKS[b].0)
    }

    /// Whether the SoC drives line `n`, and with what.
    fn driven(&self, n: usize) -> Option<bool> {
        let (b, j) = Self::bank_of(n);
        let c = self.ctrl[n];
        let oe = match (c >> 14) & 3 { 2 => false, 3 => true, _ => c & 0x1f == FSEL_GPIO && self.oe[b] >> j & 1 != 0 };
        let out = match (c >> 12) & 3 { 2 => false, 3 => true, v => (self.out[b] >> j & 1 != 0) ^ (v == 1) };
        (oe && self.pads[n] & 0x80 == 0).then_some(out)
    }

    /// The level on the pad of line `n`.
    pub fn pad_level(&self, n: usize) -> bool {
        self.driven(n).or(self.external[n]).unwrap_or((self.pads[n] >> 2) & 3 == 2)
    }

    /// What the SoC reads from line `n` (after INOVER).
    fn compute(&self, n: usize) -> bool {
        let l = self.pad_level(n);
        match (self.ctrl[n] >> 16) & 3 { 1 => !l, 2 => false, 3 => true, _ => l }
    }

    /// Levels moved (a register was written, a line driven): latch the edges.
    fn update(&mut self) {
        for n in 0..NGPIO {
            let l = self.compute(n);
            if l != self.level[n] { self.edges[n] |= if l { 2 } else { 1 }; self.level[n] = l; }
        }
    }

    /// Drive line `n` from outside (None: let it float to its pull).
    pub fn set_input(&mut self, n: usize, v: Option<bool>) {
        self.external[n] = v;
        self.update();
    }

    fn status(&self, n: usize) -> u32 {
        let l = self.level[n];
        let ev = self.edges[n] as u32 | if l { 8 } else { 4 };
        let driven = self.driven(n);
        (driven.unwrap_or(false) as u32) << 9 | (driven.is_some() as u32) << 13 | (self.pad_level(n) as u32) << 17
            | (l as u32) << 18 | (l as u32) << 19 | ev << 20 | ev << 24 | (self.pin_irq(n) as u32) << 28
    }

    fn pin_irq(&self, n: usize) -> bool {
        let l = self.level[n];
        let ev = (self.edges[n] as u32 | if l { 8 } else { 4 }) * 0x11;
        let c = self.ctrl[n];
        match c >> 30 { 2 => false, 3 => true, v => ((ev << 20) & c & 0x0ff0_0000 != 0) ^ (v == 1) }
    }

    fn ints(&self, b: usize) -> u32 {
        let (first, count) = BANKS[b];
        (0..count).filter(|&j| self.pin_irq(first + j)).fold(0, |a, j| a | 1 << j) & self.inte[b]
    }

    /// The banks' interrupt lines (RP1 interrupts 0, 1, 2).
    pub fn irqs(&self) -> [bool; 3] { std::array::from_fn(|b| self.ints(b) != 0) }

    /// Whether line `n` is the SoC's GPIO output driving high/low (for tests and the monitor).
    pub fn output(&self, n: usize) -> Option<bool> { self.driven(n) }

    /// A read at `o`, from the IO_BANK0 block's start (0xd0000 in the RP1).
    pub fn read(&self, o: u64) -> u32 {
        let (region, b, reg) = ((o >> 16) as usize, ((o >> 14) & 3) as usize, (o & 0xfff) as usize);
        if b > 2 { return 0; }
        let (first, count) = BANKS[b];
        match region {
            0 => match reg {
                r if r < 8 * count => if r & 4 == 0 { self.status(first + r / 8) } else { self.ctrl[first + r / 8] },
                0x11c => self.inte[b],
                0x124 => self.ints(b),
                _ => 0,
            },
            1 => match reg {
                0 => self.out[b],
                4 => self.oe[b],
                8 | 0xc => (0..count).filter(|&j| self.level[first + j]).fold(0, |a, j| a | 1 << j),
                _ => 0,
            },
            2 => match reg {
                0 => self.vsel[b],
                r if r >= 4 && r < 4 + 4 * count => self.pads[first + (r - 4) / 4],
                _ => 0,
            },
            _ => 0,
        }
    }

    /// A write at `o` (with its alias in bits 12-13).
    pub fn write(&mut self, o: u64, v: u32) {
        let (region, b, alias, reg) = ((o >> 16) as usize, ((o >> 14) & 3) as usize, (o >> 12) & 3, (o & 0xfff) as usize);
        if b > 2 { return; }
        let (first, count) = BANKS[b];
        let apply = |old: u32| match alias { 1 => old ^ v, 2 => old | v, 3 => old & !v, _ => v };
        match region {
            0 => match reg {
                r if r < 8 * count && r & 4 != 0 => {
                    let n = first + r / 8;
                    let nv = apply(self.ctrl[n]);
                    // IRQRESET (write-only): the latched edges go
                    if nv & CTRL_IRQRESET != 0 && (alias != 3) { self.edges[n] = 0; }
                    self.ctrl[n] = nv & !CTRL_IRQRESET;
                }
                0x11c => self.inte[b] = apply(self.inte[b]),
                _ => {}
            },
            1 => match reg {
                0 => self.out[b] = apply(self.out[b]) & ((1u64 << count) - 1) as u32,
                4 => self.oe[b] = apply(self.oe[b]) & ((1u64 << count) - 1) as u32,
                _ => {}
            },
            2 => match reg {
                0 => self.vsel[b] = apply(self.vsel[b]) & 1,
                r if r >= 4 && r < 4 + 4 * count => { let n = first + (r - 4) / 4; self.pads[n] = apply(self.pads[n]) & 0xff; }
                _ => {}
            },
            _ => {}
        }
        // a write can move a line's level (the SoC driving it through RIO or OUTOVER, OE, a
        // pad's pull, INOVER): the edge detectors see that as they see the pin, so the edge
        // latches (until CTRL IRQRESET). IRQRESET itself moves no level and latches nothing.
        self.update();
    }

    pub fn save_state(&self, w: &mut emu_core::snap::W) {
        w.tag("rp1-gpio-v1");
        for n in 0..NGPIO {
            w.u32(self.ctrl[n]); w.u32(self.pads[n]); w.u8(self.edges[n]); w.bool(self.level[n]);
            w.u8(match self.external[n] { None => 2, Some(v) => v as u8 });
        }
        for b in 0..3 { w.u32(self.vsel[b]); w.u32(self.out[b]); w.u32(self.oe[b]); w.u32(self.inte[b]); }
    }

    pub fn load_state(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        r.tag("rp1-gpio-v1")?;
        for n in 0..NGPIO {
            self.ctrl[n] = r.u32()?; self.pads[n] = r.u32()?; self.edges[n] = r.u8()?; self.level[n] = r.bool()?;
            self.external[n] = match r.u8()? { 2 => None, v => Some(v != 0) };
        }
        for b in 0..3 { self.vsel[b] = r.u32()?; self.out[b] = r.u32()?; self.oe[b] = r.u32()?; self.inte[b] = r.u32()?; }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SET: u64 = 0x2000;
    const CLR: u64 = 0x3000;
    const RIO: u64 = 0x10000;
    const PADS: u64 = 0x20000;

    /// GPIO17 as an output through the RIO SET/CLR aliases reads back on RIO IN; as an input it
    /// follows its pull and what drives it from outside.
    #[test]
    fn a_line_is_driven_through_rio_and_reads_back() {
        let mut g = Gpio::new();
        g.write(17 * 8 + 4, FSEL_GPIO);
        g.write(RIO + SET + 4, 1 << 17); // OE
        g.write(RIO + SET, 1 << 17); // OUT high
        assert_eq!(g.read(RIO + 8) >> 17 & 1, 1);
        assert_eq!(g.output(17), Some(true));
        g.write(RIO + CLR, 1 << 17);
        assert_eq!(g.read(RIO + 8) >> 17 & 1, 0);
        // input with a pull-up, then driven low from outside
        g.write(RIO + CLR + 4, 1 << 17);
        g.write(PADS + 4 + 4 * 17, 0x40 | 2 << 2);
        assert_eq!(g.read(RIO + 8) >> 17 & 1, 1, "pulled up");
        g.set_input(17, Some(false));
        assert_eq!(g.read(RIO + 8) >> 17 & 1, 0);
        // bank 2: line 40 is bit 6 of its RIO block
        g.write(40 * 0 + 0x8000 + 6 * 8 + 4, FSEL_GPIO);
        g.write(RIO + 0x8000 + SET + 4, 1 << 6);
        g.write(RIO + 0x8000 + SET, 1 << 6);
        assert_eq!(g.output(40), Some(true));
    }

    /// A rising edge on GPIO4 with its rising-edge event enabled interrupts bank 0 until the
    /// driver resets the event.
    #[test]
    fn an_edge_interrupts_the_bank_until_irqreset() {
        let mut g = Gpio::new();
        g.write(4 * 8 + 4, FSEL_GPIO | 1 << 21); // rising edge enabled
        g.write(0x11c + SET, 1 << 4);
        assert_eq!(g.irqs(), [false; 3]);
        g.set_input(4, Some(true));
        assert_eq!(g.irqs(), [true, false, false]);
        assert_eq!(g.read(0x124), 1 << 4);
        assert_ne!(g.read(4 * 8) & 1 << 21, 0, "STATUS shows the latched edge");
        g.write(4 * 8 + 4 + SET, CTRL_IRQRESET);
        assert_eq!(g.irqs(), [false; 3]);
        assert_eq!(g.read(4 * 8 + 4) & CTRL_IRQRESET, 0, "IRQRESET is not stored");
    }

    /// A register write that moves a line's level latches the edge, as the pin's own change
    /// would: GPIO5 as an output driven high through RIO with its rising-edge event enabled
    /// interrupts its bank; IRQRESET clears the edge and latches none itself.
    #[test]
    fn a_write_that_moves_a_level_latches_an_edge() {
        let mut g = Gpio::new();
        g.write(5 * 8 + 4, FSEL_GPIO | 1 << 21);
        g.write(0x11c + SET, 1 << 5);
        g.write(RIO + SET + 4, 1 << 5); // OE: driven low, as it read (pull-down): no edge
        assert_eq!(g.irqs(), [false; 3]);
        g.write(RIO + SET, 1 << 5); // OUT high
        assert_eq!(g.irqs(), [true, false, false]);
        g.write(5 * 8 + 4 + SET, CTRL_IRQRESET);
        assert_eq!(g.irqs(), [false; 3], "IRQRESET latches nothing");
        g.write(RIO + CLR, 1 << 5); // a falling edge is not enabled
        assert_eq!(g.irqs(), [false; 3]);
    }
}
