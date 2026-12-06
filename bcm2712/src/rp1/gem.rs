//! The RP1's Gigabit Ethernet MAC: a Cadence GEM (Linux `macb`, "raspberrypi,rp1-gem") at
//! RP1 offset 0x100000, with a BCM54213PE PHY at MDIO address 1, as on the Raspberry Pi 5.
//!
//! What the driver (drivers/net/ethernet/cadence/macb_main.c, rpi-6.18.y) finds in the design
//! configuration registers decides how it drives the MAC; they say: a GEM (MID IDNUM 7), one
//! queue, 64-bit DMA addresses (DCFG6 DAW64: 16-byte descriptors), a timestamp unit (DCFG5 TSU:
//! with `CONFIG_MACB_USE_HWSTAMP` the descriptors grow by 8 bytes, DMACFG RXEXT/TXEXT), packet
//! buffers (so TX checksum offload and scatter-gather), no PCS, no LSO, interrupt status cleared
//! by writing ones (DCFG1 IRQCOR = 0).
//!
//! - Transmit: NCR TSTART sends frames from the transmit pointer (TBQP when transmit was
//!   enabled or the register was written) until a descriptor whose USED bit is set; a frame's
//!   buffers run to the one with LAST. The USED bit goes back into each frame's first
//!   descriptor, TSR TXCOMP and ISR TCOMP are raised. With DMACFG TXCOEN the TCP/UDP checksum
//!   is filled in (the driver zeroes it); a frame with NOCRC carries its own FCS, which is
//!   dropped.
//! - Receive: a frame from the network goes to the descriptor at the receive pointer if its
//!   USED bit is clear: data at the buffer + NCFGR RBOF, the word-0 USED bit set, the length
//!   with SOF and EOF in word 1, ISR RCOMP. No free descriptor: the frame waits (ISR RXUBR).
//! - The PHY reports a 1000BASE-T full-duplex link; wire timing is not modelled.
use std::collections::VecDeque;

pub const SIZE: usize = 0x4000;
/// Bus addresses of the RP1's DMA: RAM is at 0x10_0000_0000 behind `pcie2`'s inbound window.
pub const DMA_BASE: u64 = 0x10_0000_0000;

const NCR: usize = 0x000;
const NCFGR: usize = 0x004;
const NSR: usize = 0x008;
const DMACFG: usize = 0x010;
const TSR: usize = 0x014;
const RBQP: usize = 0x018;
const TBQP: usize = 0x01c;
const RSR: usize = 0x020;
const ISR: usize = 0x024;
const IER: usize = 0x028;
const IDR: usize = 0x02c;
const IMR: usize = 0x030;
const MAN: usize = 0x034;
const MID: usize = 0x0fc;
const TXCNT: usize = 0x108;
const RXCNT: usize = 0x158;
const DCFG1: usize = 0x280;
const DCFG2: usize = 0x284;
const DCFG5: usize = 0x290;
const DCFG6: usize = 0x294;
const TBQPH: usize = 0x4c8;
const RBQPH: usize = 0x4d4;

const NCR_RE: u32 = 1 << 2;
const NCR_TE: u32 = 1 << 3;
const NCR_CLRSTAT: u32 = 1 << 5;
const NCR_TSTART: u32 = 1 << 9;
const NCR_THALT: u32 = 1 << 10;

const ISR_MFD: u32 = 1 << 0;
const ISR_RCOMP: u32 = 1 << 1;
const ISR_RXUBR: u32 = 1 << 2;
const ISR_TCOMP: u32 = 1 << 7;
/// the interrupt bits that exist (IMR reads the masked ones among them)
const ISR_ALL: u32 = 0x3fff_ffff;

const TX_LAST: u32 = 1 << 15;
const TX_NOCRC: u32 = 1 << 16;
const TX_WRAP: u32 = 1 << 30;
const TX_USED: u32 = 1 << 31;
const RX_USED: u32 = 1 << 0;
const RX_WRAP: u32 = 1 << 1;
const RX_SOF: u32 = 1 << 14;
const RX_EOF: u32 = 1 << 15;
const RX_MULTICAST: u32 = 1 << 30;
const RX_BROADCAST: u32 = 1 << 31;

const DMACFG_TXCOEN: u32 = 1 << 11;
const DMACFG_RXEXT: u32 = 1 << 28;
const DMACFG_TXEXT: u32 = 1 << 29;
const DMACFG_ADDR64: u32 = 1 << 30;

/// The PHY's MDIO address (the device tree's `ethernet-phy@1`).
const PHY_ADDR: u32 = 1;

pub struct Gem {
    regs: Vec<u32>,
    isr: u32,
    /// interrupts enabled through IER (IMR reads the complement)
    ier: u32,
    /// the descriptor the transmitter and receiver use next (bus addresses)
    tx_ptr: u64,
    rx_ptr: u64,
    phy: [u16; 32],
    /// frames from the network waiting for a receive descriptor
    pub rx_queue: VecDeque<Vec<u8>>,
    /// frames the guest sent (drained by the machine)
    pub tx_out: Vec<Vec<u8>>,
    pub tx_frames: u64,
    pub rx_frames: u64,
    pub trace: bool,
}

impl Default for Gem {
    fn default() -> Self { Self::new() }
}

/// RAM offset of bus address `a`, `len` bytes, if it is in RAM.
fn ram_range(ram: &[u8], a: u64, len: usize) -> Option<std::ops::Range<usize>> {
    let o = usize::try_from(a.checked_sub(DMA_BASE)?).ok()?;
    let end = o.checked_add(len)?;
    (end <= ram.len()).then_some(o..end)
}
// (descriptor addresses are the guest's: they wrap instead of overflowing)
fn rd32(ram: &[u8], a: u64) -> u32 { ram_range(ram, a, 4).map_or(0, |r| u32::from_le_bytes(ram[r].try_into().unwrap())) }
fn wr32(ram: &mut [u8], a: u64, v: u32) { if let Some(r) = ram_range(ram, a, 4) { ram[r].copy_from_slice(&v.to_le_bytes()); } }

impl Gem {
    pub fn new() -> Self {
        let mut g = Gem { regs: vec![0; SIZE / 4], isr: 0, ier: 0, tx_ptr: 0, rx_ptr: 0, phy: [0; 32], rx_queue: VecDeque::new(), tx_out: Vec::new(),
                          tx_frames: 0, rx_frames: 0, trace: false };
        g.reset_phy();
        g
    }

    fn reset_phy(&mut self) {
        // BCM54213PE: link up, autonegotiation complete, 1000BASE-T full-duplex partner
        self.phy = [0; 32];
        self.phy[0x00] = 0x1140; // BMCR: autoneg enable, full duplex, 1000 Mb/s
        self.phy[0x01] = 0x796d; // BMSR: 10/100 capabilities, ext status, AN complete, link up
        self.phy[0x02] = 0x600d; // PHYSID1
        self.phy[0x03] = 0x84a2; // PHYSID2 (BCM54213PE)
        self.phy[0x04] = 0x01e1; // ANAR
        self.phy[0x05] = 0xc5e1; // ANLPAR: partner 10/100 full/half, ack
        self.phy[0x06] = 0x000f; // ANER
        self.phy[0x09] = 0x0300; // CTRL1000: advertise 1000 full/half
        self.phy[0x0a] = 0x7c00; // STAT1000: partner 1000 full/half, local/remote receiver ok
        self.phy[0x0f] = 0x3000; // ESTATUS: 1000BASE-T full/half
    }

    fn reg(&self, o: usize) -> u32 { self.regs[o / 4] }

    /// The interrupt line (to the RP1's interrupt 6, RP1_INT_ETH).
    pub fn irq(&self) -> bool { self.isr & self.ier != 0 }

    /// Whether the receiver takes frames (a frame for a stopped receiver is not queued).
    pub fn receiving(&self) -> bool { self.reg(NCR) & NCR_RE != 0 }

    fn desc_size(&self, ext: u32) -> u64 {
        let d = self.reg(DMACFG);
        8 + if d & DMACFG_ADDR64 != 0 { 8 } else { 0 } + if d & ext != 0 { 8 } else { 0 }
    }

    /// The buffer address in the descriptor at `d` (word 0, and word 2 with 64-bit addressing).
    fn buffer(&self, ram: &[u8], d: u64, low_mask: u32) -> u64 {
        let hi = if self.reg(DMACFG) & DMACFG_ADDR64 != 0 { (rd32(ram, d.wrapping_add(8)) as u64) << 32 } else { 0 };
        hi | (rd32(ram, d) & !low_mask) as u64
    }

    fn base(&self, lo: usize, hi: usize) -> u64 {
        let h = if self.reg(DMACFG) & DMACFG_ADDR64 != 0 { (self.reg(hi) as u64) << 32 } else { 0 };
        h | (self.reg(lo) & !3) as u64
    }

    pub fn read(&mut self, off: u64) -> u32 {
        let o = off as usize & (SIZE - 4);
        match o {
            NSR => 1 << 2 | 1 << 1, // the MDIO logic is idle; MDIO in high
            // only enabled causes show (macb's handler loops until ISR reads 0 and never clears
            // the ones it does not handle, such as management-frame-done)
            ISR => self.isr & self.ier,
            IMR => !self.ier & ISR_ALL,
            RBQP => self.rx_ptr as u32,
            TBQP => self.tx_ptr as u32,
            MID => 0x0007_0109,
            // one queue, no PCS, IRQCOR 0 (ISR bits clear on a write of 1), 64-bit data bus
            DCFG1 => 2 << 25 | 1,
            // RX and TX packet buffers
            DCFG2 => 1 << 20 | 1 << 21,
            DCFG5 => 1 << 8,                 // a timestamp unit
            DCFG6 => 1 << 23,                // 64-bit addresses, queue 0 only, no LSO
            _ => self.reg(o),
        }
    }

    pub fn write(&mut self, off: u64, v: u32, ram: &mut [u8]) {
        let o = off as usize & (SIZE - 4);
        match o {
            NCR => {
                let old = self.reg(NCR);
                if v & NCR_CLRSTAT != 0 { for r in &mut self.regs[0x100 / 4..0x1b4 / 4] { *r = 0; } }
                self.regs[NCR / 4] = v & !(NCR_TSTART | NCR_THALT | NCR_CLRSTAT);
                // a stopped transmitter or receiver starts again at its queue's base
                if v & NCR_TE == 0 { self.tx_ptr = self.base(TBQP, TBQPH); }
                if v & NCR_RE == 0 { self.rx_ptr = self.base(RBQP, RBQPH); }
                // ... and an enabled one at its base too (the base's high half counts only with
                // 64-bit addressing, which may be set after the queue pointers are written)
                if old & NCR_RE == 0 && v & NCR_RE != 0 { self.rx_ptr = self.base(RBQP, RBQPH); }
                if old & NCR_TE == 0 && v & NCR_TE != 0 { self.tx_ptr = self.base(TBQP, TBQPH); }
                if v & NCR_TSTART != 0 && v & NCR_TE != 0 { self.transmit(ram); }
                if v & NCR_RE != 0 { self.deliver(ram); }
            }
            TSR | RSR => self.regs[o / 4] &= !v,
            ISR => self.isr &= !v,
            IER => self.ier |= v & ISR_ALL,
            IDR => self.ier &= !v,
            IMR | NSR | MID | DCFG1..=0x2ac => {}
            RBQP => { self.regs[o / 4] = v; self.rx_ptr = self.base(RBQP, RBQPH); }
            TBQP => { self.regs[o / 4] = v; self.tx_ptr = self.base(TBQP, TBQPH); }
            RBQPH => { self.regs[o / 4] = v; self.rx_ptr = self.base(RBQP, RBQPH); }
            TBQPH => { self.regs[o / 4] = v; self.tx_ptr = self.base(TBQP, TBQPH); }
            MAN => self.mdio(v),
            DMACFG => {
                self.regs[o / 4] = v;
                if self.reg(NCR) & NCR_TE == 0 { self.tx_ptr = self.base(TBQP, TBQPH); }
                if self.reg(NCR) & NCR_RE == 0 { self.rx_ptr = self.base(RBQP, RBQPH); }
            }
            _ => self.regs[o / 4] = v,
        }
    }

    /// A clause 22 management frame (clause 45 frames read as all ones: no such registers).
    fn mdio(&mut self, v: u32) {
        let (sof, rw, phy, reg) = (v >> 30, (v >> 28) & 3, (v >> 23) & 0x1f, ((v >> 18) & 0x1f) as usize);
        let mut r = v;
        if sof == 1 && phy == PHY_ADDR {
            if rw == 2 {
                r = (v & !0xffff) | self.phy[reg] as u32;
            } else if rw == 1 {
                let d = v as u16;
                match reg {
                    0x00 => if d & 0x8000 != 0 { self.reset_phy(); } else { self.phy[0] = d & !0x0200; }, // reset, restart-AN complete at once
                    0x01..=0x03 | 0x05 | 0x06 | 0x0a | 0x0f => {}
                    _ => self.phy[reg] = d,
                }
            }
        } else if rw & 2 != 0 {
            r = v | 0xffff; // no PHY there: the bus floats high
        }
        self.regs[MAN / 4] = r;
        self.isr |= ISR_MFD;
    }

    /// Send every frame from the transmit pointer up to a descriptor the driver still owns.
    fn transmit(&mut self, ram: &mut [u8]) {
        let base = self.base(TBQP, TBQPH);
        let size = self.desc_size(DMACFG_TXEXT);
        let mut sent = false;
        // a ring cannot hold more descriptors than this; stop on a corrupt one
        for _ in 0..4096 {
            let first = self.tx_ptr;
            if rd32(ram, first.wrapping_add(4)) & TX_USED != 0 { break; }
            let mut frame = Vec::new();
            let mut d = first;
            let mut ctrl0 = 0;
            let mut complete = false;
            for k in 0..64 {
                let ctrl = rd32(ram, d.wrapping_add(4));
                if ctrl & TX_USED != 0 && k > 0 { break; }
                if k == 0 { ctrl0 = ctrl; }
                let len = (ctrl & 0x3fff) as usize;
                let buf = self.buffer(ram, d, 0);
                if let Some(r) = ram_range(ram, buf, len) { frame.extend_from_slice(&ram[r]); }
                d = if ctrl & TX_WRAP != 0 { base } else { d.wrapping_add(size) };
                if ctrl & TX_LAST != 0 { complete = true; break; }
            }
            if !complete { break; }
            self.tx_ptr = d;
            wr32(ram, first.wrapping_add(4), ctrl0 | TX_USED);
            if ctrl0 & TX_NOCRC != 0 {
                frame.truncate(frame.len().saturating_sub(4));
            } else if self.reg(DMACFG) & DMACFG_TXCOEN != 0 {
                fill_checksum(&mut frame);
            }
            if self.trace { eprintln!("[rp1-eth] tx {} bytes", frame.len()); }
            self.tx_frames += 1;
            self.regs[TXCNT / 4] = self.regs[TXCNT / 4].wrapping_add(1);
            self.tx_out.push(frame);
            sent = true;
        }
        if sent {
            self.regs[TSR / 4] |= 1 << 5; // TXCOMP
            self.isr |= ISR_TCOMP;
        }
    }

    /// Put waiting frames into free receive descriptors.
    pub fn deliver(&mut self, ram: &mut [u8]) {
        if !self.receiving() { return; }
        let base = self.base(RBQP, RBQPH);
        let size = self.desc_size(DMACFG_RXEXT);
        let rxbs = ((self.reg(DMACFG) >> 16) & 0xff) as usize * 64;
        let rbof = ((self.reg(NCFGR) >> 14) & 3) as usize;
        while let Some(f) = self.rx_queue.front() {
            let d = self.rx_ptr;
            let w0 = rd32(ram, d);
            if ram_range(ram, d, 8).is_none() { break; }
            if w0 & RX_USED != 0 {
                self.isr |= ISR_RXUBR;
                self.regs[RSR / 4] |= 1; // BNA
                break;
            }
            let room = if rxbs > rbof { rxbs - rbof } else { 1536 };
            let len = f.len().min(room).min(0x3fff);
            let buf = self.buffer(ram, d, 3).wrapping_add(rbof as u64);
            if let Some(r) = ram_range(ram, buf, len) { ram[r].copy_from_slice(&f[..len]); }
            let mut status = len as u32 | RX_SOF | RX_EOF;
            // (a frame shorter than its destination address is not broadcast or multicast)
            match f.get(..6) {
                Some([0xff, 0xff, 0xff, 0xff, 0xff, 0xff]) => status |= RX_BROADCAST,
                Some(d) if d[0] & 1 != 0 => status |= RX_MULTICAST,
                _ => {}
            }
            wr32(ram, d.wrapping_add(4), status);
            wr32(ram, d, w0 | RX_USED);
            self.rx_ptr = if w0 & RX_WRAP != 0 { base } else { d.wrapping_add(size) };
            if self.trace { eprintln!("[rp1-eth] rx {} bytes", len); }
            self.rx_queue.pop_front();
            self.rx_frames += 1;
            self.regs[RXCNT / 4] = self.regs[RXCNT / 4].wrapping_add(1);
            self.regs[RSR / 4] |= 1 << 1; // REC
            self.isr |= ISR_RCOMP;
        }
    }

    pub fn save_state(&self, w: &mut emu_core::snap::W) {
        w.tag("rp1-gem-v1");
        for &r in &self.regs { w.u32(r); }
        w.u32(self.isr);
        w.u32(self.ier);
        w.u64(self.tx_ptr);
        w.u64(self.rx_ptr);
        for &p in &self.phy { w.u32(p as u32); }
        w.u32(self.rx_queue.len() as u32);
        for f in &self.rx_queue { w.bytes(f); }
        w.u64(self.tx_frames);
        w.u64(self.rx_frames);
    }

    pub fn load_state(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        r.tag("rp1-gem-v1")?;
        for x in self.regs.iter_mut() { *x = r.u32()?; }
        self.isr = r.u32()?;
        self.ier = r.u32()?;
        self.tx_ptr = r.u64()?;
        self.rx_ptr = r.u64()?;
        for p in self.phy.iter_mut() { *p = r.u32()? as u16; }
        self.rx_queue.clear();
        for _ in 0..r.u32()? { self.rx_queue.push_back(r.bytes()?.to_vec()); }
        self.tx_out.clear();
        self.tx_frames = r.u64()?;
        self.rx_frames = r.u64()?;
        Ok(())
    }
}

/// One's-complement sum of `data` (big-endian 16-bit words) added to `s`.
fn sum(mut s: u32, data: &[u8]) -> u32 {
    for c in data.chunks(2) {
        s += (c[0] as u32) << 8 | *c.get(1).unwrap_or(&0) as u32;
        s = (s & 0xffff) + (s >> 16);
    }
    s
}

/// The checksum offload: a TCP or UDP checksum over IPv4 or IPv6 (not fragmented) filled in.
fn fill_checksum(f: &mut [u8]) {
    let at = if f.get(12..14) == Some(&[0x81, 0]) { 18 } else { 14 };
    let (v4, proto, l4) = match f.get(at - 2..at) {
        Some([8, 0]) => {
            let Some(h) = f.get(at..at + 20) else { return };
            let ihl = (h[0] & 0xf) as usize * 4;
            // fragments are not offloaded
            if h[0] >> 4 != 4 || ihl < 20 || u16::from_be_bytes([h[6], h[7]]) & 0x3fff != 0 { return; }
            let total = u16::from_be_bytes([h[2], h[3]]) as usize;
            if total < ihl || at + total > f.len() { return; }
            (true, h[9], at + ihl..at + total)
        }
        Some([0x86, 0xdd]) => {
            let Some(h) = f.get(at..at + 40) else { return };
            let plen = u16::from_be_bytes([h[4], h[5]]) as usize;
            if at + 40 + plen > f.len() { return; }
            (false, h[6], at + 40..at + 40 + plen)
        }
        _ => return,
    };
    let field = match proto { 6 => 16, 17 => 6, _ => return };
    if l4.len() < field + 2 { return; }
    f[l4.start + field..l4.start + field + 2].fill(0);
    let pseudo = if v4 { sum(0, &f[at + 12..at + 20]) } else { sum(0, &f[at + 8..at + 40]) };
    let mut c = !(sum(pseudo + proto as u32 + l4.len() as u32, &f[l4.clone()]) as u16);
    if proto == 17 && c == 0 { c = 0xffff; }
    f[l4.start + field..l4.start + field + 2].copy_from_slice(&c.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    const RING: u64 = 0x1000;
    const TXRING: u64 = 0x2000;
    const BUF: u64 = 0x4000;

    fn gem_with_rings(ram: &mut [u8]) -> Gem {
        let mut g = Gem::new();
        // 64-bit addressing with extended descriptors (24 bytes), 1536-byte RX buffers
        g.write(DMACFG as u64, DMACFG_ADDR64 | DMACFG_RXEXT | DMACFG_TXEXT | 24 << 16, ram);
        g.write(NCFGR as u64, 2 << 14, ram); // RBOF 2
        g.write(RBQPH as u64, 0x10, ram);
        g.write(RBQP as u64, RING as u32, ram);
        g.write(TBQPH as u64, 0x10, ram);
        g.write(TBQP as u64, TXRING as u32, ram);
        g.write(IER as u64, ISR_RCOMP | ISR_TCOMP, ram);
        g
    }

    /// Two receive descriptors (the second wraps): frames land after the 2-byte offset, the
    /// USED bit and the length come back, RCOMP raises the line; a full ring holds frames back.
    #[test]
    fn frames_from_the_network_fill_receive_descriptors() {
        let mut ram = vec![0u8; 0x10000];
        let mut g = gem_with_rings(&mut ram);
        for k in 0..2u64 {
            let d = RING + 24 * k;
            wr32(&mut ram, DMA_BASE + d, (BUF + 0x800 * k) as u32 | if k == 1 { RX_WRAP } else { 0 });
            wr32(&mut ram, DMA_BASE + d + 8, 0x10);
        }
        g.write(NCR as u64, NCR_RE | NCR_TE, &mut ram);
        let frame: Vec<u8> = [vec![0xff; 6], vec![2, 0, 0, 0, 0, 1], vec![8, 6], vec![0xab; 50]].concat();
        for _ in 0..3 { g.rx_queue.push_back(frame.clone()); }
        g.deliver(&mut ram);
        assert_eq!(g.rx_queue.len(), 1, "the third frame waits for a free descriptor");
        assert!(g.irq());
        let w0 = rd32(&ram, DMA_BASE + RING);
        let w1 = rd32(&ram, DMA_BASE + RING + 4);
        assert_eq!(w0 & RX_USED, RX_USED);
        assert_eq!(w1 & 0x3fff, frame.len() as u32);
        assert_eq!(w1 & (RX_SOF | RX_EOF | RX_BROADCAST), RX_SOF | RX_EOF | RX_BROADCAST);
        assert_eq!(&ram[(BUF + 2) as usize..(BUF + 2) as usize + frame.len()], &frame[..]);
        assert_eq!(g.read(RBQP as u64), RING as u32, "the pointer wrapped");
        assert_eq!(g.isr & ISR_RXUBR, ISR_RXUBR);
        // the driver gives the first descriptor back: the waiting frame goes there
        wr32(&mut ram, DMA_BASE + RING, BUF as u32);
        g.write(ISR as u64, ISR_RCOMP | ISR_RXUBR, &mut ram);
        assert!(!g.irq());
        g.deliver(&mut ram);
        assert!(g.rx_queue.is_empty());
        assert_eq!(g.rx_frames, 3);
    }

    /// A frame in two buffers goes out as one; the first descriptor gets the USED bit, TCOMP is
    /// raised and the pointer stops at the next descriptor the driver owns. A UDP checksum is
    /// filled in; a NOCRC frame loses its FCS.
    #[test]
    fn transmit_gathers_buffers_and_fills_the_checksum() {
        let mut ram = vec![0u8; 0x10000];
        let mut g = gem_with_rings(&mut ram);
        // IPv4/UDP 10.0.2.15:68 -> 10.0.2.2:67, payload "hello", checksum zeroed
        let mut f = vec![0x52, 0x55, 10, 0, 2, 2, 2, 0, 0, 0, 0, 1, 8, 0];
        let ip = [0x45, 0, 0, 33, 0, 0, 0x40, 0, 64, 17, 0, 0, 10, 0, 2, 15, 10, 0, 2, 2];
        f.extend_from_slice(&ip);
        f.extend_from_slice(&[0, 68, 0, 67, 0, 13, 0, 0]);
        f.extend_from_slice(b"hello");
        ram[BUF as usize..BUF as usize + 20].copy_from_slice(&f[..20]);
        ram[BUF as usize + 0x100..BUF as usize + 0x100 + f.len() - 20].copy_from_slice(&f[20..]);
        let desc = |ram: &mut [u8], k: u64, addr: u64, ctrl: u32| {
            wr32(ram, DMA_BASE + TXRING + 24 * k, addr as u32);
            wr32(ram, DMA_BASE + TXRING + 24 * k + 8, 0x10);
            wr32(ram, DMA_BASE + TXRING + 24 * k + 4, ctrl);
        };
        desc(&mut ram, 0, BUF, 20);
        desc(&mut ram, 1, BUF + 0x100, (f.len() - 20) as u32 | TX_LAST);
        desc(&mut ram, 2, 0, TX_USED);
        let dmacfg = g.read(DMACFG as u64);
        g.write(DMACFG as u64, dmacfg | DMACFG_TXCOEN, &mut ram);
        g.write(NCR as u64, NCR_TE, &mut ram);
        g.write(NCR as u64, NCR_TE | NCR_TSTART, &mut ram);
        assert_eq!(g.tx_out.len(), 1);
        let out = &g.tx_out[0];
        assert_eq!(out.len(), f.len());
        // the UDP checksum verifies: the sum over pseudo header and segment is all ones
        let seg = &out[34..];
        let s = sum(sum(0, &out[26..34]) + 17 + seg.len() as u32, seg);
        assert_eq!(s, 0xffff);
        assert_ne!(rd32(&ram, DMA_BASE + TXRING + 4) & TX_USED, 0, "the first descriptor is the driver's again");
        assert_eq!(g.read(TBQP as u64), (TXRING + 48) as u32);
        assert!(g.irq(), "TCOMP");
        // a frame with its own FCS
        desc(&mut ram, 2, BUF, 64 | TX_LAST | TX_NOCRC);
        desc(&mut ram, 3, 0, TX_USED);
        g.write(NCR as u64, NCR_TE | NCR_TSTART, &mut ram);
        assert_eq!(g.tx_out[1].len(), 60);
    }

    /// MDIO: the PHY at address 1 answers with the BCM54213PE's ID; other addresses read all ones.
    #[test]
    fn mdio_reads_the_phy() {
        let mut ram = vec![0u8; 16];
        let mut g = Gem::new();
        let read = |g: &mut Gem, ram: &mut [u8], phy: u32, reg: u32| {
            g.write(MAN as u64, 1 << 30 | 2 << 28 | phy << 23 | reg << 18 | 2 << 16, ram);
            assert_ne!(g.read(NSR as u64) & 4, 0, "idle");
            g.read(MAN as u64) & 0xffff
        };
        assert_eq!(read(&mut g, &mut ram, 1, 2), 0x600d);
        assert_eq!(read(&mut g, &mut ram, 1, 3), 0x84a2);
        assert_eq!(read(&mut g, &mut ram, 1, 1) & 4, 4, "link up");
        assert_eq!(read(&mut g, &mut ram, 5, 2), 0xffff);
    }

    /// Frames shorter than a destination address (from a broken peer) are received as they
    /// are, without a broadcast or multicast flag (review finding: a frame under 6 bytes
    /// panicked).
    #[test]
    fn a_runt_frame_is_received() {
        let mut ram = vec![0u8; 0x10000];
        let mut g = gem_with_rings(&mut ram);
        for k in 0..2u64 { wr32(&mut ram, DMA_BASE + RING + 24 * k, (BUF + 0x800 * k) as u32 | if k == 1 { RX_WRAP } else { 0 }); wr32(&mut ram, DMA_BASE + RING + 24 * k + 8, 0x10); }
        g.write(NCR as u64, NCR_RE, &mut ram);
        g.rx_queue.push_back(vec![0xff, 0xff, 0xff]);
        g.rx_queue.push_back(vec![]);
        g.deliver(&mut ram);
        assert_eq!(g.rx_frames, 2);
        let w1 = rd32(&ram, DMA_BASE + RING + 4);
        assert_eq!((w1 & 0x3fff, w1 & (RX_BROADCAST | RX_MULTICAST)), (3, 0));
    }

    /// Queue pointers at the top of the address space (a guest's bad descriptor or base) wrap
    /// instead of overflowing, and nothing outside RAM is touched.
    #[test]
    fn descriptor_addresses_at_the_top_wrap() {
        let mut ram = vec![0u8; 0x1000];
        let mut g = Gem::new();
        g.write(DMACFG as u64, DMACFG_ADDR64 | DMACFG_TXEXT | DMACFG_RXEXT | 24 << 16, &mut ram);
        g.write(TBQPH as u64, u32::MAX, &mut ram);
        g.write(TBQP as u64, 0xffff_fffc, &mut ram);
        g.write(RBQPH as u64, u32::MAX, &mut ram);
        g.write(RBQP as u64, 0xffff_fffc, &mut ram);
        g.write(NCR as u64, NCR_TE | NCR_RE, &mut ram);
        g.write(NCR as u64, NCR_TE | NCR_RE | NCR_TSTART, &mut ram);
        g.rx_queue.push_back(vec![0; 60]);
        g.deliver(&mut ram);
        assert!(g.tx_out.is_empty() && g.rx_queue.len() == 1 && ram.iter().all(|&b| b == 0));
    }
}
