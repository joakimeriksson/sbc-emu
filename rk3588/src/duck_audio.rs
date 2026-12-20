//! The Microduck's sound, as Pollen's face board wires it (`rk3566-microduck-face-board-v1.dts`):
//!
//! - **Playback**: I2S1 (`i2s1_8ch`, `rockchip,rk3568-i2s-tdm`, the clock master) to the RK809's
//!   codec (`rockchip,rk809-codec`), the card Pollen's `rk809-sound` node makes
//!   (`rockchip,multicodecs-card`, ALSA card `rockchiprk809`). The codec's speaker path is what
//!   `microduck-audio-path.service` sets with amixer; what I2S1 sends is what the speaker plays.
//! - **The microphones**: the PDM controller (`rockchip,rk3568-pdm`) and its `dmic-codec`, the
//!   `face-mic` card. The microphones hear what duck-sim sends (`crate::mic`): silence until it does.
//! - **The PMIC**: the RK809 on I2C0 at 0x20 (`peripherals::rk808`, its RK817-family register
//!   map): the codec's registers live there, behind the same I2C address.
//!
//! DMAC1 (PL330) serves both: requests 2 and 3 are I2S1's transmit and receive, 9 the PDM's
//! receive. The FIFOs drain and fill at the sample rate in virtual time; the clocks are fixed
//! (98.304 MHz, so 44.1 and 48 kHz dividers come out close enough to tell apart).
use crate::i2c::Rk3xI2c;
use crate::i2s_tdm::{self, I2sTdm};
use peripherals::pl330::{Pl330, Pl330Bus};
use peripherals::rk808::{self, Rk808};

pub const DMAC1: u64 = 0xfe55_0000;
pub const DMAC_SIZE: u64 = 0x4000;
/// DMAC1's two interrupt lines (events 0 and 1)
pub const DMAC1_IRQS: [usize; 2] = [32 + 16, 32 + 15];
pub const I2S1: u64 = 0xfe41_0000;
pub const I2S1_IRQ: usize = 32 + 53;
pub const PDM: u64 = 0xfe44_0000;
pub const PDM_SIZE: u64 = 0x1000;
pub const PDM_IRQ: usize = 32 + 76;
pub const I2C0: u64 = 0xfdd4_0000;
pub const I2C0_IRQ: usize = 32 + 46;
/// The RK809's interrupt: GPIO0_A3 on the board; here a GIC line of its own that stays low (the
/// emulator has no GPIO banks on this SoC, and nothing the PMIC models raises an interrupt).
pub const RK809_IRQ: usize = 32 + 250;
pub const MCLK: u64 = 98_304_000;
/// The codec's MCLK (12.288 MHz, 256 x 48 kHz, as I2S1_MCLKOUT gives it)
pub const CODEC_MCLK: u64 = 12_288_000;
pub const PERI_I2S1_TX: u8 = 2;
pub const PERI_I2S1_RX: u8 = 3;
pub const PERI_PDM_RX: u8 = 9;

const PDM_SYSCONFIG: u64 = 0x00;
const PDM_CTRL0: u64 = 0x04;
const PDM_FIFO_CTRL: u64 = 0x14;
const PDM_DMA_CTRL: u64 = 0x18;
const PDM_INT_CLR: u64 = 0x20;
const PDM_INT_ST: u64 = 0x24;
const PDM_RXFIFO_DATA: u64 = 0x30;
const PDM_DATA_VALID: u64 = 0x54;
const PDM_VERSION: u64 = 0x58;
const PDM_RX_START: u32 = 1 << 2;
const PDM_RX_CLR: u32 = 1 << 0;
const PDM_DMA_RD_EN: u32 = 1 << 8;
const PDM_FIFO_WORDS: usize = 128;

/// The PDM controller's receive side: frames at the sample rate `PDM_CTRL0` names, from the
/// microphone source when there is one, else silent.
#[derive(Default)]
pub struct Pdm {
    regs: [u32; 0x60 / 4],
    fifo: std::collections::VecDeque<u32>,
    to: u64,
    pub frames: u64,
    pub mic: Option<crate::mic::Mic>,
}

impl Pdm {
    fn reg(&self, off: u64) -> u32 {
        self.regs.get((off / 4) as usize).copied().unwrap_or(0)
    }

    pub fn read(&mut self, off: u64) -> u32 {
        match off & !3 {
            PDM_FIFO_CTRL => self.fifo.len() as u32,
            PDM_RXFIFO_DATA => self.fifo.pop_front().unwrap_or(0),
            PDM_INT_ST => 0,
            PDM_DATA_VALID => 0,
            PDM_VERSION => 0x5232_3130, // "R210": an RV1126-family PDM
            o => self.reg(o),
        }
    }

    pub fn write(&mut self, off: u64, value: u32, now: u64) {
        let off = off & !3;
        let was = self.running();
        match off {
            PDM_SYSCONFIG => {
                if value & PDM_RX_CLR != 0 {
                    self.fifo.clear();
                }
                self.regs[0] = value & !PDM_RX_CLR;
            }
            PDM_INT_CLR => {}
            o if (o as usize / 4) < self.regs.len() => self.regs[o as usize / 4] = value,
            _ => {}
        }
        if self.running() && !was {
            self.to = now;
        }
    }

    pub fn running(&self) -> bool {
        self.reg(PDM_SYSCONFIG) & PDM_RX_START != 0
    }

    /// The sample rate of `PDM_CTRL0`'s SAMPLERATE field, the 48 kHz family.
    fn rate(&self) -> u64 {
        [8_000, 16_000, 32_000, 48_000, 96_000, 192_000, 48_000, 48_000][((self.reg(PDM_CTRL0) >> 5) & 7) as usize]
    }

    /// FIFO words a frame takes: a word per channel, two 16-bit samples to a word.
    fn words(&self) -> usize {
        let paths = ((self.reg(PDM_CTRL0) >> 27) & 0xf).count_ones().max(1) as usize;
        if self.bits() <= 16 { paths } else { 2 * paths }
    }

    fn period(&self) -> u64 {
        1_000_000_000 / self.rate()
    }

    pub fn update(&mut self, now: u64) {
        if !self.running() {
            return;
        }
        let due = now.saturating_sub(self.to) / self.period();
        self.to += due * self.period();
        self.frames += due;
        // (no more frames than fill it; past that the FIFO overruns and the newest are lost)
        let n = due.min(PDM_FIFO_WORDS as u64) as usize;
        if n == 0 {
            return;
        }
        let paths = self.words() / if self.bits() <= 16 { 1 } else { 2 };
        for s in crate::mic::samples(self.mic.as_ref(), self.rate() as u32, n) {
            for _ in 0..paths {
                if self.bits() <= 16 {
                    // the path's two microphones, 16 bits each, in one word
                    self.fifo.push_back(u32::from(s as u16) | u32::from(s as u16) << 16);
                } else {
                    self.fifo.extend([crate::mic::word(s, self.bits()); 2]);
                }
            }
        }
        if self.fifo.len() > PDM_FIFO_WORDS {
            self.fifo.truncate(PDM_FIFO_WORDS);
        }
    }

    fn bits(&self) -> u32 {
        (self.reg(PDM_CTRL0) & 0x1f) + 1
    }

    fn rdl(&self) -> usize {
        (self.reg(PDM_DMA_CTRL) & 0x7f) as usize + 1
    }

    pub fn request(&self) -> bool {
        self.running() && self.reg(PDM_DMA_CTRL) & PDM_DMA_RD_EN != 0 && self.fifo.len() >= self.rdl()
    }

    pub fn next_deadline(&self) -> Option<u64> {
        if !self.running() || self.reg(PDM_DMA_CTRL) & PDM_DMA_RD_EN == 0 {
            return None;
        }
        let frames = self.rdl().saturating_sub(self.fifo.len()).div_ceil(self.words()).max(1) as u64;
        Some(self.to + frames * self.period())
    }
}

pub struct DuckAudio {
    pub dmac: Pl330,
    pub i2s1: I2sTdm,
    pub pdm: Pdm,
    pub i2c0: Rk3xI2c,
    now: u64,
}

impl DuckAudio {
    pub fn new(unix_seconds: i64) -> Self {
        let mut i2c0 = Rk3xI2c::default();
        i2c0.attach(rk808::RK809_ADDRESS, Box::new(Rk808::rk809(unix_seconds)));
        DuckAudio { dmac: Pl330::new(), i2s1: I2sTdm::default(), pdm: Pdm::default(), i2c0, now: 0 }
    }

    pub fn pmic(&mut self) -> &mut Rk808 {
        self.i2c0.device_mut::<Rk808>(rk808::RK809_ADDRESS).expect("RK809 on I2C0")
    }

    pub fn contains(addr: u64) -> bool {
        [(DMAC1, DMAC_SIZE), (I2S1, i2s_tdm::SIZE), (PDM, PDM_SIZE), (I2C0, 0x1000)].iter().any(|&(b, s)| (b..b + s).contains(&addr))
    }

    pub fn read(&mut self, addr: u64) -> u32 {
        match addr {
            a if (DMAC1..DMAC1 + DMAC_SIZE).contains(&a) => self.dmac.read(a - DMAC1),
            a if (I2S1..I2S1 + i2s_tdm::SIZE).contains(&a) => self.i2s1.read(a - I2S1),
            a if (PDM..PDM + PDM_SIZE).contains(&a) => self.pdm.read(a - PDM),
            a if (I2C0..I2C0 + 0x1000).contains(&a) => self.i2c0.read(a - I2C0),
            _ => 0,
        }
    }

    pub fn write(&mut self, addr: u64, value: u32, ram: &mut [u8]) {
        let now = self.now;
        match addr {
            a if (DMAC1..DMAC1 + DMAC_SIZE).contains(&a) => {
                let DuckAudio { dmac, i2s1, pdm, .. } = self;
                dmac.write(a - DMAC1, value, &mut DmaBus { ram, i2s: i2s1, pdm });
            }
            a if (I2S1..I2S1 + i2s_tdm::SIZE).contains(&a) => self.i2s1.write(a - I2S1, value, now),
            a if (PDM..PDM + PDM_SIZE).contains(&a) => self.pdm.write(a - PDM, value, now),
            a if (I2C0..I2C0 + 0x1000).contains(&a) => {
                self.i2c0.now_ns = now;
                self.i2c0.write(a - I2C0, value);
            }
            _ => {}
        }
    }

    /// Play and record up to virtual time `now` (ns), serving each DMA request when it rises.
    pub fn service(&mut self, now: u64, ram: &mut [u8]) {
        self.now = self.now.max(now);
        let now = self.now;
        let DuckAudio { dmac, i2s1, pdm, .. } = self;
        let mut bus = DmaBus { ram, i2s: i2s1, pdm };
        if bus.i2s.active() {
            bus.i2s.clocks(MCLK, None);
        }
        loop {
            if dmac.waiting() {
                dmac.run(&mut bus);
            }
            if !bus.i2s.active() && !bus.pdm.running() {
                return;
            }
            let next = if dmac.waiting() {
                [bus.i2s.active().then(|| bus.i2s.next_deadline()).flatten(), bus.pdm.next_deadline()].into_iter().flatten().min()
            } else {
                None
            };
            // as on the Orange Pi 5: while the DMA program waits for the guest's interrupt
            // handler, the I2S clock holds when its FIFO runs dry (an elastic buffer)
            let pending = !dmac.waiting() && (0..2).any(|l| dmac.irq(l));
            let hold = if pending { bus.i2s.tx_dry_at() } else { None };
            let t = next.map_or(now, |d| d.min(now));
            let t = hold.map_or(t, |h| h.min(t));
            if bus.i2s.active() {
                bus.i2s.update(t, MCLK, None);
            }
            bus.pdm.update(t);
            if t >= now || hold.is_some_and(|h| h <= t) {
                if dmac.waiting() {
                    dmac.run(&mut bus);
                }
                return;
            }
        }
    }

    /// The interrupt lines: (GIC interrupt, level).
    pub fn lines(&self) -> impl Iterator<Item = (usize, bool)> + '_ {
        (0..2).map(move |l| (DMAC1_IRQS[l], self.dmac.irq(l))).chain([(I2C0_IRQ, self.i2c0.irq()), (I2S1_IRQ, false), (PDM_IRQ, false), (RK809_IRQ, false)])
    }

    /// When a FIFO next asks for DMA (virtual ns).
    pub fn next_event(&self) -> Option<u64> {
        [self.i2s1.active().then(|| self.i2s1.next_deadline()).flatten(), self.pdm.next_deadline()].into_iter().flatten().min()
    }

    /// Keep what the speaker plays (`take_audio`).
    pub fn capture(&mut self) {
        self.i2s1.capture = true;
    }

    /// What the microphones hear: the face-mic PDM pair, and the RK809's ADC (ALSA's default
    /// capture on this board, which is where `robotd`'s ear records from) both take it.
    pub fn set_mic(&mut self, mic: crate::mic::Mic) {
        self.pdm.mic = Some(mic.clone());
        self.i2s1.mic = Some(mic);
    }
}

/// What DMAC1 reaches: DRAM, I2S1's FIFOs and the PDM's receive FIFO.
struct DmaBus<'a> {
    ram: &'a mut [u8],
    i2s: &'a mut I2sTdm,
    pdm: &'a mut Pdm,
}

impl Pl330Bus for DmaBus<'_> {
    fn read(&mut self, addr: u32, buf: &mut [u8]) -> bool {
        let a = u64::from(addr);
        if a == I2S1 + i2s_tdm::RXDR || a == PDM + PDM_RXFIFO_DATA {
            for w in buf.chunks_mut(4) {
                let v = if a == PDM + PDM_RXFIFO_DATA { self.pdm.read(PDM_RXFIFO_DATA) } else { self.i2s.read(i2s_tdm::RXDR) };
                w.copy_from_slice(&v.to_le_bytes()[..w.len()]);
            }
            return true;
        }
        match self.ram.get(addr as usize..addr as usize + buf.len()) {
            Some(s) => {
                buf.copy_from_slice(s);
                true
            }
            None => false,
        }
    }

    fn write(&mut self, addr: u32, data: &[u8]) -> bool {
        if u64::from(addr) == I2S1 + i2s_tdm::TXDR {
            for w in data.chunks(4) {
                let mut b = [0u8; 4];
                b[..w.len()].copy_from_slice(w);
                self.i2s.push(u32::from_le_bytes(b));
            }
            return true;
        }
        match self.ram.get_mut(addr as usize..addr as usize + data.len()) {
            Some(s) => {
                s.copy_from_slice(data);
                true
            }
            None => false,
        }
    }

    fn request(&mut self, peri: u8) -> bool {
        match peri {
            PERI_I2S1_TX => self.i2s.tx_request(),
            PERI_I2S1_RX => self.i2s.rx_request(),
            PERI_PDM_RX => self.pdm.request(),
            _ => false,
        }
    }
}
