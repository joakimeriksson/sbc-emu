//! The BCM2712's PCIe root complex `pcie2` (`brcm,bcm2712-pcie` at 0x10_0012_0000, Linux's
//! `pcie-brcmstb` with its BCM7712 register offsets) with the RP1 on bus 1, as wired on a Pi 5.
//!
//! The controller's registers: offsets below 0x1000 are the root port's own configuration
//! space; other buses are reached through the EXT_CFG index (0x9000) and data (0x8000) window.
//! The link comes up when the bridge is out of reset (RGR1_SW_INIT_1 bit 1 clear) and PERST#
//! is released (MISC_PCIE_CTRL PERSTB, the 7278-style bit the BCM2712 uses): x4 at 5 GT/s.
//! The MDIO port to the SerDes completes at once; other registers keep what is written.
//!
//! Address windows (the stock device tree's `ranges` and `dma-ranges`): CPU 0x1f_0000_0000 is
//! PCI memory 0 (where the RP1's BAR1 goes); the RP1 reaches RAM at PCI 0x10_0000_0000 and the
//! MIP0 MSI controller at PCI 0xff_ffff_f000. The controller's own MSI block and its INTx are
//! not used: the device tree gives MIP0 as the MSI parent, and the RP1 has no INTx.
use crate::rp1::Rp1;

pub const BASE: u64 = 0x10_0012_0000;
pub const SIZE: u64 = 0x9310;
/// The outbound memory window: CPU address of PCI memory 0, and its size.
pub const MEM_CPU: u64 = 0x1f_0000_0000;
pub const MEM_SIZE: u64 = 0x1_0000_0000;
/// PCI address of MIP0's message window (inbound to 0x10_0013_0000).
pub const MSI_PCI: u64 = 0xff_ffff_f000;
/// `pcie2`'s own interrupts: "pcie" SPI 233 and "msi" SPI 234 (not raised here).
pub const IRQ_PCIE: usize = 32 + 233;

const EXT_CFG_DATA: u64 = 0x8000;
const EXT_CFG_INDEX: u64 = 0x9000;
const RGR1_SW_INIT_1: u64 = 0x9210;
const MISC_PCIE_CTRL: u64 = 0x4064;
const MISC_PCIE_STATUS: u64 = 0x4068;
const MISC_REVISION: u64 = 0x406c;
const HARD_DEBUG: u64 = 0x4304;
const PRIV1_ID_VAL3: u64 = 0x043c;
const PRIV1_LINK_CAPABILITY: u64 = 0x04dc;
const MDIO_WR_DATA: u64 = 0x1104;
const MDIO_RD_DATA: u64 = 0x1108;
/// The root port's PCI Express capability.
const RP_CAP: u64 = 0xac;

pub struct Pcie {
    regs: Vec<u32>,
    pub rp1: Rp1,
}

impl Default for Pcie {
    fn default() -> Self { Self::new() }
}

impl Pcie {
    pub fn new() -> Self {
        let mut p = Pcie { regs: vec![0; (SIZE / 4) as usize], rp1: Rp1::new() };
        let r = &mut p.regs;
        r[(PRIV1_ID_VAL3 / 4) as usize] = 0x0008_0000; // an endpoint's class until the driver sets the bridge's
        r[(PRIV1_LINK_CAPABILITY / 4) as usize] = 0x0000_0c42; // x4, 5 GT/s, ASPM L0s/L1
        r[(HARD_DEBUG / 4) as usize] = 1 << 27; // SerDes in IDDQ until enabled
        r[(RGR1_SW_INIT_1 / 4) as usize] = 2; // the bridge in reset
        p
    }

    fn reg(&self, o: u64) -> u32 { self.regs[(o / 4) as usize] }

    /// The link to the RP1 is up.
    pub fn link_up(&self) -> bool { self.reg(RGR1_SW_INIT_1) & 2 == 0 && self.reg(MISC_PCIE_CTRL) & 4 != 0 }

    pub fn read(&mut self, off: u64) -> u32 {
        let off = off & !3;
        match off {
            MISC_PCIE_STATUS => 0x80 | if self.link_up() { 0x30 } else { 0 }, // RC mode; PHY link up, DL active
            MISC_REVISION => 0x0304,
            MDIO_RD_DATA => 0x8000_0000,
            MDIO_WR_DATA => self.reg(off) & !0x8000_0000,
            EXT_CFG_DATA..=0x8fff => self.cfg_read(self.reg(EXT_CFG_INDEX), off & 0xffc),
            o if o < 0x1000 => self.rp_read(o),
            o if o < SIZE => self.reg(o),
            _ => 0,
        }
    }

    /// A write of `size` bytes of `v` (unshifted) at `off`.
    pub fn write(&mut self, off: u64, v: u32, size: u32) {
        let (a, sh) = (off & !3, (off & 3) * 8);
        let mask = if size >= 4 { u32::MAX } else { ((1u32 << (8 * size)) - 1) << sh };
        let merge = |old: u32| (old & !mask) | ((v << sh) & mask);
        match a {
            EXT_CFG_DATA..=0x8fff => {
                let idx = self.reg(EXT_CFG_INDEX);
                if self.ep_present(idx) {
                    // the endpoint's own write semantics, byte by byte
                    let o = (a & 0xffc) as usize + (off & 3) as usize;
                    self.rp1.config.write(o, v, size as usize);
                    self.rp1.config_written();
                }
            }
            o if o < 0x1000 => { let old = self.reg(o); self.rp_write(o, merge(old)); }
            o if o < SIZE => { let old = self.reg(o); self.regs[(o / 4) as usize] = merge(old); }
            _ => {}
        }
    }

    /// The root port's configuration space (bus 0, device 0).
    fn rp_read(&self, o: u64) -> u32 {
        let r = self.reg(o);
        let lnkcap = self.reg(PRIV1_LINK_CAPABILITY);
        let (speed, width) = (lnkcap & 0xf, (lnkcap >> 4) & 0x3f);
        match o {
            0x00 => 0x2712_14e4,
            0x04 => (r & 0xffff) | 0x0010 << 16,
            0x08 => (self.reg(PRIV1_ID_VAL3) & 0xff_ffff) << 8 | 0x30,
            0x0c => (r & 0xffff) | 0x0001_0000, // header type 1: a bridge
            0x10 | 0x14 | 0x38 => 0,
            0x34 => RP_CAP as u32,
            0x3c => r & 0xffff_00ff, // no interrupt pin
            RP_CAP => 0x0042_0010,                                   // PCIe v2, root port
            o if o == RP_CAP + 4 => 0x0000_8001,                     // DEVCAP: 256-byte payloads
            o if o == RP_CAP + 0x0c => (lnkcap & 0xfff) | 1 << 20,   // LNKCAP, DL active reporting
            o if o == RP_CAP + 0x10 => (r & 0xffff) | (if self.link_up() { 0x3000 | width << 4 | speed } else { 0x1000 }) << 16,
            o if o == RP_CAP + 0x2c => 0x6,                          // LNKCAP2: 2.5 and 5 GT/s
            0x100 => 0,                                              // no extended capabilities
            _ => r,
        }
    }

    fn rp_write(&mut self, o: u64, v: u32) {
        match o {
            0x00 | 0x08 | 0x10 | 0x14 | 0x34 | 0x38 | RP_CAP => {}
            0x04 => self.regs[1] = v & 0xffff,
            _ => self.regs[(o / 4) as usize] = v,
        }
    }

    /// Bus 1 (the root port's secondary bus), device 0, function 0, with the link up.
    fn ep_present(&self, idx: u32) -> bool {
        let sec = self.reg(0x18) >> 8 & 0xff;
        self.link_up() && sec != 0 && idx >> 20 == sec && (idx >> 12) & 0xff == 0
    }

    fn cfg_read(&self, idx: u32, o: u64) -> u32 {
        if !self.ep_present(idx) { return u32::MAX; }
        self.rp1.config.read(o as usize)
    }

    /// The RP1 behind the window, if CPU address `a` is in it: its PCI address.
    pub fn window(a: u64) -> Option<u64> { a.checked_sub(MEM_CPU).filter(|&p| p < MEM_SIZE) }

    /// A read of PCI memory (through the outbound window); nothing there reads as all ones.
    pub fn mem_read(&mut self, pci: u64) -> u32 {
        if !self.link_up() { return u32::MAX; }
        self.rp1.mem_read(pci)
    }

    pub fn mem_write(&mut self, pci: u64, v: u32, size: u32, ram: &mut [u8]) {
        if !self.link_up() { return; }
        self.rp1.mem_write(pci, v, size, ram);
    }

    pub fn save_state(&self, w: &mut emu_core::snap::W) {
        w.tag("bcm2712-pcie-v1");
        for &v in &self.regs { w.u32(v); }
        self.rp1.save_state(w);
    }

    pub fn load_state(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        r.tag("bcm2712-pcie-v1")?;
        for v in self.regs.iter_mut() { *v = r.u32()?; }
        self.rp1.load_state(r)
    }
}

/// MIP0 (`brcm,bcm2712-mip` at 0x10_0013_0000): turns a write of vector `n` to its RAISE
/// register (the RP1's MSI-X messages, at PCI 0xff_ffff_f000) into an edge on GIC SPI 128 + n.
/// Linux unmasks all 64 vectors for the host and makes them edge-triggered once; the mask is
/// honoured, the configuration and the VPU's half are kept as written.
pub mod mip {
    pub const BASE: u64 = 0x10_0013_0000;
    pub const SIZE: u64 = 0xc0;
    /// GIC SPI of vector 0 (the device tree's `msi-ranges`), and the vectors
    pub const SPI_BASE: usize = 128;
    pub const VECTORS: usize = 64;
    const RAISE: u64 = 0x00;
    const CLEAR: u64 = 0x10;
    const MASKL_HOST: u64 = 0x40;
    const MASKH_HOST: u64 = 0x50;
    const STATUSL_HOST: u64 = 0x80;
    const STATUSH_HOST: u64 = 0x90;

    pub struct Mip {
        regs: [u32; (SIZE / 4) as usize],
        status: u64,
    }

    impl Default for Mip {
        fn default() -> Self { Mip { regs: [0; (SIZE / 4) as usize], status: 0 } }
    }

    impl Mip {
        fn mask(&self) -> u64 { self.regs[(MASKL_HOST / 4) as usize] as u64 | (self.regs[(MASKH_HOST / 4) as usize] as u64) << 32 }

        pub fn read(&self, o: u64) -> u32 {
            match o & !3 {
                STATUSL_HOST => self.status as u32,
                STATUSH_HOST => (self.status >> 32) as u32,
                o if o < SIZE => self.regs[(o / 4) as usize],
                _ => 0,
            }
        }

        /// A register write; the GIC interrupt (ID) it raises, if any.
        pub fn write(&mut self, o: u64, v: u32) -> Option<usize> {
            match o & !3 {
                RAISE => {
                    let n = v as usize;
                    if n >= VECTORS || self.mask() >> n & 1 != 0 { return None; }
                    self.status |= 1 << n;
                    Some(32 + SPI_BASE + n)
                }
                CLEAR => { if (v as usize) < VECTORS { self.status &= !(1 << v); } None }
                o if o < SIZE => { self.regs[(o / 4) as usize] = v; None }
                _ => None,
            }
        }

        pub fn save_state(&self, w: &mut emu_core::snap::W) {
            w.tag("mip-v1");
            for &r in &self.regs { w.u32(r); }
            w.u64(self.status);
        }

        pub fn load_state(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
            r.tag("mip-v1")?;
            for x in self.regs.iter_mut() { *x = r.u32()?; }
            self.status = r.u64()?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `pcie-brcmstb` does before it scans: bridge out of reset, PERST# released, the link
    /// up; the root port is a 14e4:2712 bridge and the RP1 answers on its secondary bus only.
    #[test]
    fn the_link_comes_up_and_the_rp1_is_on_bus_1() {
        let mut p = Pcie::new();
        assert_eq!(p.read(MISC_PCIE_STATUS) & 0x30, 0, "link down in reset");
        p.write(RGR1_SW_INIT_1, 0, 4);
        p.write(MISC_PCIE_CTRL, 4, 4);
        assert_eq!(p.read(MISC_PCIE_STATUS), 0xb0);
        assert_eq!(p.read(0), 0x2712_14e4);
        p.write(PRIV1_ID_VAL3, 0x0604_00, 4);
        assert_eq!(p.read(0x08) >> 8, 0x06_0400, "a PCI-PCI bridge");
        assert_eq!(p.read(RP_CAP + 0x10) >> 16 & 0x3ff, 0x42, "x4 at 5 GT/s");
        // bus numbers 0 -> 1..1
        p.write(0x18, 0x0001_0100, 4);
        p.write(EXT_CFG_INDEX, 1 << 20, 4);
        assert_eq!(p.read(EXT_CFG_DATA), 0x0001_1de4);
        p.write(EXT_CFG_INDEX, 1 << 20 | 1 << 15, 4);
        assert_eq!(p.read(EXT_CFG_DATA), u32::MAX, "device 1: nobody");
        // a byte write to the RP1's command register goes through its own masks
        p.write(EXT_CFG_INDEX, 1 << 20, 4);
        p.write(EXT_CFG_DATA + 4, 0x06, 1);
        assert_eq!(p.rp1.config.command(), 6);
        // MDIO to the SerDes completes at once
        p.write(MDIO_WR_DATA, 0x8000_1234, 4);
        assert_eq!(p.read(MDIO_WR_DATA) & 0x8000_0000, 0);
    }

    #[test]
    fn the_mip_raises_an_spi_per_vector_unless_masked() {
        let mut m = mip::Mip::default();
        assert_eq!(m.write(0, 6), Some(32 + 128 + 6));
        assert_eq!(m.read(0x80), 1 << 6);
        m.write(0x40, 1 << 7);
        assert_eq!(m.write(0, 7), None);
        assert_eq!(m.write(0, 64), None);
    }
}
