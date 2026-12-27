//! Microchip MCP2518FD CAN FD controller on SPI (Linux `mcp251xfd`), the chip side: its SPI
//! instructions (RESET, READ, WRITE, and the CRC-checked READ_CRC, WRITE_CRC and WRITE_SAFE the
//! driver uses), the special function registers, the 2 KiB message RAM, and the FIFOs in it.
//!
//! The FIFOs are laid out in RAM as the chip does it: the transmit event FIFO (TEF) first when
//! CON.STEF is set, then the transmit queue when CON.TXQEN is set, then FIFO1..FIFO31 in order,
//! each FSIZE + 1 objects of its payload size. The host writes a transmit object at the TX FIFO's
//! user address and sets UINC and TXREQ; the frame goes out at once (`sent`, and into the TEF
//! with the object's sequence number and a timestamp), and the bus acknowledges it. In internal
//! loopback mode it comes back into the receive FIFO its filter selects. A frame from the bus
//! (`receive`) lands in the first receive FIFO whose enabled filter matches, with a timestamp of
//! the 40 MHz time base. The status flags, user addresses and FIFO indexes follow the counts, and
//! the INT pin is active (low) while an enabled interrupt is pending.
//!
//! Modes change at once. Bit timing is kept as written: frames take no bus time, and no error
//! counter moves (the bus is always good). The oscillator is ready as soon as it is enabled.

use std::collections::VecDeque;

pub const RAM_START: u16 = 0x400;
pub const RAM_SIZE: usize = 2048;
/// The time base: the 40 MHz system clock (the oscillator, no PLL).
pub const SYSCLK_HZ: u64 = 40_000_000;

const CON: u16 = 0x00;
const TBC: u16 = 0x10;
const TSCON: u16 = 0x14;
const INT: u16 = 0x1c;
const RXIF: u16 = 0x20;
const TXIF: u16 = 0x24;
const RXOVIF: u16 = 0x28;
const TXATIF: u16 = 0x2c;
const TXREQ: u16 = 0x30;
const TREC: u16 = 0x34;
const TEFCON: u16 = 0x40;
const TEFSTA: u16 = 0x44;
const TEFUA: u16 = 0x48;
const FIFO_BASE: u16 = 0x50;
const FLTCON: u16 = 0x1d0;
const FLTOBJ: u16 = 0x1f0;
const SFR_END: u16 = 0x2f0;
const OSC: u16 = 0xe00;
const IOCON: u16 = 0xe04;
const CRC: u16 = 0xe08;
const ECCCON: u16 = 0xe0c;
const ECCSTAT: u16 = 0xe10;
const DEVID: u16 = 0xe14;

// CON
const CON_RESET: u32 = 0x0498_0760;
const CON_REQOP_SHIFT: u32 = 24;
const CON_OPMOD_SHIFT: u32 = 21;
const CON_TXQEN: u32 = 1 << 20;
const CON_STEF: u32 = 1 << 19;
pub const MODE_MIXED: u8 = 0;
pub const MODE_SLEEP: u8 = 1;
pub const MODE_INT_LOOPBACK: u8 = 2;
pub const MODE_LISTENONLY: u8 = 3;
pub const MODE_CONFIG: u8 = 4;
pub const MODE_EXT_LOOPBACK: u8 = 5;
pub const MODE_CAN2_0: u8 = 6;
// INT
const INT_TXIF: u32 = 1 << 0;
const INT_RXIF: u32 = 1 << 1;
const INT_MODIF: u32 = 1 << 3;
const INT_TEFIF: u32 = 1 << 4;
const INT_SPICRCIF: u32 = 1 << 9;
const INT_RXOVIF: u32 = 1 << 11;
/// The flags software clears (IVMIF, WAKIF, CERRIF, SERRIF, MODIF, TBCIF); the others follow
/// their sources.
const INT_CLEARABLE: u32 = 0xf00c;
// FIFOCON, TEFCON
const CON_UINC: u32 = 1 << 8;
const CON_TXREQ: u32 = 1 << 9;
const CON_FRESET: u32 = 1 << 10;
const FIFO_TXEN: u32 = 1 << 7;
const FIFO_RXTSEN: u32 = 1 << 5;
const TEF_TSEN: u32 = 1 << 5;
const FSIZE_SHIFT: u32 = 24;
const PLSIZE_SHIFT: u32 = 29;
// FIFOSTA / TEFSTA flags (the low three are the interrupt enables' bits in FIFOCON/TEFCON)
const STA_NOT_EMPTY_OR_FULL: u32 = 1 << 0;
const STA_HALF: u32 = 1 << 1;
const STA_FULL_OR_EMPTY: u32 = 1 << 2;
const STA_RXOVIF: u32 = 1 << 3;
const FIFOCON_RXOVIE: u32 = 1 << 3;
// OSC
const OSC_PLLEN: u32 = 1 << 0;
const OSC_OSCDIS: u32 = 1 << 2;
const OSC_PLLRDY: u32 = 1 << 8;
const OSC_OSCRDY: u32 = 1 << 10;
const OSC_SCLKRDY: u32 = 1 << 12;
const OSC_RESET: u32 = 0x0000_0060;
// CRC
const CRC_CRCERRIF: u32 = 1 << 16;
const CRC_FERRIF: u32 = 1 << 17;
/// DEVID: MCP2518FD (ID 1), revision 4.
pub const DEVID_VALUE: u32 = 0x14;

// object flags
const FLAG_IDE: u32 = 1 << 4;
const FLAG_RTR: u32 = 1 << 5;
const FLAG_BRS: u32 = 1 << 6;
const FLAG_FDF: u32 = 1 << 7;

/// A CAN or CAN FD frame on the bus.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CanFrame {
    /// 11-bit (standard) or 29-bit (extended) identifier
    pub id: u32,
    pub extended: bool,
    pub rtr: bool,
    /// a CAN FD frame, and its bit rate switch
    pub fd: bool,
    pub brs: bool,
    pub data: Vec<u8>,
}
emu_core::snap_struct!(CanFrame { id, extended, rtr, fd, brs, data });

impl CanFrame {
    /// A classic data frame.
    pub fn new(id: u32, extended: bool, data: &[u8]) -> Self {
        Self { id, extended, data: data.to_vec(), ..Default::default() }
    }

    /// `cansend` syntax: `123#DEADBEEF` (standard), `12345678#00` (extended: eight hex
    /// digits), `123#R` (remote), `123##1DEADBEEF` (CAN FD; the digit after `##` is its flags,
    /// 1 = bit rate switch).
    pub fn parse(text: &str) -> Option<Self> {
        let (id, rest) = text.split_once('#')?;
        let extended = id.len() == 8;
        if id.len() != 3 && !extended { return None }
        let id = u32::from_str_radix(id, 16).ok().filter(|&v| v < if extended { 1 << 29 } else { 1 << 11 })?;
        let mut f = Self { id, extended, ..Default::default() };
        let hex = if let Some(fd) = rest.strip_prefix('#') {
            let mut c = fd.chars();
            let flags = c.next()?.to_digit(16)?;
            f.fd = true;
            f.brs = flags & 1 != 0;
            c.as_str()
        } else if rest.starts_with('R') && rest.len() <= 2 {
            f.rtr = true;
            return Some(f);
        } else {
            rest
        };
        let hex: String = hex.chars().filter(|c| *c != '.').collect();
        if hex.len() % 2 != 0 { return None }
        f.data = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok()).collect::<Option<_>>()?;
        if f.data.len() > if f.fd { 64 } else { 8 } || f.fd && dlc_of(f.data.len()).is_none() { return None }
        Some(f)
    }
}

impl std::fmt::Display for CanFrame {
    /// As `candump` prints it: `123   [4]  DE AD BE EF`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.extended { write!(f, "{:08X}", self.id)? } else { write!(f, "{:03X}", self.id)? }
        if self.rtr { return write!(f, "   [{}]  remote request", self.data.len()) }
        write!(f, "  {}[{}] ", if self.fd { "[FD]" } else { " " }, self.data.len())?;
        for b in &self.data { write!(f, " {b:02X}")? }
        Ok(())
    }
}

/// Payload bytes of a DLC (CAN FD lengths above 8).
fn dlc_len(dlc: u32, fd: bool) -> usize {
    const FD: [usize; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64];
    if fd { FD[dlc as usize & 15] } else { (dlc as usize & 15).min(8) }
}
fn dlc_of(len: usize) -> Option<u32> {
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64].iter().position(|&l| l == len).map(|d| d as u32)
}
/// Payload bytes of a PLSIZE field.
fn payload(plsize: u32) -> usize {
    [8, 12, 16, 20, 24, 32, 48, 64][(plsize & 7) as usize]
}

/// CRC-16 as the chip computes it over SPI (polynomial 0x8005, MSB first, initial 0xffff).
pub fn crc16(data: &[u8]) -> u16 {
    crc16_update(0xffff, data)
}
fn crc16_update(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x8005 } else { crc << 1 };
        }
    }
    crc
}

/// A FIFO's place in RAM and its fill (head: where the producer puts the next object, tail:
/// where the consumer takes it).
#[derive(Clone, Copy, Default)]
struct Ring {
    head: u8,
    tail: u8,
    count: u8,
}
emu_core::snap_struct!(Ring { head, tail, count });

/// One MCP2518FD.
pub struct Mcp2518fd {
    /// CON..FLTMASK31, as written (the computed ones are answered by `read_reg`)
    sfr: Vec<u32>,
    ram: Vec<u8>,
    osc: u32,
    iocon: u32,
    crc: u32,
    ecccon: u32,
    eccstat: u32,
    mode: u8,
    /// the latched, software-cleared INT flags (MODIF, ...)
    int_latched: u32,
    tef: Ring,
    /// TXQ (0) and FIFO1..31
    fifos: [Ring; 32],
    /// RX FIFOs that overflowed (RXOVIF), by FIFO number
    overflowed: u32,
    /// the time base: its value at `tbc_at` ns
    tbc: u32,
    tbc_at: u64,
    /// the last receive timestamp handed out (timestamps only move forward)
    last_ts: u32,
    now_ns: u64,
    /// the current SPI command's bytes (between chip select edges)
    frame: Vec<u8>,
    /// a running CRC over the command and the bytes read, for READ_CRC
    read_crc: u16,
    /// frames the chip put on the bus, for the board to take, and when (ns, its clock)
    pub sent: VecDeque<CanFrame>,
    pub sent_at: VecDeque<u64>,
    /// frames sent and received, and SPI CRC errors (for reports)
    pub tx_count: u64,
    pub rx_count: u64,
    pub crc_errors: u64,
    /// The INT pin (`int_active`), kept up to date: it only changes when a command ends (chip
    /// select inactive), a frame arrives or the chip resets, and a board looks at it after
    /// every device access. Not saved: rebuilt on restore.
    int_pin: bool,
}

impl Default for Mcp2518fd {
    fn default() -> Self {
        let mut c = Self {
            sfr: vec![0; SFR_END as usize / 4],
            ram: vec![0; RAM_SIZE],
            osc: 0,
            iocon: 0,
            crc: 0,
            ecccon: 0,
            eccstat: 0,
            mode: MODE_CONFIG,
            int_latched: 0,
            tef: Ring::default(),
            fifos: [Ring::default(); 32],
            overflowed: 0,
            tbc: 0,
            tbc_at: 0,
            last_ts: 0,
            now_ns: 0,
            frame: Vec::new(),
            read_crc: 0,
            sent: VecDeque::new(),
            sent_at: VecDeque::new(),
            tx_count: 0,
            rx_count: 0,
            crc_errors: 0,
            int_pin: false,
        };
        c.reset();
        c.refresh_int();
        c
    }
}

emu_core::snap_struct!(Mcp2518fd {
    osc, iocon, crc, ecccon, eccstat, mode, int_latched, tef, overflowed, tbc, tbc_at, last_ts, now_ns,
    frame, read_crc, sent, sent_at, tx_count, rx_count, crc_errors,
} fixed { sfr, ram, fifos } skip { int_pin } after |c| { c.refresh_int(); Ok(()) });

impl Mcp2518fd {
    /// The RESET instruction (and power-on): registers to their reset values, Configuration mode.
    fn reset(&mut self) {
        self.sfr.iter_mut().for_each(|r| *r = 0);
        self.sfr[CON as usize / 4] = CON_RESET;
        // TEFCON, TXQCON and FIFOCONs reset with FSIZE 0 and (FIFOCON) a payload of 8 bytes
        self.osc = OSC_RESET;
        self.iocon = 0x0300_0003;
        self.crc = 0;
        self.ecccon = 0;
        self.eccstat = 0;
        self.mode = MODE_CONFIG;
        self.int_latched = 0;
        self.reset_fifos();
        self.tbc = 0;
        self.tbc_at = self.now_ns;
    }

    fn reset_fifos(&mut self) {
        self.tef = Ring::default();
        self.fifos = [Ring::default(); 32];
        self.overflowed = 0;
    }

    /// The operation mode (CON.OPMOD).
    pub fn mode(&self) -> u8 {
        self.mode
    }

    /// The INT pin is driven low: an enabled interrupt is pending.
    pub fn int_active(&self) -> bool {
        self.int_pin
    }

    /// The INT pin from the registers and FIFOs (what `int_active` caches).
    fn int_from_state(&self) -> bool {
        let int = self.read_reg(INT);
        int & (int >> 16) & 0xffff != 0
    }

    /// Recompute the INT pin: after anything that may change a flag or an enable.
    fn refresh_int(&mut self) {
        self.int_pin = self.int_from_state();
    }

    /// Virtual time, for the time base and timestamps.
    pub fn clock(&mut self, now_ns: u64) {
        self.now_ns = self.now_ns.max(now_ns);
    }

    fn sfr(&self, reg: u16) -> u32 {
        self.sfr.get(reg as usize / 4).copied().unwrap_or(0)
    }

    fn time_base(&self) -> u32 {
        if self.sfr(TSCON) & (1 << 16) == 0 { return self.tbc }
        let prescale = (self.sfr(TSCON) & 0x3ff) as u64 + 1;
        let ticks = (self.now_ns.saturating_sub(self.tbc_at) as u128 * SYSCLK_HZ as u128 / 1_000_000_000) as u64 / prescale;
        self.tbc.wrapping_add(ticks as u32)
    }

    // ---------------------------------------------------------------- FIFO layout

    fn fifocon(&self, n: usize) -> u32 {
        self.sfr(FIFO_BASE + 0xc * n as u16)
    }
    /// FIFO n exists: FIFO1..31 always, the TXQ (0) only with CON.TXQEN.
    fn fifo_present(&self, n: usize) -> bool {
        n > 0 || self.sfr(CON) & CON_TXQEN != 0
    }
    fn fifo_is_tx(&self, n: usize) -> bool {
        n == 0 || self.fifocon(n) & FIFO_TXEN != 0
    }
    fn fifo_depth(&self, n: usize) -> u8 {
        ((self.fifocon(n) >> FSIZE_SHIFT) & 0x1f) as u8 + 1
    }
    fn fifo_obj_size(&self, n: usize) -> usize {
        let con = self.fifocon(n);
        let ts = if !self.fifo_is_tx(n) && con & FIFO_RXTSEN != 0 { 4 } else { 0 };
        8 + ts + payload(con >> PLSIZE_SHIFT)
    }
    fn tef_enabled(&self) -> bool {
        self.sfr(CON) & CON_STEF != 0
    }
    fn tef_depth(&self) -> u8 {
        ((self.sfr(TEFCON) >> FSIZE_SHIFT) & 0x1f) as u8 + 1
    }
    fn tef_obj_size(&self) -> usize {
        if self.sfr(TEFCON) & TEF_TSEN != 0 { 12 } else { 8 }
    }
    /// The RAM offset of FIFO n's first object (the TEF: `None`).
    fn base(&self, fifo: Option<usize>) -> usize {
        let mut at = 0;
        if self.tef_enabled() {
            if fifo.is_none() { return 0 }
            at += self.tef_depth() as usize * self.tef_obj_size();
        }
        let Some(n) = fifo else { return 0 };
        for k in 0..n {
            if self.fifo_present(k) { at += self.fifo_depth(k) as usize * self.fifo_obj_size(k) }
        }
        at
    }

    // ---------------------------------------------------------------- registers

    fn fifo_status(&self, n: usize) -> u32 {
        let r = self.fifos[n];
        let depth = self.fifo_depth(n);
        let mut s = 0;
        if self.fifo_is_tx(n) {
            if r.count < depth { s |= STA_NOT_EMPTY_OR_FULL }
            if r.count <= depth / 2 { s |= STA_HALF }
            if r.count == 0 { s |= STA_FULL_OR_EMPTY }
        } else {
            if r.count > 0 { s |= STA_NOT_EMPTY_OR_FULL }
            if r.count >= depth.div_ceil(2) { s |= STA_HALF }
            if r.count == depth { s |= STA_FULL_OR_EMPTY }
            if self.overflowed & (1 << n) != 0 { s |= STA_RXOVIF }
        }
        // FIFOCI: TX, the next object to transmit; RX, where the next frame goes
        s | (r.head as u32 % depth as u32) << 8
    }

    fn tef_status(&self) -> u32 {
        let (r, depth) = (self.tef, self.tef_depth());
        let mut s = 0;
        if r.count > 0 { s |= STA_NOT_EMPTY_OR_FULL }
        if r.count >= depth.div_ceil(2) { s |= STA_HALF }
        if r.count == depth { s |= STA_FULL_OR_EMPTY }
        s
    }

    /// FIFOs whose interrupt is pending (an enabled status flag), split into RX and TX.
    fn fifo_pending(&self) -> (u32, u32) {
        let (mut rx, mut tx) = (0, 0);
        for n in 0..32 {
            if !self.fifo_present(n) { continue }
            if self.fifo_status(n) & self.fifocon(n) & 7 != 0 {
                if self.fifo_is_tx(n) { tx |= 1 << n } else { rx |= 1 << n }
            }
        }
        (rx, tx)
    }

    fn rx_overflow_pending(&self) -> u32 {
        (0..32).filter(|&n| self.overflowed & (1 << n) != 0 && self.fifocon(n) & FIFOCON_RXOVIE != 0).fold(0, |m, n| m | 1 << n)
    }

    fn read_reg(&self, reg: u16) -> u32 {
        match reg {
            CON => (self.sfr(CON) & !(7 << CON_OPMOD_SHIFT)) | (self.mode as u32) << CON_OPMOD_SHIFT,
            TBC => self.time_base(),
            INT => {
                let (rx, tx) = self.fifo_pending();
                let mut f = self.int_latched;
                if rx != 0 { f |= INT_RXIF }
                if tx != 0 { f |= INT_TXIF }
                if self.tef_enabled() && self.tef_status() & self.sfr(TEFCON) & 7 != 0 { f |= INT_TEFIF }
                if self.rx_overflow_pending() != 0 { f |= INT_RXOVIF }
                if self.crc & (CRC_CRCERRIF | CRC_FERRIF) != 0 { f |= INT_SPICRCIF }
                (self.sfr(INT) & 0xffff_0000) | f
            }
            RXIF => self.fifo_pending().0,
            TXIF => self.fifo_pending().1,
            RXOVIF => self.rx_overflow_pending(),
            TXATIF | TXREQ | TREC => 0,
            TEFSTA => self.tef_status(),
            TEFUA => (self.base(None) + (self.tef.tail % self.tef_depth()) as usize * self.tef_obj_size()) as u32,
            r if (FIFO_BASE..FLTCON).contains(&r) => {
                let n = ((r - FIFO_BASE) / 0xc) as usize;
                match (r - FIFO_BASE) % 0xc {
                    0 => self.fifocon(n) & !(CON_UINC | CON_TXREQ | CON_FRESET),
                    4 => self.fifo_status(n),
                    _ => {
                        // the user address: TX, where the host writes next; RX, the next to read
                        let r = self.fifos[n];
                        let index = if self.fifo_is_tx(n) { r.tail.wrapping_add(r.count) } else { r.tail };
                        (self.base(Some(n)) + (index % self.fifo_depth(n)) as usize * self.fifo_obj_size(n)) as u32
                    }
                }
            }
            r if r < SFR_END => self.sfr(r),
            OSC => {
                let mut v = self.osc;
                if v & OSC_OSCDIS == 0 { v |= OSC_OSCRDY | OSC_SCLKRDY }
                if v & OSC_PLLEN != 0 { v |= OSC_PLLRDY }
                v
            }
            IOCON => self.iocon,
            CRC => self.crc,
            ECCCON => self.ecccon,
            ECCSTAT => self.eccstat,
            DEVID => DEVID_VALUE,
            _ => 0,
        }
    }

    fn read_byte(&self, addr: u16) -> u8 {
        if (RAM_START..RAM_START + RAM_SIZE as u16).contains(&addr) { return self.ram[(addr - RAM_START) as usize] }
        (self.read_reg(addr & !3) >> (8 * (addr & 3))) as u8
    }

    /// A write of the bytes `mask` selects.
    fn write_reg(&mut self, reg: u16, v: u32, mask: u32) {
        let merged = |old: u32| (old & !mask) | (v & mask);
        match reg {
            CON => {
                let con = merged(self.sfr(CON));
                self.sfr[0] = con;
                self.set_mode(((con >> CON_REQOP_SHIFT) & 7) as u8);
            }
            TBC => {
                self.tbc = merged(self.time_base());
                self.tbc_at = self.now_ns;
            }
            TSCON => {
                let t = self.time_base();
                self.sfr[TSCON as usize / 4] = merged(self.sfr(TSCON));
                self.tbc = t;
                self.tbc_at = self.now_ns;
            }
            INT => {
                // flags: a 0 written clears a clearable one; enables as written
                let low = mask & 0xffff;
                self.int_latched &= !(low & !v & INT_CLEARABLE);
                self.sfr[INT as usize / 4] = (self.sfr(INT) & !(mask & 0xffff_0000)) | (v & mask & 0xffff_0000);
            }
            TEFCON => {
                let con = merged(self.sfr(TEFCON));
                self.sfr[TEFCON as usize / 4] = con & !(CON_UINC | CON_FRESET);
                if con & CON_FRESET != 0 { self.tef = Ring::default() }
                if con & CON_UINC != 0 && self.tef.count > 0 {
                    self.tef.tail = (self.tef.tail + 1) % self.tef_depth();
                    self.tef.count -= 1;
                }
            }
            r if (FIFO_BASE..FLTCON).contains(&r) => {
                let n = ((r - FIFO_BASE) / 0xc) as usize;
                match (r - FIFO_BASE) % 0xc {
                    0 => self.write_fifocon(n, merged(self.fifocon(n))),
                    // FIFOSTA: a 0 written clears RXOVIF
                    4 if mask & STA_RXOVIF != 0 && v & STA_RXOVIF == 0 => self.overflowed &= !(1 << n),
                    _ => {}
                }
            }
            TEFSTA | TEFUA | RXIF | TXIF | RXOVIF | TXATIF | TXREQ | TREC => {}
            r if r < SFR_END => {
                let i = r as usize / 4;
                self.sfr[i] = merged(self.sfr[i]);
            }
            OSC => {
                self.osc = merged(self.osc) & 0x7f;
                // a write to OSC wakes a sleeping chip
                if self.mode == MODE_SLEEP { self.set_mode(MODE_CONFIG) }
            }
            IOCON => self.iocon = merged(self.iocon),
            CRC => {
                let c = merged(self.crc);
                // flags clear when written 0
                let flags = self.crc & !(mask & !v) & (CRC_CRCERRIF | CRC_FERRIF);
                self.crc = (c & 0xff00_0000) | flags | (self.crc & 0xffff);
            }
            ECCCON => self.ecccon = merged(self.ecccon),
            ECCSTAT => self.eccstat &= !(mask & !v & 6),
            _ => {}
        }
    }

    fn write_fifocon(&mut self, n: usize, con: u32) {
        let at = FIFO_BASE as usize / 4 + 3 * n;
        self.sfr[at] = con & !(CON_UINC | CON_TXREQ | CON_FRESET);
        if con & CON_FRESET != 0 {
            self.fifos[n] = Ring::default();
            self.overflowed &= !(1 << n);
        }
        let depth = self.fifo_depth(n);
        if con & CON_UINC != 0 {
            let tx = self.fifo_is_tx(n);
            let r = &mut self.fifos[n];
            if tx {
                if r.count < depth { r.count += 1 }
            } else if r.count > 0 {
                r.tail = (r.tail + 1) % depth;
                r.count -= 1;
            }
        }
        if con & CON_TXREQ != 0 && self.fifo_is_tx(n) { self.transmit(n) }
    }

    fn set_mode(&mut self, mode: u8) {
        if mode == self.mode { return }
        // only Configuration mode leads to the normal modes; the FIFOs reset in it
        if mode == MODE_CONFIG { self.reset_fifos() }
        self.mode = mode;
        self.int_latched |= INT_MODIF;
    }

    // ---------------------------------------------------------------- the bus

    /// Send every object queued in TX FIFO n.
    fn transmit(&mut self, n: usize) {
        if !matches!(self.mode, MODE_MIXED | MODE_CAN2_0 | MODE_INT_LOOPBACK | MODE_EXT_LOOPBACK) { return }
        let (depth, size, base) = (self.fifo_depth(n), self.fifo_obj_size(n), self.base(Some(n)));
        while self.fifos[n].count > 0 {
            let at = base + (self.fifos[n].tail % depth) as usize * size;
            // FIFOs configured past the 2 KiB of RAM (Linux's driver never does): nothing to send
            if at + size > RAM_SIZE { break }
            let word = |k: usize| u32::from_le_bytes(self.ram[at + 4 * k..at + 4 * k + 4].try_into().unwrap());
            let (id, flags) = (word(0), word(1));
            let frame = Self::frame_from(id, flags, &self.ram[at + 8..at + size]);
            let r = &mut self.fifos[n];
            r.tail = (r.tail + 1) % depth;
            r.head = r.tail;
            r.count -= 1;
            self.tx_count += 1;
            self.event(id, flags);
            if matches!(self.mode, MODE_INT_LOOPBACK | MODE_EXT_LOOPBACK) {
                self.store(&frame);
            }
            if self.mode != MODE_INT_LOOPBACK {
                self.sent.push_back(frame);
                self.sent_at.push_back(self.now_ns);
            }
        }
    }

    /// The TEF entry of a sent object: its ID, its flags (with the sequence number) and when.
    fn event(&mut self, id: u32, flags: u32) {
        if !self.tef_enabled() { return }
        let depth = self.tef_depth();
        if self.tef.count == depth { return } // TEFOVIF: not modelled, the driver keeps up
        let at = (self.tef.head % depth) as usize * self.tef_obj_size();
        if at + self.tef_obj_size() > RAM_SIZE { return }
        let ts = self.time_base();
        self.ram[at..at + 4].copy_from_slice(&id.to_le_bytes());
        self.ram[at + 4..at + 8].copy_from_slice(&flags.to_le_bytes());
        if self.tef_obj_size() == 12 { self.ram[at + 8..at + 12].copy_from_slice(&ts.to_le_bytes()) }
        self.tef.head = (self.tef.head + 1) % depth;
        self.tef.count += 1;
    }

    fn frame_from(id: u32, flags: u32, payload: &[u8]) -> CanFrame {
        let extended = flags & FLAG_IDE != 0;
        let fd = flags & FLAG_FDF != 0;
        let len = dlc_len(flags & 15, fd).min(payload.len());
        let id = if extended { (id & 0x7ff) << 18 | (id >> 11) & 0x3ffff } else { id & 0x7ff };
        CanFrame { id, extended, rtr: flags & FLAG_RTR != 0 && !fd, fd, brs: flags & FLAG_BRS != 0, data: if flags & FLAG_RTR != 0 && !fd { Vec::new() } else { payload[..len].to_vec() } }
    }

    /// A frame from the bus. False: the chip does not take it (not listening, or no filter
    /// and FIFO for it).
    pub fn receive(&mut self, frame: &CanFrame) -> bool {
        if !matches!(self.mode, MODE_MIXED | MODE_CAN2_0 | MODE_LISTENONLY | MODE_EXT_LOOPBACK) { return false }
        if frame.fd && self.mode == MODE_CAN2_0 { return false }
        let taken = self.store(frame);
        // a full FIFO overflows (RXOVIF) even when the frame is not taken
        self.refresh_int();
        taken
    }

    /// Into the receive FIFO of the first enabled filter that matches.
    fn store(&mut self, frame: &CanFrame) -> bool {
        // the object's ID field: SID in 10..0, EID in 28..11
        let id = if frame.extended { (frame.id >> 18) & 0x7ff | (frame.id & 0x3ffff) << 11 } else { frame.id & 0x7ff };
        let Some(n) = (0..32).find_map(|f| {
            let con = self.sfr(FLTCON + 4 * (f / 4) as u16) >> (8 * (f % 4));
            if con & 0x80 == 0 { return None }
            let obj = self.sfr(FLTOBJ + 8 * f as u16);
            let mask = self.sfr(FLTOBJ + 4 + 8 * f as u16);
            let ide_ok = mask & (1 << 30) == 0 || (obj & (1 << 30) != 0) == frame.extended;
            (ide_ok && (id ^ obj) & mask & 0x1fff_ffff == 0).then_some((con & 0x1f) as usize)
        }) else { return false };
        if n == 0 || self.fifo_is_tx(n) { return false }
        let (depth, size, base) = (self.fifo_depth(n), self.fifo_obj_size(n), self.base(Some(n)));
        if self.fifos[n].count == depth {
            self.overflowed |= 1 << n;
            return false;
        }
        let Some(dlc) = dlc_of(frame.data.len()).filter(|&d| frame.fd || d <= 8) else { return false };
        let mut flags = dlc;
        if frame.extended { flags |= FLAG_IDE }
        if frame.rtr { flags |= FLAG_RTR }
        if frame.fd { flags |= FLAG_FDF }
        if frame.brs { flags |= FLAG_BRS }
        let at = base + (self.fifos[n].head % depth) as usize * size;
        // a FIFO configured past the 2 KiB of RAM takes nothing
        if at + size > RAM_SIZE { return false }
        self.ram[at..at + size].iter_mut().for_each(|b| *b = 0);
        self.ram[at..at + 4].copy_from_slice(&id.to_le_bytes());
        self.ram[at + 4..at + 8].copy_from_slice(&flags.to_le_bytes());
        let mut data = at + 8;
        if self.fifocon(n) & FIFO_RXTSEN != 0 {
            // a later frame never has an earlier (or the same) timestamp. Frames the board hands
            // over at one instant get a tick each; otherwise the stamp is the time base, which wraps
            // every 107 s. (A plain max froze the stamps after a wrap, and Linux 6.12's mcp251xfd,
            // checking for erratum DS80000789E 6, then dropped every frame as older than the last.)
            let now = self.time_base();
            let ts = if self.last_ts.wrapping_sub(now) < 1 << 16 { self.last_ts.wrapping_add(1) } else { now };
            self.last_ts = ts;
            self.ram[data..data + 4].copy_from_slice(&ts.to_le_bytes());
            data += 4;
        }
        let len = frame.data.len().min(at + size - data);
        self.ram[data..data + len].copy_from_slice(&frame.data[..len]);
        let r = &mut self.fifos[n];
        r.head = (r.head + 1) % depth;
        r.count += 1;
        self.rx_count += 1;
        true
    }

    // ---------------------------------------------------------------- SPI

    fn command(&self) -> (u8, u16) {
        let cmd = u16::from_be_bytes([self.frame[0], self.frame[1]]);
        ((cmd >> 12) as u8, cmd & 0xfff)
    }

    /// The data bytes of a CRC command: a register access counts bytes, a RAM access words.
    fn crc_len(&self) -> usize {
        let (_, addr) = self.command();
        let len = self.frame[2] as usize;
        if (RAM_START..RAM_START + RAM_SIZE as u16).contains(&addr) { len * 4 } else { len }
    }

    /// The command ends (chip select inactive): writes take effect, if their CRC is good.
    fn finish(&mut self) {
        if self.frame.len() < 2 { return }
        let (instr, addr) = self.command();
        let data: Option<Vec<u8>> = match instr {
            0x0 => { self.reset(); None }
            0x2 => Some(self.frame[2..].to_vec()),
            0xa if self.frame.len() >= 3 => {
                let n = self.crc_len();
                self.checked(3 + n).then(|| self.frame[3..3 + n].to_vec())
            }
            0xc => self.checked(3).then(|| self.frame[2..3].to_vec()),
            _ => None,
        };
        let Some(data) = data else { return };
        // bytes into registers, a register at a time; RAM as it is
        let mut i = 0;
        while i < data.len() {
            let a = addr.wrapping_add(i as u16);
            if (RAM_START..RAM_START + RAM_SIZE as u16).contains(&a) {
                self.ram[(a - RAM_START) as usize] = data[i];
                i += 1;
                continue;
            }
            let reg = a & !3;
            let (mut v, mut mask) = (0u32, 0u32);
            while i < data.len() && addr.wrapping_add(i as u16) & !3 == reg {
                let shift = 8 * (addr.wrapping_add(i as u16) & 3);
                v |= (data[i] as u32) << shift;
                mask |= 0xff << shift;
                i += 1;
            }
            self.write_reg(reg, v, mask);
        }
    }

    /// The CRC after the first `n` bytes of the frame matches (else CRCERRIF, or FERRIF for a
    /// short frame).
    fn checked(&mut self, n: usize) -> bool {
        if self.frame.len() != n + 2 {
            self.crc |= CRC_FERRIF;
            self.crc_errors += 1;
            return false;
        }
        let crc = crc16(&self.frame[..n]);
        self.crc = (self.crc & !0xffff) | crc as u32;
        if u16::from_be_bytes([self.frame[n], self.frame[n + 1]]) != crc {
            self.crc |= CRC_CRCERRIF;
            self.crc_errors += 1;
            return false;
        }
        true
    }
}

impl crate::spi::SpiDevice for Mcp2518fd {
    fn clock(&mut self, now_ns: u64) {
        Mcp2518fd::clock(self, now_ns)
    }
    fn irq(&self) -> bool {
        self.int_active()
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
    fn select(&mut self, active: bool) {
        if !active {
            self.finish();
            self.refresh_int();
        }
        self.frame.clear();
    }

    fn transfer(&mut self, mosi: u8) -> u8 {
        self.frame.push(mosi);
        let i = self.frame.len() - 1;
        if i < 2 { return 0 }
        let (instr, addr) = self.command();
        match instr {
            0x3 => self.read_byte(addr.wrapping_add(i as u16 - 2)),
            0xb => {
                if i == 2 {
                    self.read_crc = crc16(&self.frame[..3]);
                    return 0;
                }
                let n = self.crc_len();
                if i < 3 + n {
                    let b = self.read_byte(addr.wrapping_add(i as u16 - 3));
                    self.read_crc = crc16_update(self.read_crc, &[b]);
                    b
                } else if i == 3 + n {
                    (self.read_crc >> 8) as u8
                } else if i == 4 + n {
                    self.read_crc as u8
                } else {
                    0
                }
            }
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spi::SpiDevice;

    /// One SPI command, chip select around it; the bytes that came back.
    fn xfer(c: &mut Mcp2518fd, out: &[u8]) -> Vec<u8> {
        c.select(true);
        let back = out.iter().map(|&b| c.transfer(b)).collect();
        c.select(false);
        back
    }
    fn cmd(instr: u16, addr: u16) -> [u8; 2] {
        (instr << 12 | addr).to_be_bytes()
    }
    /// Linux's `regmap_read` with CRC (READ_CRC: 4 bytes of a register, or 1 word of RAM), checking
    /// the CRC.
    fn read(c: &mut Mcp2518fd, addr: u16) -> u32 {
        let mut out = cmd(0xb, addr).to_vec();
        out.push(if (RAM_START..RAM_START + RAM_SIZE as u16).contains(&addr) { 1 } else { 4 });
        out.extend([0; 6]);
        let back = xfer(c, &out);
        let mut crc_in = out[..3].to_vec();
        crc_in.extend(&back[3..7]);
        assert_eq!(u16::from_be_bytes([back[7], back[8]]), crc16(&crc_in), "read CRC at {addr:#x}");
        u32::from_le_bytes(back[3..7].try_into().unwrap())
    }
    /// WRITE_CRC of the bytes `data` at `addr`.
    fn write_bytes(c: &mut Mcp2518fd, addr: u16, data: &[u8]) {
        let mut out = cmd(0xa, addr).to_vec();
        let ram = (RAM_START..RAM_START + RAM_SIZE as u16).contains(&addr);
        out.push(if ram { data.len() / 4 } else { data.len() } as u8);
        out.extend(data);
        let crc = crc16(&out);
        out.extend(crc.to_be_bytes());
        xfer(c, &out);
    }
    fn write(c: &mut Mcp2518fd, addr: u16, v: u32) {
        write_bytes(c, addr, &v.to_le_bytes());
    }
    /// WRITE_SAFE: one byte.
    fn write_safe(c: &mut Mcp2518fd, addr: u16, b: u8) {
        let mut out = cmd(0xc, addr).to_vec();
        out.push(b);
        let crc = crc16(&out);
        out.extend(crc.to_be_bytes());
        xfer(c, &out);
    }

    /// What `mcp251xfd_chip_start` sets up for classic CAN: TEF of 8 with timestamps, one RX
    /// FIFO (1) of 16 with timestamps, the TX FIFO (2) of 8; filter 0 to FIFO 1; then `mode`.
    fn started(mode: u8) -> Mcp2518fd {
        let mut c = Mcp2518fd::default();
        write(&mut c, TSCON, 1 << 16);
        write(&mut c, CON, (MODE_CONFIG as u32) << 24 | CON_STEF | 1 << 17 | 1 << 16 | 0x760);
        write(&mut c, TEFCON, 7 << 24 | TEF_TSEN | 1 << 3 | 1);
        write(&mut c, FIFO_BASE + 0xc * 2, 7 << 24 | FIFO_TXEN | 1 << 4);
        write(&mut c, FIFO_BASE + 0xc, 15 << 24 | FIFO_RXTSEN | 1 << 3 | 1);
        write(&mut c, FLTCON, 0x81);
        write(&mut c, INT, 0x3b13_0000);
        write(&mut c, CON, (mode as u32) << 24 | CON_STEF | 1 << 17 | 1 << 16 | 0x760);
        // MODIF from the mode change, cleared as the IRQ handler does
        write_bytes(&mut c, INT, &[!(INT_MODIF as u8), 0xff]);
        c
    }

    /// `mcp251xfd_tx_obj_from_skb` + the RTS write: an object at the TX FIFO's user address,
    /// then UINC and TXREQ.
    fn send(c: &mut Mcp2518fd, frame: &CanFrame, seq: u32) {
        let ua = read(c, FIFO_BASE + 0xc * 2 + 8) as u16;
        let id = if frame.extended { (frame.id >> 18) | (frame.id & 0x3ffff) << 11 } else { frame.id };
        let flags = dlc_of(frame.data.len()).unwrap() | if frame.extended { FLAG_IDE } else { 0 } | seq << 9;
        let mut obj = id.to_le_bytes().to_vec();
        obj.extend(flags.to_le_bytes());
        obj.extend(&frame.data);
        obj.resize(16, 0);
        write_bytes(c, RAM_START + ua, &obj);
        write_safe(c, FIFO_BASE + 0xc * 2 + 1, ((CON_UINC | CON_TXREQ) >> 8) as u8);
    }

    #[test]
    fn crc_matches_linux_table() {
        // mcp251xfd_crc16_table[1] and [2]: one byte 0x01 / 0x02 from a zero CRC
        assert_eq!(crc16_update(0, &[1]), 0x8005);
        assert_eq!(crc16_update(0, &[2]), 0x800f);
        assert_eq!(crc16_update(0, &[0xff]), 0x0202);
    }

    #[test]
    fn resets_to_configuration_mode_with_the_oscillator_ready() {
        let mut c = Mcp2518fd::default();
        xfer(&mut c, &[0, 0]);
        let osc = read(&mut c, OSC);
        assert_eq!(osc & (OSC_OSCRDY | 0x60 | OSC_PLLRDY), OSC_OSCRDY | 0x60, "softreset check");
        assert_eq!((read(&mut c, CON) >> 21) & 7, MODE_CONFIG as u32);
        // model detection: LPMEN sticks on an MCP2518FD
        write_safe(&mut c, OSC, 0x68);
        assert_eq!(read(&mut c, OSC) & 8, 8);
        assert_eq!(read(&mut c, DEVID), 0x14);
    }

    #[test]
    fn plain_reads_and_writes_and_a_bad_crc() {
        let mut c = Mcp2518fd::default();
        let mut w = cmd(0x2, 0x1f0).to_vec();
        w.extend([1, 2, 3, 4]);
        xfer(&mut c, &w);
        let back = xfer(&mut c, &[0x31, 0xf0, 0, 0, 0, 0]);
        assert_eq!(&back[2..], &[1, 2, 3, 4]);
        // a write whose CRC is wrong changes nothing and raises SPICRCIF
        let mut out = cmd(0xa, 0x1f0).to_vec();
        out.extend([4, 9, 9, 9, 9, 0, 0]);
        xfer(&mut c, &out);
        assert_eq!(read(&mut c, 0x1f0), 0x0403_0201);
        assert_ne!(read(&mut c, CRC) & CRC_CRCERRIF, 0);
        assert_ne!(read(&mut c, INT) & INT_SPICRCIF, 0);
    }

    #[test]
    fn mode_requests_take_effect_and_raise_modif() {
        let mut c = Mcp2518fd::default();
        write(&mut c, INT, 1 << 19);
        write(&mut c, CON, (MODE_CAN2_0 as u32) << 24);
        assert_eq!((read(&mut c, CON) >> 21) & 7, 6);
        assert!(c.int_active(), "MODIF enabled");
        write_bytes(&mut c, INT, &[!(INT_MODIF as u8), 0xff]);
        assert!(!c.int_active());
    }

    #[test]
    fn a_sent_frame_goes_out_and_into_the_tef() {
        let mut c = started(MODE_CAN2_0);
        assert!(!c.int_active());
        let f = CanFrame::new(0x123, false, &[0xde, 0xad, 0xbe, 0xef]);
        send(&mut c, &f, 0);
        assert_eq!(c.sent.pop_front(), Some(f));
        // TEFIF, one object; the TX FIFO's index moved on
        assert!(c.int_active());
        assert_ne!(read(&mut c, INT) & INT_TEFIF, 0);
        assert_eq!(read(&mut c, FIFO_BASE + 0xc * 2 + 4) >> 8 & 0x1f, 1, "FIFOCI");
        assert_eq!(read(&mut c, TEFUA), 0);
        let tef = (0..3).map(|k| read(&mut c, RAM_START + 4 * k)).collect::<Vec<_>>();
        assert_eq!(tef[0], 0x123);
        assert_eq!(tef[1] & 15, 4);
        write_safe(&mut c, TEFCON + 1, 1);
        assert_eq!(read(&mut c, TEFUA), 12);
        assert!(!c.int_active());
        // the user address of the TX FIFO follows the tail: TEF (8 x 12) + RX (16 x 20) + 1 x 16
        assert_eq!(read(&mut c, FIFO_BASE + 0xc * 2 + 8), 96 + 320 + 16);
    }

    #[test]
    fn receive_timestamps_wrap_with_the_time_base() {
        // 2^32 ticks of 40 MHz: the time base wraps 107.37 s after it starts
        let mut c = started(MODE_CAN2_0);
        let mut stamp = |c: &mut Mcp2518fd, at_ns: u64| {
            c.clock(at_ns);
            assert!(c.receive(&CanFrame::new(0x7, false, &[])));
            let ua = read(c, FIFO_BASE + 0xc + 8);
            let ts = read(c, RAM_START + ua as u16 + 8);
            write_safe(c, FIFO_BASE + 0xc + 1, 1);
            ts
        };
        let before = stamp(&mut c, 107_000_000_000);
        assert_eq!(before, 4_280_000_000);
        // 1 s after the wrap the stamp is the counter's value then, as on the chip: not the
        // frozen 4_280_000_001 that Linux would take for an old frame
        let after = stamp(&mut c, 108_374_182_400);
        assert_eq!(after, 40_000_000, "the time base, wrapped");
        assert!((after.wrapping_sub(before) as i32) > 0, "later, as a 32-bit counter compares");
        // and a frame at the same instant still gets the next tick
        assert_eq!(stamp(&mut c, 108_374_182_400), after + 1);
    }

    #[test]
    fn a_received_frame_lands_in_the_rx_fifo_with_a_later_timestamp() {
        let mut c = started(MODE_CAN2_0);
        c.clock(1_000_000);
        let f = CanFrame::new(0x1234567, true, &[1, 2, 3]);
        assert!(c.receive(&f));
        assert!(c.receive(&CanFrame::new(0x7, false, &[])));
        assert_ne!(read(&mut c, INT) & INT_RXIF, 0);
        assert_eq!(read(&mut c, RXIF), 1 << 1);
        let sta = read(&mut c, FIFO_BASE + 0xc + 4);
        assert_eq!(sta & 1, 1);
        assert_eq!(sta >> 8 & 0x1f, 2, "FIFOCI: the next frame's place");
        let ua = read(&mut c, FIFO_BASE + 0xc + 8);
        assert_eq!(ua, 96, "after the TEF");
        let obj: Vec<u32> = (0..5).map(|k| read(&mut c, RAM_START + ua as u16 + 4 * k)).collect();
        assert_eq!(Mcp2518fd::frame_from(obj[0], obj[1], &obj[3].to_le_bytes()), f);
        let ts0 = obj[2];
        assert_eq!(ts0, 40_000, "1 ms at 40 MHz");
        write_safe(&mut c, FIFO_BASE + 0xc + 1, 1);
        let ua = read(&mut c, FIFO_BASE + 0xc + 8);
        assert_eq!(ua, 96 + 20);
        assert_eq!(read(&mut c, RAM_START + ua as u16 + 8), ts0 + 1, "same instant: one tick later");
        write_safe(&mut c, FIFO_BASE + 0xc + 1, 1);
        assert!(!c.int_active());
    }

    #[test]
    fn internal_loopback_receives_what_it_sends_and_puts_nothing_on_the_bus() {
        let mut c = started(MODE_INT_LOOPBACK);
        let f = CanFrame::new(0x42, false, &[7; 8]);
        send(&mut c, &f, 0);
        assert!(c.sent.is_empty());
        assert_eq!(read(&mut c, RXIF), 1 << 1);
        assert_ne!(read(&mut c, INT) & INT_TEFIF, 0);
    }

    #[test]
    fn a_full_rx_fifo_overflows_and_configuration_mode_resets_the_fifos() {
        let mut c = started(MODE_CAN2_0);
        for k in 0..16 { assert!(c.receive(&CanFrame::new(k, false, &[]))) }
        assert!(!c.receive(&CanFrame::new(99, false, &[])));
        assert_ne!(read(&mut c, INT) & INT_RXOVIF, 0);
        assert_eq!(read(&mut c, FIFO_BASE + 0xc + 4) & 7, 7, "not empty, half, full");
        write(&mut c, CON, (MODE_CONFIG as u32) << 24 | CON_STEF);
        assert_eq!(read(&mut c, FIFO_BASE + 0xc + 4) & 0xf, 0);
        assert!(!c.receive(&CanFrame::new(1, false, &[])), "not on the bus in Configuration mode");
    }

    /// FIFOs configured past the chip's 2 KiB of RAM (32 objects of 64 bytes) neither receive
    /// nor send past it, and the emulator does not fall over.
    #[test]
    fn fifos_past_the_ram_are_harmless() {
        let mut c = Mcp2518fd::default();
        write(&mut c, CON, (MODE_CONFIG as u32) << 24 | CON_STEF | 0x760);
        write(&mut c, TEFCON, 31 << 24 | TEF_TSEN);
        write(&mut c, FIFO_BASE + 0xc, 31 << 24 | 7 << PLSIZE_SHIFT | FIFO_RXTSEN);
        write(&mut c, FIFO_BASE + 0xc * 2, 31 << 24 | 7 << PLSIZE_SHIFT | FIFO_TXEN);
        write(&mut c, FLTCON, 0x81);
        write(&mut c, CON, (MODE_MIXED as u32) << 24 | CON_STEF | 0x760);
        let taken = (0..32).filter(|&k| c.receive(&CanFrame::new(k, false, &[k as u8; 8]))).count();
        assert!(taken > 0 && taken < 32, "{taken} of 32 fit");
        c.fifos[2].count = 32;
        c.transmit(2);
        assert!(c.sent.is_empty(), "the TX FIFO starts past the RAM");
    }

    /// The INT pin is kept, not computed when the board looks: after every SPI command, frame
    /// and reset it must be what the registers and FIFOs say, change exactly when an enabled
    /// flag comes or goes, and not move on reads.
    #[test]
    fn the_kept_int_pin_follows_the_registers_and_fifos() {
        fn check(c: &Mcp2518fd, want: bool, what: &str) {
            assert_eq!(c.int_active(), c.int_from_state(), "{what}: the kept pin is stale");
            assert_eq!(c.int_active(), want, "{what}");
        }
        let mut c = Mcp2518fd::default();
        check(&c, false, "after reset");
        write(&mut c, INT, 1 << 19);
        write(&mut c, CON, (MODE_CAN2_0 as u32) << 24);
        check(&c, true, "MODIF, enabled");
        write_bytes(&mut c, INT, &[!(INT_MODIF as u8), 0xff]);
        check(&c, false, "MODIF cleared");
        let mut c = started(MODE_CAN2_0);
        check(&c, false, "started");
        // reads (plain and CRC-checked) of the flags leave the pin alone
        for _ in 0..3 { read(&mut c, INT); read(&mut c, RXIF); xfer(&mut c, &[0xb0, INT as u8, 4, 0, 0, 0, 0, 0, 0]); }
        check(&c, false, "reads");
        assert!(c.receive(&CanFrame::new(0x10, false, &[1])));
        check(&c, true, "a frame in the RX FIFO (RXIF, enabled)");
        read(&mut c, FIFO_BASE + 0xc + 8);
        check(&c, true, "reading the user address does not take the frame");
        // the RX FIFO's not-empty enable off: the frame is still there, the pin goes inactive
        write(&mut c, FIFO_BASE + 0xc, 15 << 24 | FIFO_RXTSEN | 1 << 3);
        check(&c, false, "RX not-empty interrupt disabled");
        write(&mut c, FIFO_BASE + 0xc, 15 << 24 | FIFO_RXTSEN | 1 << 3 | 1);
        check(&c, true, "enabled again");
        write_safe(&mut c, FIFO_BASE + 0xc + 1, 1);
        check(&c, false, "UINC took the frame");
        let f = CanFrame::new(0x123, false, &[0xde, 0xad]);
        send(&mut c, &f, 0);
        check(&c, true, "TEFIF after a send");
        write_safe(&mut c, TEFCON + 1, 1);
        check(&c, false, "the TEF object taken");
        // overflow: RXOVIF stays after the FIFO is emptied, until its flag is cleared
        for k in 0..16 { assert!(c.receive(&CanFrame::new(k, false, &[]))) }
        assert!(!c.receive(&CanFrame::new(99, false, &[])));
        for _ in 0..16 { write_safe(&mut c, FIFO_BASE + 0xc + 1, 1) }
        check(&c, true, "RXOVIF after the FIFO is empty again");
        write_safe(&mut c, FIFO_BASE + 0xc + 4, !(STA_RXOVIF as u8));
        check(&c, false, "RXOVIF cleared");
        // a write with a bad CRC raises SPICRCIF (`started` enables it, as the driver does)
        let mut out = cmd(0xa, 0x1f0).to_vec();
        out.extend([4, 9, 9, 9, 9, 0, 0]);
        xfer(&mut c, &out);
        assert_ne!(read(&mut c, INT) >> 16 & INT_SPICRCIF, 0);
        check(&c, true, "SPICRCIF");
        // a chip that is not listening takes nothing and the pin stays
        let mut c = Mcp2518fd::default();
        assert!(!c.receive(&CanFrame::new(1, false, &[])));
        check(&c, false, "configuration mode");
        // RESET puts the pin back to the reset state
        let mut c = started(MODE_CAN2_0);
        assert!(c.receive(&CanFrame::new(0x10, false, &[1])));
        check(&c, true, "a frame");
        xfer(&mut c, &[0, 0]);
        check(&c, false, "RESET");
    }

    /// A restored chip's pin comes from the restored state (it is not in the snapshot, whose
    /// format the kept pin does not change).
    #[test]
    fn a_restored_chip_rebuilds_its_int_pin() {
        use emu_core::snap::{Snap, R, W};
        let mut c = started(MODE_CAN2_0);
        assert!(c.receive(&CanFrame::new(0x10, false, &[1])));
        assert!(c.int_active());
        let mut w = W::default();
        c.save(&mut w);
        let mut fresh = Mcp2518fd::default();
        assert!(!fresh.int_active());
        fresh.load(&mut R::new(&w.0)).unwrap();
        assert!(fresh.int_active(), "rebuilt on restore");
        let mut again = W::default();
        fresh.save(&mut again);
        assert_eq!(again.0, w.0, "the same snapshot");
        // and the other way: an idle chip restored over a busy one
        let idle = started(MODE_CAN2_0);
        let mut w = W::default();
        idle.save(&mut w);
        c.load(&mut R::new(&w.0)).unwrap();
        assert!(!c.int_active());
    }

    #[test]
    fn cansend_syntax() {
        assert_eq!(CanFrame::parse("123#DEADBEEF"), Some(CanFrame::new(0x123, false, &[0xde, 0xad, 0xbe, 0xef])));
        assert_eq!(CanFrame::parse("12345678#00"), Some(CanFrame::new(0x1234_5678, true, &[0])));
        assert_eq!(CanFrame::parse("7FF#").map(|f| f.data.len()), Some(0));
        assert!(CanFrame::parse("123#R").unwrap().rtr);
        let fd = CanFrame::parse("123##10011223344556677").unwrap();
        assert!(fd.fd && fd.brs && fd.data.len() == 8);
        assert_eq!(CanFrame::parse("123##1001122334455667788"), None, "9 bytes: no CAN FD length");
        for bad in ["800#00", "123#123", "123#000102030405060708", "1234#00", "xyz#00"] { assert_eq!(CanFrame::parse(bad), None, "{bad}") }
        assert_eq!(CanFrame::new(0x123, false, &[0xde, 0xad]).to_string(), "123   [2]  DE AD");
    }
}
