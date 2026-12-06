//! The RP1, the Raspberry Pi 5's I/O controller, as the PCIe endpoint behind `pcie2` (PCI
//! 1de4:0001, revision 2 = C0; Linux's `drivers/mfd/rp1.c`): its configuration space, its three
//! BARs and its interrupts.
//!
//! - BAR1 (4 MiB): the peripherals at their RP1 offsets (`include/dt-bindings/mfd/rp1.h`); the
//!   device tree's `rp1` node maps them at PCI 0 (where Linux puts the largest BAR). Modelled:
//!   SYSINFO (the chip ID the driver checks), the clock manager with its PLLs (registers that
//!   read back; the PLLs report lock), PCIE_APBS (the MSI-X configuration: per interrupt
//!   enable, level mode and acknowledge), the Ethernet MAC (`gem`), the GPIO banks (`gpio`) and
//!   the two USB 3 hosts (`dwc3`). Other blocks keep what is written to them and are listed at
//!   exit.
//! - BAR2 (64 KiB): the shared SRAM. BAR0 (16 KiB): the MSI-X table (61 vectors) and its PBA.
//!
//! Interrupts: each of the RP1's 61 lines is signalled as its MSI-X vector. In level mode
//! (MSIX_CFG IACK_EN, the device tree's level-triggered interrupts) a vector is sent once while
//! the line is high and again only after the driver acknowledges it (MSIX_CFG IACK) with the
//! line still high; in edge mode on each rising edge. A masked vector stays pending (PBA); a
//! level vector's pending bit goes when its line drops before it is unmasked.
//!
//! Register offsets: `drivers/mfd/rp1.c` (PCIE_APBS: MSIX_CFG at 0x008 + 4n, its SET and CLR
//! aliases at +0x800 and +0xc00, INTSTATL/H at 0x108/0x10c; MSIX_CFG ENABLE bit 0, IACK bit 2,
//! IACK_EN bit 3), `include/dt-bindings/mfd/rp1.h` (the blocks' offsets, the interrupt
//! numbers), `drivers/clk/clk-rp1.c` (the PLL registers) in Raspberry Pi's rpi-6.12.y tree.
pub mod dwc3;
pub mod gem;
pub mod gpio;

use peripherals::pci::Config;
use std::collections::BTreeMap;

pub const VENDOR: u16 = 0x1de4;
pub const DEVICE: u16 = 0x0001;
pub const BAR0_SIZE: u64 = 0x4000;
pub const BAR1_SIZE: u64 = 0x40_0000;
pub const BAR2_SIZE: u64 = 0x1_0000;
pub const NIRQ: usize = 61;
/// The chip ID in SYSINFO (RP1 C0)
pub const CHIP_ID: u32 = 0x2000_1927;
const MSIX_CAP: usize = 0xb0;
const PCIE_CAP: usize = 0x40;
const PBA: u64 = 0x2000;

// interrupt numbers (dt-bindings/mfd/rp1.h)
pub const INT_IO_BANK0: usize = 0;
pub const INT_ETH: usize = 6;
/// the USB hosts' interrupts as the device tree names them (USBHOST0_0, USBHOST1_0)
pub const INT_USBHOST0: usize = 31;
pub const INT_USBHOST1: usize = 36;

// blocks (offsets in BAR1)
const SYSINFO: u64 = 0x00_0000;
const PLL_SYS: u64 = 0x02_0000;
const PLL_AUDIO: u64 = 0x02_4000;
const PLL_VIDEO: u64 = 0x02_8000;
const IO_BANK0: u64 = 0x0d_0000;
const PADS_END: u64 = 0x0f_c000;
const ETH: u64 = 0x10_0000;
const PCIE_APBS: u64 = 0x10_8000;
const USB0: u64 = 0x20_0000;
const USB1: u64 = 0x30_0000;
/// blocks that only need to keep what is written (no note at exit)
const QUIET: [(u64, u64); 4] = [(0x00_8000, 0x00_c000), (0x01_4000, 0x02_c000), (0x10_4000, 0x10_8000), (0x16_0000, 0x16_8000)];

// MSIX_CFG bits
const CFG_ENABLE: u32 = 1 << 0;
const CFG_IACK: u32 = 1 << 2;
const CFG_IACK_EN: u32 = 1 << 3;

pub struct Rp1 {
    pub config: Config,
    /// the MSI-X table: address low, address high, data, vector control per vector
    msix: [[u32; 4]; NIRQ],
    /// PCIE_APBS MSIX_CFG per interrupt
    msix_cfg: [u32; NIRQ],
    /// vectors waiting to be sent (the PBA)
    pending: u64,
    /// level interrupts sent and not yet acknowledged
    awaiting_ack: u64,
    /// the lines as last seen (edge detection)
    lines: u64,
    pub gem: gem::Gem,
    pub gpio: gpio::Gpio,
    pub usb: [dwc3::Dwc3; 2],
    pub sram: Vec<u8>,
    /// registers of blocks that are not modelled: what was written reads back
    scratch: BTreeMap<u32, u32>,
    /// pages of BAR1 accessed that nothing models (offsets)
    pub unknown: Vec<u64>,
}

impl Default for Rp1 {
    fn default() -> Self { Self::new() }
}

/// What an unwritten register of the clock manager's PLLs reads (`clk-rp1` checks them): a
/// reference divider of 1, a feedback divider of 20 (1 GHz from the 50 MHz crystal), primary
/// post-dividers 6 and 2, and secondary and tertiary outputs that are implemented (bit 31), in
/// reset (bit 16), divided by 8. Everything else reads 0.
fn reset_value(o: u64) -> u32 {
    if !matches!(o & !0x3fff, PLL_SYS | PLL_AUDIO | PLL_VIDEO) { return 0; }
    match o & 0x3fff {
        0x00 => 1,
        0x08 => 20,
        0x10 => 6 << 16 | 2 << 12,
        0x14 | 0x18 => 1 << 31 | 1 << 16 | 8 << 8,
        _ => 0,
    }
}

impl Rp1 {
    pub fn new() -> Self {
        let mut c = Config::endpoint(VENDOR, DEVICE, 0x02_0000, 2);
        c.set16(0x2c, VENDOR);
        c.set16(0x2e, DEVICE);
        c.memory_bar(0x10, BAR0_SIZE, false, false);
        c.memory_bar(0x14, BAR1_SIZE, false, false);
        c.memory_bar(0x18, BAR2_SIZE, false, false);
        c.set16(0x06, 0x0010); // capability list
        c.set8(0x34, PCIE_CAP as u8);
        // PCI Express 2.0 endpoint: 256-byte payloads, x4 at 5 GT/s
        c.capability(PCIE_CAP, 0x10, MSIX_CAP as u8);
        c.set16(PCIE_CAP + 2, 0x0002);
        c.set32(PCIE_CAP + 4, 0x0000_8001);
        c.writable(PCIE_CAP + 8, 2, 0x7fff);
        c.set32(PCIE_CAP + 0x0c, 0x0000_0442);
        c.writable(PCIE_CAP + 0x10, 2, 0x0fff);
        c.set16(PCIE_CAP + 0x12, 0x1042);
        c.set32(PCIE_CAP + 0x2c, 0x6);
        // MSI-X: 61 vectors, the table at BAR0 + 0, the PBA at BAR0 + 0x2000
        c.capability(MSIX_CAP, 0x11, 0);
        c.set16(MSIX_CAP + 2, (NIRQ - 1) as u16);
        c.writable(MSIX_CAP + 2, 2, 0xc000);
        c.set32(MSIX_CAP + 4, 0);
        c.set32(MSIX_CAP + 8, PBA as u32);
        let mut usb = [dwc3::Dwc3::new(), dwc3::Dwc3::new()];
        usb[0].attach(emu_core::usb::DevId::Keyboard);
        usb[1].attach(emu_core::usb::DevId::Tablet);
        Rp1 { config: c, msix: [[0, 0, 0, 1]; NIRQ], msix_cfg: [0; NIRQ], pending: 0, awaiting_ack: 0, lines: 0, gem: gem::Gem::new(), gpio: gpio::Gpio::new(),
              usb, sram: vec![0; BAR2_SIZE as usize], scratch: BTreeMap::new(), unknown: Vec::new() }
    }

    /// The memory BARs as programmed: (base, size) of BAR0, BAR1, BAR2, while memory decoding is on.
    fn bars(&self) -> Option<[(u64, u64); 3]> {
        (self.config.command() & peripherals::pci::CMD_MEMORY != 0).then(|| {
            [(self.config.bar_address(0x10), BAR0_SIZE), (self.config.bar_address(0x14), BAR1_SIZE), (self.config.bar_address(0x18), BAR2_SIZE)]
        })
    }

    /// The BAR and offset PCI memory address `a` decodes to. (BAR1 sits at PCI 0 on the board:
    /// a base of 0 is a real one here.)
    pub fn decode(&self, a: u64) -> Option<(usize, u64)> {
        self.bars()?.iter().enumerate().find_map(|(k, &(base, size))| (a >= base && a - base < size).then(|| (k, a - base)))
    }

    pub fn mem_read(&mut self, a: u64) -> u32 {
        match self.decode(a & !3) {
            Some((0, o)) => self.bar0_read(o),
            Some((1, o)) => self.periph_read(o),
            Some((2, o)) => u32::from_le_bytes(self.sram[o as usize..o as usize + 4].try_into().unwrap()),
            _ => u32::MAX,
        }
    }

    /// A write of `size` bytes of `v` (unshifted) at `a`.
    pub fn mem_write(&mut self, a: u64, v: u32, size: u32, ram: &mut [u8]) {
        let Some((bar, o)) = self.decode(a) else { return };
        if bar == 2 {
            // the bytes inside the SRAM (an unaligned write at its end loses the ones past it)
            let o = o as usize;
            let n = (size as usize).min(4).min(self.sram.len() - o);
            self.sram[o..o + n].copy_from_slice(&v.to_le_bytes()[..n]);
            return;
        }
        // registers: narrower writes merge into the word
        let (w, sh) = (o & !3, (o & 3) * 8);
        let v = if size >= 4 { v } else {
            let mask = ((1u32 << (8 * size)) - 1) << sh;
            let old = if bar == 0 { self.bar0_read(w) } else { self.periph_read(w) };
            (old & !mask) | ((v << sh) & mask)
        };
        if bar == 0 { self.bar0_write(w, v) } else { self.periph_write(w, v, ram) }
    }

    fn bar0_read(&self, o: u64) -> u32 {
        match o {
            o if o < (NIRQ * 16) as u64 => self.msix[(o / 16) as usize][((o / 4) % 4) as usize],
            PBA => self.pending as u32,
            o if o == PBA + 4 => (self.pending >> 32) as u32,
            _ => 0,
        }
    }

    fn bar0_write(&mut self, o: u64, v: u32) {
        if o < (NIRQ * 16) as u64 {
            let (k, w) = ((o / 16) as usize, ((o / 4) % 4) as usize);
            self.msix[k][w] = if w == 3 { v & 1 } else { v };
        }
    }

    fn note(&mut self, o: u64) {
        let page = o & !0xfff;
        if !QUIET.iter().any(|&(s, e)| (s..e).contains(&o)) && !self.unknown.contains(&page) { self.unknown.push(page); }
    }

    /// A register in BAR1 (the peripherals).
    fn periph_read(&mut self, o: u64) -> u32 {
        match o {
            SYSINFO => CHIP_ID,
            0x4 => 2, // PLATFORM: an ASIC
            ETH..=0x10_3fff => self.gem.read(o - ETH),
            PCIE_APBS..=0x10_8fff => self.apbs_read(o - PCIE_APBS),
            IO_BANK0..PADS_END => self.gpio.read(o - IO_BANK0),
            USB0..=0x2f_ffff => self.usb[0].read(o - USB0),
            USB1..=0x3f_ffff => self.usb[1].read(o - USB1),
            _ => {
                let v = self.scratch.get(&(o as u32)).copied().unwrap_or_else(|| reset_value(o));
                // the PLLs lock as soon as they are asked to (PLL_CS bit 31)
                if matches!(o, PLL_SYS | PLL_AUDIO | PLL_VIDEO) { return v | 1 << 31; }
                self.note(o);
                v
            }
        }
    }

    fn periph_write(&mut self, o: u64, v: u32, ram: &mut [u8]) {
        match o {
            SYSINFO..=0x3fff => {}
            ETH..=0x10_3fff => self.gem.write(o - ETH, v, ram),
            PCIE_APBS..=0x10_8fff => self.apbs_write(o - PCIE_APBS, v),
            IO_BANK0..PADS_END => self.gpio.write(o - IO_BANK0, v),
            USB0..=0x2f_ffff => self.usb[0].write(o - USB0, v, ram),
            USB1..=0x3f_ffff => self.usb[1].write(o - USB1, v, ram),
            _ => {
                self.note(o);
                self.scratch.insert(o as u32, v);
            }
        }
    }

    /// PCIE_APBS: MSIX_CFG(n) at 0x8 + 4n, with SET (+0x800) and CLR (+0xc00) aliases;
    /// INTSTATL/H at 0x108/0x10c.
    fn apbs_read(&self, o: u64) -> u32 {
        match o & 0x3ff {
            0x108 => self.lines as u32,
            0x10c => (self.lines >> 32) as u32,
            r if (8..8 + 4 * NIRQ as u64).contains(&r) => self.msix_cfg[((r - 8) / 4) as usize],
            _ => 0,
        }
    }

    fn apbs_write(&mut self, o: u64, v: u32) {
        let r = o & 0x3ff;
        if !(8..8 + 4 * NIRQ as u64).contains(&r) { return; }
        let k = ((r - 8) / 4) as usize;
        let old = self.msix_cfg[k];
        let new = match o & 0xc00 { 0x800 => old | v, 0xc00 => old & !v, _ => v };
        // IACK is a pulse: the driver handled the level interrupt
        if new & CFG_IACK != 0 { self.awaiting_ack &= !(1 << k); }
        self.msix_cfg[k] = new & !CFG_IACK;
    }

    /// The interrupt lines of the RP1's peripherals.
    pub fn lines(&self) -> u64 {
        let mut l = 0u64;
        let g = self.gpio.irqs();
        for (b, &on) in g.iter().enumerate() { if on { l |= 1 << (INT_IO_BANK0 + b); } }
        if self.gem.irq() { l |= 1 << INT_ETH; }
        if self.usb[0].irq() { l |= 1 << INT_USBHOST0; }
        if self.usb[1].irq() { l |= 1 << INT_USBHOST1; }
        l
    }

    /// The MSI-X messages (address, data) due now.
    pub fn signal(&mut self) -> Vec<(u64, u32)> {
        let lines = self.lines();
        let rising = lines & !self.lines;
        self.lines = lines;
        let ctl = self.config.get16(MSIX_CAP + 2);
        let (enabled, masked_all) = (ctl & 0x8000 != 0, ctl & 0x4000 != 0);
        let mut out = Vec::new();
        for k in 0..NIRQ {
            let cfg = self.msix_cfg[k];
            if cfg & CFG_ENABLE == 0 { continue; }
            let bit = 1u64 << k;
            if cfg & CFG_IACK_EN != 0 {
                if lines & bit == 0 {
                    // a level vector still waiting (masked) when its line drops is not sent: there
                    // is nothing for the driver to handle or acknowledge any more
                    if self.pending & bit != 0 { self.pending &= !bit; self.awaiting_ack &= !bit; }
                } else if self.awaiting_ack & bit == 0 {
                    self.pending |= bit;
                    self.awaiting_ack |= bit;
                }
            } else if rising & bit != 0 {
                self.pending |= bit;
            }
            if self.pending & bit != 0 && enabled && !masked_all && self.msix[k][3] & 1 == 0 {
                self.pending &= !bit;
                let e = self.msix[k];
                out.push(((e[1] as u64) << 32 | e[0] as u64, e[2]));
            }
        }
        out
    }

    /// A PCI configuration write went through: memory decoding or the bus master may have
    /// changed.
    pub fn config_written(&mut self) {}

    pub fn save_state(&self, w: &mut emu_core::snap::W) {
        w.tag("rp1-v1");
        w.bytes(&self.config.data);
        for e in &self.msix { for &x in e { w.u32(x); } }
        for &c in &self.msix_cfg { w.u32(c); }
        w.u64(self.pending);
        w.u64(self.awaiting_ack);
        w.u64(self.lines);
        self.gem.save_state(w);
        self.gpio.save_state(w);
        for u in &self.usb { u.save_state(w); }
        emu_core::snap::save_ram(w, &self.sram);
        w.u32(self.scratch.len() as u32);
        for (&k, &v) in &self.scratch { w.u32(k); w.u32(v); }
        w.u32(self.unknown.len() as u32);
        for &u in &self.unknown { w.u64(u); }
    }

    pub fn load_state(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        r.tag("rp1-v1")?;
        let data = r.bytes()?;
        if data.len() != self.config.data.len() { return Err(emu_core::snap::SnapError("RP1 configuration space size".into())); }
        self.config.data.copy_from_slice(data);
        for e in self.msix.iter_mut() { for x in e.iter_mut() { *x = r.u32()?; } }
        for c in self.msix_cfg.iter_mut() { *c = r.u32()?; }
        self.pending = r.u64()?;
        self.awaiting_ack = r.u64()?;
        self.lines = r.u64()?;
        self.gem.load_state(r)?;
        self.gpio.load_state(r)?;
        for u in self.usb.iter_mut() { u.load_state(r)?; }
        emu_core::snap::load_ram(r, &mut self.sram)?;
        self.scratch.clear();
        for _ in 0..r.u32()? { let k = r.u32()?; let v = r.u32()?; self.scratch.insert(k, v); }
        self.unknown.clear();
        for _ in 0..r.u32()? { self.unknown.push(r.u64()?); }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enumerated() -> Rp1 {
        let mut p = Rp1::new();
        // BAR1 at PCI 0 (as Linux places it), BAR2 after it, BAR0 after that; memory on
        p.config.write(0x14, 0, 4);
        p.config.write(0x18, 0x40_0000, 4);
        p.config.write(0x10, 0x41_0000, 4);
        p.config.write(0x04, 0x6, 2);
        p
    }

    #[test]
    fn the_configuration_space_is_the_rp1s() {
        let mut p = Rp1::new();
        assert_eq!(p.config.read(0), 0x0001_1de4);
        assert_eq!(p.config.read(8), 0x0200_0002, "an Ethernet controller, revision C0");
        // BAR sizing
        p.config.write(0x14, 0xffff_ffff, 4);
        assert_eq!(p.config.read(0x14), 0xffc0_0000, "4 MiB");
        p.config.write(0x10, 0xffff_ffff, 4);
        assert_eq!(p.config.read(0x10), 0xffff_c000, "16 KiB");
        // capabilities: PCIe, then MSI-X with 61 vectors in BAR0
        assert_eq!(p.config.get8(0x34), 0x40);
        assert_eq!(p.config.get8(0x41), 0xb0);
        assert_eq!(p.config.get8(0xb0), 0x11);
        assert_eq!(p.config.get16(0xb2) & 0x7ff, 60);
        assert_eq!(p.config.read(0xb8), 0x2000);
    }

    #[test]
    fn bar1_at_pci_0_reaches_sysinfo_and_bar0_the_msix_table() {
        let mut p = enumerated();
        let mut ram = vec![];
        assert_eq!(p.mem_read(0), CHIP_ID);
        assert_eq!(p.mem_read(4), 2);
        p.mem_write(0x41_0000 + 16 * 6 + 8, 0x25, 4, &mut ram);
        assert_eq!(p.mem_read(0x41_0000 + 16 * 6 + 8), 0x25);
        assert_eq!(p.mem_read(0x41_0000 + 16 * 6 + 12), 1, "vectors start masked");
        p.mem_write(0x40_0010, 0x1234_5678, 4, &mut ram);
        assert_eq!(p.mem_read(0x40_0010), 0x1234_5678, "the shared SRAM");
        // PLLs lock
        assert_ne!(p.mem_read(PLL_SYS) & 1 << 31, 0);
        p.config.write(0x04, 0, 2);
        assert_eq!(p.mem_read(0), u32::MAX, "memory decoding off");
    }

    /// The Ethernet MAC's level interrupt: one MSI-X message while it is high, the next only
    /// after the IACK; a masked vector waits in the PBA.
    #[test]
    fn a_level_interrupt_is_sent_once_per_acknowledge() {
        let mut p = enumerated();
        let mut ram = vec![0u8; 64];
        let entry = 0x41_0000 + 16 * INT_ETH as u64;
        p.mem_write(entry, 0xffff_f000, 4, &mut ram);
        p.mem_write(entry + 4, 0xff, 4, &mut ram);
        p.mem_write(entry + 8, 7, 4, &mut ram);
        p.mem_write(entry + 12, 0, 4, &mut ram);
        p.config.write(MSIX_CAP + 2, 0x8000, 2);
        p.mem_write(PCIE_APBS + 0x800 + 8 + 4 * INT_ETH as u64, CFG_ENABLE | CFG_IACK_EN, 4, &mut ram);
        assert!(p.signal().is_empty());
        // MDIO done (MFD) enabled: the MAC's line rises
        p.mem_write(ETH + 0x28, 1, 4, &mut ram);
        p.mem_write(ETH + 0x34, 1 << 30 | 2 << 28 | 1 << 23 | 2 << 18, 4, &mut ram);
        assert_eq!(p.signal(), vec![(0xff_ffff_f000, 7)]);
        assert!(p.signal().is_empty(), "not again before the acknowledge");
        p.mem_write(PCIE_APBS + 0x800 + 8 + 4 * INT_ETH as u64, CFG_IACK, 4, &mut ram);
        assert_eq!(p.signal().len(), 1, "still high after the acknowledge");
        // masked: pending in the PBA until unmasked
        p.mem_write(entry + 12, 1, 4, &mut ram);
        p.mem_write(PCIE_APBS + 0x800 + 8 + 4 * INT_ETH as u64, CFG_IACK, 4, &mut ram);
        assert!(p.signal().is_empty());
        assert_eq!(p.mem_read(0x41_0000 + PBA), 1 << INT_ETH);
        p.mem_write(entry + 12, 0, 4, &mut ram);
        assert_eq!(p.signal().len(), 1);
        assert_eq!(p.mem_read(PCIE_APBS + 0x108), 1 << INT_ETH, "INTSTATL");
    }

    /// A 32-bit write two bytes before the end of the 64 KiB SRAM (BAR2) keeps the two bytes
    /// inside and does not reach past it (review finding: it panicked).
    #[test]
    fn an_unaligned_write_at_the_end_of_the_sram_stays_inside() {
        let mut p = enumerated();
        let mut ram = vec![];
        p.mem_write(0x40_0000 + 0xfffe, 0x1122_3344, 4, &mut ram);
        assert_eq!(&p.sram[0xfffc..], &[0, 0, 0x44, 0x33]);
        p.mem_write(0x40_0000 + 0xffff, 0xaabb, 2, &mut ram);
        assert_eq!(p.sram[0xffff], 0xbb);
        assert_eq!(p.mem_read(0x40_0000 + 0xfffc), 0xbb44_0000);
    }

    /// A level (IACK_EN) vector that waits in the PBA because it is masked is dropped when its
    /// line goes low before it is unmasked: unmasking sends nothing, and the next time the line
    /// rises it is sent again (no acknowledge is owed for the one never sent).
    #[test]
    fn a_masked_level_vector_whose_line_dropped_is_not_sent() {
        let mut p = enumerated();
        let mut ram = vec![0u8; 64];
        let entry = 0x41_0000 + 16 * INT_ETH as u64;
        p.mem_write(entry, 0xffff_f000, 4, &mut ram);
        p.mem_write(entry + 4, 0xff, 4, &mut ram);
        p.mem_write(entry + 8, 7, 4, &mut ram);
        p.config.write(MSIX_CAP + 2, 0x8000, 2);
        p.mem_write(PCIE_APBS + 0x800 + 8 + 4 * INT_ETH as u64, CFG_ENABLE | CFG_IACK_EN, 4, &mut ram);
        // masked (vector control 1, as after reset); the MAC's line rises: pending in the PBA
        p.mem_write(ETH + 0x28, 1, 4, &mut ram);
        p.mem_write(ETH + 0x34, 1 << 30 | 2 << 28 | 1 << 23 | 2 << 18, 4, &mut ram);
        assert!(p.signal().is_empty());
        assert_eq!(p.mem_read(0x41_0000 + PBA), 1 << INT_ETH);
        // the cause is cleared while still masked: the line drops, the pending bit goes
        p.mem_write(ETH + 0x24, 1, 4, &mut ram);
        assert!(p.signal().is_empty());
        assert_eq!(p.mem_read(0x41_0000 + PBA), 0);
        p.mem_write(entry + 12, 0, 4, &mut ram);
        assert!(p.signal().is_empty(), "unmasked after the line dropped: nothing to send");
        // the line rises again: sent at once, no acknowledge was owed
        p.mem_write(ETH + 0x34, 1 << 30 | 2 << 28 | 1 << 23 | 2 << 18, 4, &mut ram);
        assert_eq!(p.signal(), vec![(0xff_ffff_f000, 7)]);
    }
}
