//! The Orange Pi RV's analogue audio: the JH7110's PWM DAC (`starfive,jh7110-pwmdac`,
//! 0x100b0000) fed by the Synopsys DesignWare AXI DMA controller (`starfive,jh7110-axi-dma`,
//! 0x16050000), as Linux's `jh7110_pwmdac` and `dw-axi-dmac` drive them; what the guest plays
//! is kept as 16-bit stereo samples for the host (`--audio-out`).
//!
//! AXI DMAC: four channels, linked-list multi-block transfers. Enabling a channel (CHEN with
//! its write-enable bit) fetches the LLI at CH_LLP; the block's BLOCK_TS+1 items move from
//! SAR to DAR; then CH_LLP takes the LLI's next pointer, and a block marked LLI_LAST ends the
//! transfer: the channel disables itself and raises DMA_TRF (Linux's cyclic audio marks every
//! block last and re-enables the channel from its interrupt handler). Transfers to the PWM
//! DAC run at the DAC's sample rate; memory-to-memory transfers complete at once.
//!
//! PWM DAC: CTRL (enable, CNT_N, ...) and the WDATA FIFO. Its sample rate is the core clock
//! (PLL2 / audio_root / pwmdac_core dividers in the SYSCRG) / (256 * CNT_N), snapped to the
//! standard rate it approximates; 32-bit items are 16-bit stereo frames, 16-bit items mono.

pub const DMA_BASE: u64 = 0x1605_0000;
pub const DMA_SIZE: u64 = 0x1_0000;
pub const IRQ_DMA: usize = 73;
pub const PWMDAC_BASE: u64 = 0x100b_0000;
pub const PWMDAC_SIZE: u64 = 0x1000;

const NCH: usize = 4;
const DMAC_CFG: u64 = 0x10;
const DMAC_CHEN: u64 = 0x18;
const DMAC_INTSTATUS: u64 = 0x30;
const DMAC_RESET: u64 = 0x58;

const CH_SAR: u64 = 0x00;
const CH_DAR: u64 = 0x08;
const CH_BLOCK_TS: u64 = 0x10;
const CH_CTL: u64 = 0x18;
const CH_LLP: u64 = 0x28;
const CH_INTSTATUS_ENA: u64 = 0x80;
const CH_INTSTATUS: u64 = 0x88;
const CH_INTSIGNAL_ENA: u64 = 0x90;
const CH_INTCLEAR: u64 = 0x98;

const IRQ_BLOCK_TRF: u32 = 1 << 0;
const IRQ_DMA_TRF: u32 = 1 << 1;
const IRQ_LLI_RD_DEC_ERR: u32 = 1 << 9;
const LLI_LAST: u32 = 1 << 30;

/// A block being transferred.
#[derive(Clone, Copy, Debug, Default)]
struct Block {
    sar: u64,
    dar: u64,
    items: u64,
    done: u64,
    width: u64,
    last: bool,
    next: u64,
}

#[derive(Default)]
struct Chan {
    regs: [u64; 32],
    enabled: bool,
    block: Option<Block>,
    intstatus: u32,
    /// fraction of a sample owed to the DAC (in 1/1e9 of a sample)
    owed: u64,
}

impl Chan {
    fn reg(&self, off: u64) -> u64 {
        self.regs[(off / 8) as usize & 31]
    }
}

#[derive(Default)]
pub struct Pwmdac {
    ctrl: u32,
    /// what it plays, kept for the host
    pub capture: Capture,
}

impl Pwmdac {
    pub fn read(&self, off: u64) -> u32 {
        if off == 4 { self.ctrl } else { 0 }
    }

    pub fn write(&mut self, off: u64, v: u32, rate: u32) {
        match off {
            0 => self.play(&v.to_le_bytes(), 4, rate),
            4 => self.ctrl = v,
            _ => {}
        }
    }

    pub fn enabled(&self) -> bool {
        self.ctrl & 1 != 0
    }


    /// Samples into the DAC: `width` 4 = 16-bit stereo frames, 2 = 16-bit mono.
    fn play(&mut self, data: &[u8], width: u64, rate: u32) {
        self.capture.push(data, width, rate);
    }
}

/// The audio devices DMA transfers are paced by, with their current sample rates.
pub struct Sinks<'a> {
    pub dac: &'a mut Pwmdac,
    pub dac_rate: u32,
    pub i2s: &'a mut I2s,
    pub i2s_rate: u32,
}

impl Sinks<'_> {
    fn accepts(&self, addr: u64) -> bool {
        (PWMDAC_BASE..PWMDAC_BASE + PWMDAC_SIZE).contains(&addr) || addr == I2S0_BASE + I2S_TXDMA
    }
    fn running(&self, addr: u64) -> bool {
        if addr == I2S0_BASE + I2S_TXDMA { self.i2s.running() } else { self.dac.enabled() }
    }
    /// DMA items per second for a device: the DAC takes one frame per item; the I2S's frame
    /// is one 32-bit word (16-bit samples) or two (longer samples), however many fit in an
    /// item.
    fn rate(&self, addr: u64, width: u64) -> u32 {
        if addr == I2S0_BASE + I2S_TXDMA {
            let frame_bytes = if self.i2s.word_bits() <= 16 { 4 } else { 8 };
            (self.i2s_rate as u64 * frame_bytes / width.clamp(1, 8)).max(1) as u32
        } else {
            self.dac_rate
        }
    }
    fn play(&mut self, addr: u64, data: &[u8], width: u64) {
        if addr == I2S0_BASE + I2S_TXDMA {
            let bits = self.i2s.word_bits();
            self.i2s.capture.push_slots(data, bits, self.i2s_rate);
        } else {
            self.dac.play(data, width, self.dac_rate);
        }
    }
}

/// Samples kept for the host (16-bit stereo, interleaved). Recording runs only while `on`.
#[derive(Default)]
pub struct Capture {
    pub on: bool,
    pub samples: Vec<i16>,
    pub rate: u32,
    pub frames: u64,
}

impl Capture {
    /// The PWM DAC's samples: `width` 4 is a 16-bit stereo frame, 2 a 16-bit mono sample.
    fn push(&mut self, data: &[u8], width: u64, rate: u32) {
        self.frames += data.len() as u64 / width.max(1);
        if !self.on {
            return;
        }
        self.rate = rate;
        match width {
            4 => self.samples.extend(data.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes([b[0], b[1]]))),
            _ => self.samples.extend(data.as_chunks::<2>().0.iter().flat_map(|b| {
                let v = i16::from_le_bytes([b[0], b[1]]);
                [v, v]
            })),
        }
    }

    /// What the I2S transmitter's TX FIFO takes, in 32-bit words: with a word length of 16
    /// bits or less, one word is a stereo frame (left in the low half, right in the high
    /// half); with longer words, one word is a channel slot (left, right, ...) holding the
    /// sample in its low `bits` bits. Kept as 16-bit samples.
    fn push_slots(&mut self, data: &[u8], bits: u32, rate: u32) {
        let words = data.as_chunks::<4>().0;
        let packed = bits <= 16;
        self.frames += if packed { words.len() as u64 } else { words.len() as u64 / 2 };
        if !self.on {
            return;
        }
        self.rate = rate;
        if packed {
            self.samples.extend(words.iter().flat_map(|b| [i16::from_le_bytes([b[0], b[1]]), i16::from_le_bytes([b[2], b[3]])]));
        } else {
            let bits = bits.min(32);
            self.samples.extend(words.iter().map(|b| ((u32::from_le_bytes(*b) << (32 - bits)) >> 16) as i16));
        }
    }
}

pub const I2S0_BASE: u64 = 0x120b_0000;
pub const I2S_SIZE: u64 = 0x1000;
const I2S_TXDMA: u64 = 0x1c8;

/// The JH7110's I2STX_4CH0 (`snps,designware-i2s`), the HDMI audio path in StarFive's 5.15
/// and 6.6 kernels: the DesignWare I2S transmitter's registers and its TX DMA port; what it
/// sends goes to the capture. The 6.6 kernel's DAI formats come from COMP_PARAM_1's word
/// size, which must name one the Inno HDMI takes (S16_LE or S32_LE).
pub struct I2s {
    regs: Vec<u32>,
    pub capture: Capture,
}

impl Default for I2s {
    fn default() -> Self {
        I2s { regs: vec![0; 0x200 / 4], capture: Capture::default() }
    }
}

impl I2s {
    pub fn read(&self, off: u64) -> u32 {
        match off {
            // COMP_PARAM_1: TX enabled, master, 4 channels, 32-bit words (TX_WORDSIZE_0 = 4:
            // this field counts 12, 16, 20, 24, 32 bits from 0, unlike TCR's WLEN), 16-deep
            // FIFO, 32-bit APB. Linux's DesignWare driver offers S32_LE from it; with 5 it
            // offered no format, and StarFive's 6.6 kernel failed with "No matching formats".
            0x1f4 => (4 << 16) | (1 << 9) | (1 << 5) | (1 << 4) | (3 << 2) | 2,
            0x1f0 => 0,
            0x1f8 => 0x3130_302a,
            0x1fc => 0x4457_01a0,
            // ISR: the TX FIFO is always empty
            o if (0x20..0x120).contains(&o) && (o - 0x20) % 0x40 == 0x18 => 1 << 4,
            _ => self.regs.get((off / 4) as usize).copied().unwrap_or(0),
        }
    }

    pub fn write(&mut self, off: u64, v: u32, rate: u32) {
        match off {
            I2S_TXDMA => {
                let bits = self.word_bits();
                self.capture.push_slots(&v.to_le_bytes(), bits, rate)
            }
            _ => {
                if let Some(r) = self.regs.get_mut((off / 4) as usize) {
                    *r = v;
                }
            }
        }
    }

    /// Enabled with the transmitter on (IER and ITER).
    fn running(&self) -> bool {
        self.regs[0] & 1 != 0 && self.regs[2] & 1 != 0
    }

    /// Word length of channel 0 (TCR WLEN: 0 ignore, 1 12, 2 16, 3 20, 4 24, 5 32 bits).
    pub fn word_bits(&self) -> u32 {
        match self.regs[(0x34 / 4) as usize] & 7 {
            1 => 12,
            3 => 20,
            4 => 24,
            5 => 32,
            _ => 16,
        }
    }
}

/// The standard rate nearest `raw` Hz.
pub fn snap_rate(raw: u64) -> u32 {
    const RATES: [u32; 7] = [8000, 11025, 16000, 22050, 32000, 44100, 48000];
    RATES.into_iter().min_by_key(|&r| (r as i64 - raw as i64).abs()).unwrap()
}

#[derive(Default)]
pub struct AxiDmac {
    cfg: u32,
    ch: [Chan; NCH],
    /// time of the last update (ns)
    last: u64,
    pub transfers: u64,
}


/// The DAC's sample rate from its clocks: PLL2 / audio_root / pwmdac_core / (256 * CNT_N),
/// snapped to the nearest standard rate.
pub fn sample_rate(pll2_hz: u64, audio_root_div: u32, pwmdac_div: u32, cnt_n: u32) -> u32 {
    let core = pll2_hz / audio_root_div.max(1) as u64 / pwmdac_div.max(1) as u64;
    snap_rate(core / (256 * cnt_n.max(1) as u64))
}

impl AxiDmac {
    pub fn irq(&self) -> bool {
        self.cfg & 3 == 3 && self.ch.iter().any(|c| c.intstatus & c.reg(CH_INTSIGNAL_ENA) as u32 != 0)
    }

    pub fn read(&self, off: u64) -> u32 {
        match off {
            DMAC_CFG => self.cfg,
            DMAC_CHEN => self.ch.iter().enumerate().fold(0, |m, (k, c)| m | (c.enabled as u32) << k),
            DMAC_INTSTATUS => self.ch.iter().enumerate().fold(0, |m, (k, c)| m | ((c.intstatus != 0) as u32) << k),
            DMAC_RESET => 0,
            0x100..=0x4ff => {
                let c = &self.ch[((off - 0x100) / 0x100) as usize];
                let r = off & 0xff;
                match r {
                    CH_INTSTATUS => c.intstatus,
                    _ => {
                        let v = c.reg(r & !7);
                        if r & 4 != 0 { (v >> 32) as u32 } else { v as u32 }
                    }
                }
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u64, v: u32, ram: &mut [u8], ram_base: u64, sinks: &mut Sinks) {
        match off {
            DMAC_CFG => self.cfg = v,
            DMAC_CHEN => {
                for k in 0..NCH {
                    if v & (1 << (k + 8)) != 0 {
                        let on = v & (1 << k) != 0;
                        if on && !self.ch[k].enabled {
                            self.ch[k].enabled = true;
                            self.fetch(k, ram, ram_base);
                            self.run_now(k, ram, ram_base, sinks);
                        } else if !on {
                            self.ch[k].enabled = false;
                            self.ch[k].block = None;
                        }
                    }
                }
            }
            DMAC_RESET => {
                if v & 1 != 0 {
                    *self = AxiDmac { last: self.last, ..AxiDmac::default() };
                }
            }
            0x100..=0x4ff => {
                let c = &mut self.ch[((off - 0x100) / 0x100) as usize];
                let r = off & 0xff;
                match r {
                    CH_INTCLEAR => c.intstatus &= !v,
                    CH_INTSTATUS => {}
                    _ => {
                        let slot = &mut c.regs[((r & !7) / 8) as usize & 31];
                        *slot = if r & 4 != 0 {
                            (*slot & 0xffff_ffff) | (v as u64) << 32
                        } else {
                            (*slot & !0xffff_ffff) | v as u64
                        };
                    }
                }
            }
            _ => {}
        }
    }

    fn raise(&mut self, k: usize, bits: u32) {
        let c = &mut self.ch[k];
        c.intstatus |= bits & (c.reg(CH_INTSTATUS_ENA) as u32 | IRQ_DMA_TRF);
    }

    /// Load the LLI at CH_LLP into the channel.
    fn fetch(&mut self, k: usize, ram: &[u8], ram_base: u64) {
        let llp = self.ch[k].reg(CH_LLP) & !0x3f;
        let o = llp.wrapping_sub(ram_base) as usize;
        let Some(lli) = ram.get(o..o.wrapping_add(64)) else {
            self.ch[k].enabled = false;
            self.raise(k, IRQ_LLI_RD_DEC_ERR);
            return;
        };
        let q = |i: usize| u64::from_le_bytes(lli[i..i + 8].try_into().unwrap());
        let (sar, dar, block_ts, next) = (q(0), q(8), q(16) & 0x3f_ffff, q(24));
        let (ctl_lo, ctl_hi) = (q(32) as u32, (q(32) >> 32) as u32);
        let width = 1u64 << ((ctl_lo >> 8) & 7); // source width
        let c = &mut self.ch[k];
        c.regs[(CH_SAR / 8) as usize] = sar;
        c.regs[(CH_DAR / 8) as usize] = dar;
        c.regs[(CH_BLOCK_TS / 8) as usize] = block_ts;
        c.regs[(CH_CTL / 8) as usize] = q(32);
        c.block = Some(Block { sar, dar, items: block_ts + 1, done: 0, width, last: ctl_hi & LLI_LAST != 0, next });
    }


    /// Memory-to-memory blocks complete as soon as the channel starts.
    fn run_now(&mut self, k: usize, ram: &mut [u8], ram_base: u64, sinks: &mut Sinks) {
        while let Some(b) = self.ch[k].block {
            if sinks.accepts(b.dar) {
                return;
            }
            let n = (b.items * b.width) as usize;
            let (s, d) = (b.sar.wrapping_sub(ram_base) as usize, b.dar.wrapping_sub(ram_base) as usize);
            if s.checked_add(n).is_some_and(|e| e <= ram.len()) && d.checked_add(n).is_some_and(|e| e <= ram.len()) {
                ram.copy_within(s..s + n, d);
            }
            self.finish_block(k, ram, ram_base, sinks);
        }
    }

    fn finish_block(&mut self, k: usize, ram: &mut [u8], ram_base: u64, sinks: &mut Sinks) {
        let Some(b) = self.ch[k].block.take() else { return };
        self.transfers = self.transfers.wrapping_add(1);
        self.ch[k].regs[(CH_LLP / 8) as usize] = b.next;
        self.raise(k, IRQ_BLOCK_TRF);
        if b.last {
            self.ch[k].enabled = false;
            self.raise(k, IRQ_DMA_TRF);
        } else {
            self.fetch(k, ram, ram_base);
            self.run_now(k, ram, ram_base, sinks);
        }
    }

    /// Move the samples due by `now` (ns) into the DAC. Returns the next deadline while
    /// a transfer to the DAC runs.
    pub fn update(&mut self, now: u64, ram: &mut [u8], ram_base: u64, sinks: &mut Sinks) -> Option<u64> {
        let elapsed = now.saturating_sub(self.last);
        self.last = now;
        let mut next = None;
        for k in 0..NCH {
            let Some(b) = self.ch[k].block else { continue };
            if !self.ch[k].enabled || !sinks.accepts(b.dar) || !sinks.running(b.dar) {
                continue;
            }
            let rate = sinks.rate(b.dar, b.width);
            let c = &mut self.ch[k];
            // saturating: time since `last` may be anything a snapshot holds (or the clock jumped)
            c.owed = c.owed.saturating_add(elapsed.saturating_mul(rate as u64));
            let due = c.owed / 1_000_000_000;
            c.owed %= 1_000_000_000;
            let n = due.min(b.items - b.done);
            if n > 0 {
                let s = (b.sar + b.done * b.width).wrapping_sub(ram_base) as usize;
                let len = (n * b.width) as usize;
                if let Some(data) = ram.get(s..s + len) {
                    let data = data.to_vec();
                    sinks.play(b.dar, &data, b.width);
                }
                self.ch[k].block.as_mut().unwrap().done += n;
            }
            if self.ch[k].block.is_some_and(|b| b.done >= b.items) {
                self.finish_block(k, ram, ram_base, sinks);
            }
            if let Some(b) = self.ch[k].block.filter(|_| self.ch[k].enabled) {
                let left = b.items - b.done;
                next = Some(next.unwrap_or(u64::MAX).min(now + (left * 1_000_000_000).div_ceil(rate as u64)));
            }
        }
        next
    }
}

// Snapshots. What was recorded for `--audio-out` is the host's.
// A block and a channel as `fetch` and `update` leave them; only a hand-made file has others
// (the transfer's arithmetic would overflow on them).
emu_core::snap_struct!(Block { sar, dar, items, done, width, last, next } after |b| {
    // BLOCK_TS + 1 items (BLOCK_TS is 22 bits) of 1 to 128 bytes, `done` of them moved
    if !(1..=1 << 22).contains(&b.items) || b.done > b.items || !b.width.is_power_of_two() || b.width > 128 {
        return Err(emu_core::snap::SnapError(format!("an audio DMA block of {} items of {} bytes, {} done", b.items, b.width, b.done)));
    }
    Ok(())
});
emu_core::snap_struct!(Chan { regs, enabled, block, intstatus, owed } after |c| {
    // less than one sample owed (in 1/1e9 of a sample)
    if c.owed >= 1_000_000_000 { return Err(emu_core::snap::SnapError(format!("an audio DMA channel owing {} samples", c.owed / 1_000_000_000))); }
    Ok(())
});
emu_core::snap_struct!(Pwmdac { ctrl } skip { capture });
emu_core::snap_struct!(I2s {} fixed { regs } skip { capture });
emu_core::snap_struct!(AxiDmac { cfg, ch, last, transfers });

#[cfg(test)]
mod tests {
    use super::*;

    /// COMP_PARAM_1 as Linux's DesignWare I2S driver decodes it (`dw_configure_dai`): TX
    /// enabled, and a word size whose format the Inno HDMI's audio DAI also takes (S16_LE
    /// or S32_LE: index 1 or 4 of its table 12, 16, 20, 24, 32 bits).
    #[test]
    fn the_i2s_parameters_name_a_format_the_hdmi_takes() {
        let comp1 = I2s::default().read(0x1f4);
        assert_ne!(comp1 & 1 << 5, 0, "TX enabled");
        // the driver's formats[] by TX_WORDSIZE_0: 12, 16, 20, 24, 32 bits; 5..7 none
        const S16: u32 = 1 << 2;
        const S24: u32 = 1 << 6;
        const S32: u32 = 1 << 10;
        let formats = [S16, S16, S24, S24, S32, 0, 0, 0][((comp1 >> 16) & 7) as usize];
        assert_eq!(formats, S32, "32-bit words, as the capture takes them");
        assert_ne!(formats & (S16 | S32), 0, "a format the Inno HDMI's DAI takes");
        assert_eq!((comp1 >> 9) & 3, 1, "TX channels: 2 pairs");
    }

    #[test]
    fn i2s_frames_by_word_length() {
        let mut c = Capture { on: true, ..Capture::default() };
        // 16-bit words: one 32-bit word per stereo frame (left low, right high)
        c.push_slots(&[0x34, 0x12, 0x78, 0x56], 16, 48000);
        assert_eq!(c.samples, vec![0x1234, 0x5678]);
        assert_eq!(c.frames, 1);
        // 24-bit words: one slot per channel, the sample in the low 24 bits
        c.samples.clear();
        c.push_slots(&[0x00, 0x34, 0x12, 0x00, 0x00, 0x78, 0x56, 0x00], 24, 48000);
        assert_eq!(c.samples, vec![0x1234, 0x5678]);
        assert_eq!(c.frames, 2);
    }

    const BASE: u64 = 0x4000_0000;

    fn lli(ram: &mut [u8], at: u64, sar: u64, dar: u64, items: u64, next: u64, last: bool) {
        let o = (at - BASE) as usize;
        ram[o..o + 8].copy_from_slice(&sar.to_le_bytes());
        ram[o + 8..o + 16].copy_from_slice(&dar.to_le_bytes());
        ram[o + 16..o + 24].copy_from_slice(&(items - 1).to_le_bytes());
        ram[o + 24..o + 32].copy_from_slice(&next.to_le_bytes());
        let ctl = (2u64 << 8) | (2 << 11) | ((1u64 << 31) | if last { 1u64 << 30 } else { 0 }) << 32;
        ram[o + 32..o + 40].copy_from_slice(&ctl.to_le_bytes());
    }

    #[test]
    fn sample_rates_from_the_clock_dividers() {
        assert_eq!(sample_rate(1_188_000_000, 1, 97, 1), 48000);
        assert_eq!(sample_rate(1_188_000_000, 1, 106, 1), 44100);
        assert_eq!(sample_rate(1_188_000_000, 1, 194, 3), 8000);
    }

    #[test]
    fn cyclic_blocks_to_the_dac_at_the_sample_rate() {
        let mut ram = vec![0u8; 0x10000];
        let mut dac = Pwmdac::default();
        dac.write(4, 1 | (1 << 4), 48000);
        let mut i2s = I2s::default();
        let mut d = AxiDmac::default();
        // two 480-frame periods, each block marked last, chained in a ring
        lli(&mut ram, BASE + 0x100, BASE + 0x1000, PWMDAC_BASE, 480, BASE + 0x140, true);
        lli(&mut ram, BASE + 0x140, BASE + 0x1000 + 1920, PWMDAC_BASE, 480, BASE + 0x100, true);
        let ch0 = 0x100;
        d.write(DMAC_CFG, 3, &mut ram, BASE, &mut Sinks { dac: &mut dac, dac_rate: 48000, i2s: &mut i2s, i2s_rate: 48000 });
        d.write(ch0 + CH_LLP, (BASE + 0x100) as u32, &mut ram, BASE, &mut Sinks { dac: &mut dac, dac_rate: 48000, i2s: &mut i2s, i2s_rate: 48000 });
        d.write(ch0 + CH_LLP + 4, 0, &mut ram, BASE, &mut Sinks { dac: &mut dac, dac_rate: 48000, i2s: &mut i2s, i2s_rate: 48000 });
        d.write(ch0 + CH_INTSIGNAL_ENA, IRQ_DMA_TRF, &mut ram, BASE, &mut Sinks { dac: &mut dac, dac_rate: 48000, i2s: &mut i2s, i2s_rate: 48000 });
        d.write(DMAC_CHEN, 0x101, &mut ram, BASE, &mut Sinks { dac: &mut dac, dac_rate: 48000, i2s: &mut i2s, i2s_rate: 48000 });
        assert_eq!(d.read(DMAC_CHEN) & 1, 1);
        // 5 ms: 240 frames, half a period
        assert!(d.update(5_000_000, &mut ram, BASE, &mut Sinks { dac: &mut dac, dac_rate: 48000, i2s: &mut i2s, i2s_rate: 48000 }).is_some());
        assert_eq!(dac.capture.frames, 240);
        assert!(!d.irq());
        // 10 ms: the first period is done; the channel stopped with DMA_TRF
        d.update(10_000_000, &mut ram, BASE, &mut Sinks { dac: &mut dac, dac_rate: 48000, i2s: &mut i2s, i2s_rate: 48000 });
        assert_eq!(dac.capture.frames, 480);
        assert!(d.irq());
        assert_eq!(d.read(DMAC_CHEN) & 1, 0);
        assert_eq!(d.read(ch0 + CH_LLP) as u64, BASE + 0x140);
        // the driver acknowledges and re-enables: the second period follows
        d.write(ch0 + CH_INTCLEAR, !0, &mut ram, BASE, &mut Sinks { dac: &mut dac, dac_rate: 48000, i2s: &mut i2s, i2s_rate: 48000 });
        d.write(DMAC_CHEN, 0x101, &mut ram, BASE, &mut Sinks { dac: &mut dac, dac_rate: 48000, i2s: &mut i2s, i2s_rate: 48000 });
        d.update(20_000_000, &mut ram, BASE, &mut Sinks { dac: &mut dac, dac_rate: 48000, i2s: &mut i2s, i2s_rate: 48000 });
        assert_eq!(dac.capture.frames, 960);
    }

    /// A block with more items moved than it has (or other arithmetic a guest could not set up)
    /// is refused on restore, not played: `items - done` would underflow.
    #[test]
    fn a_snapshot_with_an_impossible_dma_block_is_refused() {
        let block = Block { sar: BASE, dar: PWMDAC_BASE, items: 480, done: 0, width: 4, last: true, next: 0 };
        let with = |b: Block| move |m: &mut crate::Machine| {
            m.soc.dmac.ch[0].enabled = true;
            m.soc.dmac.ch[0].block = Some(b);
        };
        // the block as `fetch` makes it restores
        let mut m = crate::Machine::new(8 << 20);
        with(block)(&mut m);
        let mut back = crate::Machine::new(8 << 20);
        back.restore(&m.save().unwrap()).unwrap();
        assert_eq!(back.soc.dmac.ch[0].block.unwrap().items, 480);
        for (k, bad) in [
            Block { done: 481, ..block },
            Block { items: 0, ..block },
            Block { items: (1 << 22) + 1, done: 0, ..block },
            Block { width: 3, ..block },
            Block { width: 1 << 40, ..block },
        ]
        .into_iter()
        .enumerate()
        {
            assert!(crate::machine::refused(with(bad)).contains("audio DMA block"), "case {k}");
        }
        assert!(crate::machine::refused(|m| m.soc.dmac.ch[1].owed = u64::MAX).contains("owing"));
    }

    /// A transfer to the DAC that last moved at time 0, updated at the latest time a snapshot
    /// may hold: the samples owed saturate rather than overflow, and the block completes.
    #[test]
    fn a_dac_transfer_after_a_long_gap_does_not_overflow() {
        let mut ram = vec![0u8; 0x10000];
        let mut dac = Pwmdac::default();
        dac.write(4, 1 | (1 << 4), 48000);
        let mut i2s = I2s::default();
        let mut d = AxiDmac::default();
        d.ch[0].enabled = true;
        d.ch[0].block = Some(Block { sar: BASE + 0x1000, dar: PWMDAC_BASE, items: 480, done: 0, width: 4, last: true, next: 0 });
        d.update(crate::machine::MAX_TIME_NS, &mut ram, BASE, &mut Sinks { dac: &mut dac, dac_rate: 48000, i2s: &mut i2s, i2s_rate: 48000 });
        assert_eq!(dac.capture.frames, 480);
        assert!(!d.ch[0].enabled && d.ch[0].block.is_none());
    }
}
