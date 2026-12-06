//! One of the RP1's two USB 3 hosts (`usb@200000`, `usb@300000`): a Synopsys DWC3 core in host
//! mode (Linux `dwc3`, "snps,dwc3") around an xHCI, sbc-emu's generic one
//! (`peripherals::xhci`).
//!
//! The xHCI registers are at the start of the block (the first 4 KiB answer; DWC3's xHCI window
//! reaches 0x7fff), the DWC3 global registers at 0xc100. The globals say what the driver needs
//! to bind in host mode: a DWC_usb3 3.30a (GSNPSID) built host-only (GHWPARAMS0), with a UTMI+
//! high-speed PHY (GHWPARAMS3); the rest keep what is written. Each controller has one USB 2.0
//! and one USB 3.0 root port, as each of the Pi 5's pairs of USB-A sockets; the emulated USB
//! devices plug into the USB 2.0 port (the keyboard on the first controller, the tablet on the
//! second). The interrupt is the RP1's USBHOSTn_0 line (edge triggered in the device tree).
use emu_core::usb::{DevId, Devices};
use peripherals::dma::Dma;
use peripherals::xhci::{Layout, Xhci};

const XHCI_WINDOW: u64 = 0x1000;
const GLOBALS: u64 = 0xc100;
const GLOBALS_END: u64 = 0xd000;
const GSNPSID: u64 = 0xc120;
const GHWPARAMS0: u64 = 0xc140;
const GHWPARAMS3: u64 = 0xc14c;
const GSTS: u64 = 0xc118;
const DCTL: u64 = 0xc704;

pub struct Dwc3 {
    pub xhci: Xhci,
    pub devs: Devices,
    /// the DWC3 global registers (0xc100..0xd000) as written
    globals: Vec<u32>,
}

impl Default for Dwc3 {
    fn default() -> Self { Self::new() }
}

impl Dwc3 {
    pub fn new() -> Self {
        Dwc3 { xhci: Xhci::new(Layout { usb2: 0..1, usb3: 1..2 }), devs: Devices::default(), globals: vec![0; ((GLOBALS_END - GLOBALS) / 4) as usize] }
    }

    /// Plug `dev` into the USB 2.0 root port.
    pub fn attach(&mut self, dev: DevId) { self.xhci.attach(&[Some(dev)]); }

    pub fn irq(&self) -> bool { self.xhci.irq() }

    pub fn read(&mut self, o: u64) -> u32 {
        match o {
            o if o < XHCI_WINDOW => self.xhci.read(o),
            GSNPSID => 0x5533_330a,
            // host only, 64-bit master bus (MDWIDTH 64), AXI
            GHWPARAMS0 => 0x0020_4001,
            // UTMI+ high-speed PHY, USB 3 PIPE PHY
            GHWPARAMS3 => 1 << 2 | 1,
            GSTS => 1, // CURMOD: host
            GLOBALS..GLOBALS_END => self.globals[((o - GLOBALS) / 4) as usize],
            _ => 0,
        }
    }

    pub fn write(&mut self, o: u64, v: u32, ram: &mut [u8]) {
        match o {
            o if o < XHCI_WINDOW => {
                let mut dma = Dma { ram, base: super::gem::DMA_BASE };
                self.xhci.write(o, v, &mut dma, &mut self.devs);
            }
            GSNPSID | GHWPARAMS0..=0xc15c => {}
            // the device-mode core soft reset completes at once
            DCTL => self.globals[((o - GLOBALS) / 4) as usize] = v & !(1 << 30),
            GLOBALS..GLOBALS_END => self.globals[((o - GLOBALS) / 4) as usize] = v,
            _ => {}
        }
    }

    /// Time moved to `now` (ns): transfers that wait for a device, isochronous ones.
    pub fn tick(&mut self, now: u64, ram: &mut [u8]) {
        let mut dma = Dma { ram, base: super::gem::DMA_BASE };
        self.xhci.tick(now, &mut dma, &mut self.devs);
    }

    pub fn next_event(&self) -> Option<u64> { self.xhci.next_event(&self.devs) }

    pub fn save_state(&self, w: &mut emu_core::snap::W) {
        use emu_core::snap::Snap;
        w.tag("rp1-dwc3-v1");
        self.xhci.save(w);
        self.devs.save(w);
        for &g in &self.globals { w.u32(g); }
    }

    pub fn load_state(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        use emu_core::snap::Snap;
        r.tag("rp1-dwc3-v1")?;
        self.xhci.load(r)?;
        self.devs.load(r)?;
        for g in self.globals.iter_mut() { *g = r.u32()?; }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `dwc3` checks before it hands the block to `xhci-plat`: a DWC_usb3 in host mode,
    /// and an xHCI whose supported-protocol capabilities give one USB 2.0 and one USB 3.0 port.
    #[test]
    fn the_core_is_a_host_only_dwc3_with_an_xhci() {
        let mut d = Dwc3::new();
        assert_eq!(d.read(GSNPSID) >> 16, 0x5533);
        assert_eq!(d.read(GHWPARAMS0) & 3, 1, "host");
        assert_eq!(d.read(0) & 0xff, 0x20, "CAPLENGTH");
        assert_eq!(d.read(4) >> 24, 2, "two root ports");
        let mut ram = vec![0u8; 16];
        d.write(0xc110, 0x1234, &mut ram);
        assert_eq!(d.read(0xc110), 0x1234, "GCTL keeps what is written");
        // the protocol capabilities: USB 2.0 port 1, USB 3.0 port 2
        assert_eq!(d.read(0x500) >> 24, 2);
        assert_eq!(d.read(0x508) & 0xffff, 0x0101);
        assert_eq!(d.read(0x510) >> 24, 3);
        assert_eq!(d.read(0x518) & 0xffff, 0x0102);
    }
}
