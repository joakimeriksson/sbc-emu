//! The Pi 4B machine: up to four cores, their bus, virtual time and devices.
//!
//! Virtual time: one retired instruction = 1 ns. The generic counter runs at 54 MHz (the Pi 4's
//! crystal) derived from that time. A core in `wfi` skips to the next timer deadline.
use crate::gic::Gic;
use crate::mailbox::Mailbox;
use crate::sdhci::Sdhci;
use crate::dwc2::Dwc2;
use crate::genet::Genet;
use crate::pl011::Pl011;
use arm_a64::Cpu;
use emu_core::{Bus, Core, Fault, Trap};

pub const CNTFRQ: u64 = 54_000_000;
pub const UART0: u64 = 0xfe20_1000;
pub const GICD: u64 = 0xff84_1000;
pub const GICC: u64 = 0xff84_2000;
pub const PERIPH: u64 = 0xfc00_0000;
pub const MBOX: u64 = 0xfe00_b880;
pub const EMMC2: u64 = 0xfe34_0000;
/// the second SD host, wired to the Wi-Fi chip (\"mmcnr\" in the vendor tree)
pub const SDHOST_WIFI: u64 = 0xfe30_0000;
pub const USB: u64 = 0xfe98_0000;
pub const GENET: u64 = 0xfd58_0000;
pub const GPIO: u64 = 0xfe20_0000;
pub const SPI0: u64 = 0xfe20_4000;
pub const I2C1: u64 = 0xfe80_4000;
pub const RNG: u64 = 0xfe10_4000;
pub const AVS: u64 = 0xfd5d_2000;
pub const PM: u64 = 0xfe10_0000;
pub const SYSTIMER: u64 = 0xfe00_3000;
pub const AUX: u64 = 0xfe21_5000;
pub const DMA: u64 = 0xfe00_7000;
pub const PCM: u64 = 0xfe20_3000;
/// GPU memory carve-out at the top of RAM (firmware `gpu_mem=64`), holding the framebuffer
pub const GPU_MEM: u64 = 64 << 20;
const PPI_VTIMER: usize = 27;
const PPI_PTIMER: usize = 30;
const SPI_UART0: usize = 32 + 121;
const SPI_MBOX: usize = 32 + 33;
const SPI_EMMC2: usize = 32 + 126;
const SPI_USB: usize = 32 + 73;
const SPI_GENET0: usize = 32 + 157;
const SPI_GPIO0: usize = 32 + 113;
const SPI_I2C: usize = 32 + 117;
const SPI_SPI: usize = 32 + 118;
const SPI_GENET1: usize = 32 + 158;
const SPI_SYSTIMER: usize = 32 + 64;
const SPI_AUX: usize = 32 + 93;
const SPI_DMA0: usize = 32 + 80;
const SPI_PCIE_INTA: usize = 32 + 143;

pub struct Soc {
    pub ram: Vec<u8>,
    /// the core whose access is on the bus (banked GIC registers)
    pub cur: usize,
    pub gic: Gic,
    pub uart: Pl011,
    pub mbox: Mailbox,
    pub sd: Sdhci,
    /// SDIO host with the CYW43455 Wi-Fi chip
    pub wifi: Sdhci,
    /// the network behind the Wi-Fi access point
    pub wifi_net: Option<sbc_net::net::VirtualNet>,
    pub usb: Dwc2,
    /// PCIe root complex with the VL805 xHCI (the USB-A ports)
    pub pcie: crate::pcie::Pcie,
    /// USB devices, plugged into the DWC2 or the xHCI ports
    pub devs: crate::usbdev::Devices,
    pub genet: Genet,
    pub gpio: crate::gpio::Gpio,
    pub i2c: crate::i2c::I2c,
    pub spi: crate::spi::Spi,
    pub rng: crate::periph::Rng200,
    pub avs: crate::periph::Avs,
    pub pm: crate::periph::Pm,
    pub systimer: crate::periph::SysTimer,
    /// the mini UART (ttyS0)
    pub aux: crate::periph::AuxUart,
    /// AXI bridge (ASB) control registers
    asb: [u32; 12],
    pub dma: crate::dma::Dma,
    /// PCM/I²S with a PCM5102A DAC behind it
    pub i2s: crate::i2s::I2s,
    /// the Bluetooth controller on the mini UART (None: the mini UART is a serial port)
    pub bt: Option<crate::bluetooth::Bluetooth>,
    /// the vc4 display pipeline (HVS, pixel valve, HDMI0) for the KMS driver; None: the
    /// firmware's framebuffer (`simple-framebuffer`) is the display
    pub vc4: Option<crate::vc4::Vc4>,
    /// the V3D 4.2 3D GPU for the `v3d` DRM driver (with vc4 KMS, as dtoverlay=vc4-kms-v3d)
    pub v3d: Option<v3d::V3d>,
    /// when DREQ-paced DMA wants another look (ns; Some(0): now)
    pace_next: Option<u64>,
    /// the network behind the Ethernet port (None = cable unplugged)
    pub net: Option<sbc_net::net::VirtualNet>,
    pub unknown: Vec<u64>,
    /// a device register was touched: interrupt lines must be re-derived
    pub dirty: bool,
}

/// DMA bus addresses: the peripheral window at 0x7e.., RAM itself (the device tree maps device
/// addresses 1:1, so with more than 1 GiB they reach past 0x4000_0000), and the VideoCore RAM
/// aliases at 0x40../0x80../0xc0.. above the end of RAM.
pub(crate) fn dma_phys(a: u32, ram_len: u64) -> u64 {
    let a = a as u64;
    if (0x7e00_0000..0x7f00_0000).contains(&a) { a + 0x8000_0000 }
    else if a < ram_len { a }
    else if a >= 0x4000_0000 && a < 0xfc00_0000 { a & 0x3fff_ffff } else { a }
}

impl crate::dma::DmaBus for Soc {
    fn phys(&self, bus: u32) -> u64 { dma_phys(bus, self.ram.len() as u64) }
}

impl Soc {
    pub(crate) fn mmio_read(&mut self, a: u64) -> Result<u32, Fault> {
        self.dirty = true;
        Ok(match a {
            UART0..=0xfe20_1fff => self.uart.read(a - UART0),
            MBOX..=0xfe00_b8bf => self.mbox.read(a - MBOX),
            EMMC2..=0xfe34_00ff => self.sd.read(a - EMMC2),
            SDHOST_WIFI..=0xfe30_00ff => self.wifi.read(a - SDHOST_WIFI),
            USB..=0xfe98_ffff => self.usb.read(a - USB),
            crate::pcie::BASE..=0xfd50_ffff => self.pcie.read(a - crate::pcie::BASE),
            crate::pcie::MEM_CPU..=0x6_03ff_ffff => self.pcie.mem_read(a),
            GENET..=0xfd58_ffff => self.genet.read(a - GENET),
            GPIO..=0xfe20_00ff => self.gpio.read(a - GPIO),
            SPI0..=0xfe20_41ff => self.spi.read(a - SPI0),
            I2C1..=0xfe80_4fff => self.i2c.read(a - I2C1),
            RNG..=0xfe10_40ff => self.rng.read(a - RNG),
            AVS..=0xfd5d_2eff => self.avs.read(a - AVS),
            PM..=0xfe10_0113 => self.pm.read(a - PM),
            SYSTIMER..=0xfe00_301b => self.systimer.read(a - SYSTIMER),
            AUX..=0xfe21_50ff => { let v = self.aux.read(a - AUX); self.bt_pump(); v }
            DMA..=0xfe00_7fff => self.dma.read(a - DMA),
            PCM..=0xfe20_3023 => self.i2s.read(a - PCM),
            crate::vc4::HVS..=0xfe40_7fff if self.vc4.is_some() => self.vc4.as_ref().unwrap().hvs_read(a - crate::vc4::HVS),
            crate::vc4::PV2..=0xfe20_a0ff if self.vc4.is_some() => self.vc4.as_ref().unwrap().pv_read(a - crate::vc4::PV2),
            crate::vc4::HDMI_WIN..=0xfef0_ffff if self.vc4.is_some() => self.vc4.as_mut().unwrap().win_read(a - crate::vc4::HDMI_WIN),
            crate::vc4::HD..=0xfef2_00ff if self.vc4.is_some() => self.vc4.as_ref().unwrap().hd_read(a - crate::vc4::HD),
            crate::vc4::TXP..=0xfe00_401f if self.vc4.is_some() => self.vc4.as_ref().unwrap().txp_read(a - crate::vc4::TXP),
            v3d::BASE..=0xfec0_7fff if self.v3d.is_some() => self.v3d.as_mut().unwrap().read(a - v3d::BASE),
            // AXI bridges (ASB): the ID register; a stop request (bit 0) is acknowledged (bit 1) at once
            0xfe00_a000..=0xfe00_a02f | 0xfec1_1000..=0xfec1_102f => match a & 0xff { 0x20 => 0x6272_6467, o => { let r = self.asb[(o / 4) as usize % 12]; (r & !2) | ((r & 1) << 1) } },
            GICD..=0xff84_1fff => self.gic.dist_read(self.cur, a - GICD),
            GICC..=0xff84_3fff => self.gic.cpu_read(self.cur, a - GICC),
            PERIPH..=0xffff_ffff => { self.note(a); 0 }
            _ => return Err(Fault::Unmapped),
        })
    }
    /// `size`-byte write of `v` at `a` (unshifted value, any alignment within the word).
    fn mmio_write(&mut self, a: u64, v: u32, size: u32) -> Result<(), Fault> {
        self.dirty = true;
        if (EMMC2..=0xfe34_00ff).contains(&a) { self.sd.write(a - EMMC2, v, size, &mut self.ram); return Ok(()); }
        if (SDHOST_WIFI..=0xfe30_00ff).contains(&a) { self.wifi.write(a - SDHOST_WIFI, v, size, &mut self.ram); return Ok(()); }
        if (crate::pcie::BASE..=0xfd50_ffff).contains(&a) { self.pcie.write(a - crate::pcie::BASE, v, size); return Ok(()); }
        if (GICD..=0xff84_1fff).contains(&a) && size < 4 {
            // byte-accessible registers (priorities, targets): read-modify-write of the word
            let (o, sh) = ((a - GICD) & !3, 8 * (a & 3));
            let mask = if size == 1 { 0xffu32 } else { 0xffff };
            let v = if (0x400..0xc00).contains(&o) { (self.gic.dist_read(self.cur, o) & !(mask << sh)) | ((v & mask) << sh) } else { (v & mask) << sh };
            self.gic.dist_write(self.cur, o, v);
            return Ok(());
        }
        let a = a & !3;
        match a {
            UART0..=0xfe20_1fff => self.uart.write(a - UART0, v),
            MBOX..=0xfe00_b8bf => self.mbox.write(a - MBOX, v, &mut self.ram),
            USB..=0xfe98_ffff => self.usb.write(a - USB, v, &mut self.ram, &mut self.devs),
            crate::pcie::MEM_CPU..=0x6_03ff_ffff => self.pcie.mem_write(a, v, &mut self.ram, &mut self.devs),
            GENET..=0xfd58_ffff => self.genet.write(a - GENET, v, &mut self.ram),
            GPIO..=0xfe20_00ff => {
                let ce0_before = self.gpio.level(8);
                self.gpio.write(a - GPIO, v);
                if self.gpio.level(8) && !ce0_before { self.spi.deselect(); } // CE0 released
            }
            SPI0..=0xfe20_41ff => { let ce0 = !self.gpio.level(8); self.spi.write(a - SPI0, v, ce0); }
            I2C1..=0xfe80_4fff => self.i2c.write(a - I2C1, v),
            RNG..=0xfe10_40ff => self.rng.write(a - RNG, v),
            AVS..=0xfd5d_2eff => {}
            PM..=0xfe10_0113 => {
                // the V3D reset line (PM_GRAFX.V3DRSTN) going low resets the GPU
                let before = self.pm.read(0x10c);
                self.pm.write(a - PM, v);
                if before & (1 << 6) != 0 && self.pm.read(0x10c) & (1 << 6) == 0 { if let Some(g) = self.v3d.as_mut() { g.reset(); } }
            }
            SYSTIMER..=0xfe00_301b => self.systimer.write(a - SYSTIMER, v),
            AUX..=0xfe21_50ff => { self.aux.write(a - AUX, v); self.bt_pump(); }
            DMA..=0xfe00_7fff => if let Some(n) = self.dma.write(a - DMA, v) { self.dma_run(n) },
            PCM..=0xfe20_3023 => self.i2s.write(a - PCM, v),
            crate::vc4::HVS..=0xfe40_7fff if self.vc4.is_some() => self.vc4.as_mut().unwrap().hvs_write(a - crate::vc4::HVS, v),
            crate::vc4::PV2..=0xfe20_a0ff if self.vc4.is_some() => self.vc4.as_mut().unwrap().pv_write(a - crate::vc4::PV2, v),
            crate::vc4::HDMI_WIN..=0xfef0_ffff if self.vc4.is_some() => self.vc4.as_mut().unwrap().win_write(a - crate::vc4::HDMI_WIN, v),
            crate::vc4::HD..=0xfef2_00ff if self.vc4.is_some() => self.vc4.as_mut().unwrap().hd_write(a - crate::vc4::HD, v),
            crate::vc4::TXP..=0xfe00_401f if self.vc4.is_some() => self.vc4.as_mut().unwrap().txp_write(a - crate::vc4::TXP, v),
            v3d::BASE..=0xfec0_7fff if self.v3d.is_some() => self.v3d.as_mut().unwrap().write(a - v3d::BASE, v, &mut self.ram),
            0xfe00_a000..=0xfe00_a02f | 0xfec1_1000..=0xfec1_102f => self.asb[((a & 0xff) / 4) as usize % 12] = v & 0x00ff_ffff,
            GICD..=0xff84_1fff => self.gic.dist_write(self.cur, a - GICD, v),
            GICC..=0xff84_3fff => self.gic.cpu_write(self.cur, a - GICC, v),
            PERIPH..=0xffff_ffff => self.note(a),
            _ => return Err(Fault::Unmapped),
        }
        Ok(())
    }
    /// Exchange frames between the Ethernet MAC and the virtual network.
    pub(crate) fn pump_network(&mut self, now: u64) {
        let soc = self;
        let now_us = now / 1000;
        match soc.net.as_mut() {
            Some(net) => {
                for f in std::mem::take(&mut soc.genet.tx_out) { soc.genet.rx_queue.extend(net.handle(&f, now_us)); }
                soc.genet.rx_queue.extend(net.poll(now_us));
            }
            None => soc.genet.tx_out.clear(),
        }
        if soc.genet.rx_queue.len() > 512 { soc.genet.rx_queue.drain(..soc.genet.rx_queue.len() - 512); }
        soc.genet.deliver(&mut soc.ram);
        // Wi-Fi: the associated interface's frames go to the network behind the access point
        if let (Some(card), Some(wnet)) = (soc.wifi.sdio.as_mut(), soc.wifi_net.as_mut()) {
            let mut replies = Vec::new();
            for f in card.take_tx() { replies.extend(wnet.handle(&f, now_us)); }
            replies.extend(wnet.poll(now_us));
            for r in replies { card.deliver(&r); }
        }
    }

    /// Device interrupt lines into the GIC at virtual time `now` (ns).
    pub(crate) fn device_lines(&mut self, now: u64) {
        self.i2s.bclk = self.mbox.audio_clk;
        if self.pace_next.is_some_and(|t| now >= t) { self.dma_pace(now); }
        let u = self.uart.irq();
        self.gic.set_level(SPI_UART0, u);
        self.gpio.now_ns = now;
        let banks = self.gpio.irq();
        for (k, b) in banks.iter().enumerate() { self.gic.set_level(SPI_GPIO0 + k, *b); }
        self.gic.set_level(SPI_GPIO0 + 3, banks.iter().any(|b| *b));
        let i2c = self.i2c.irq();
        self.gic.set_level(SPI_I2C, i2c);
        let spi = self.spi.irq();
        self.gic.set_level(SPI_SPI, spi);
        let (g0, g1) = (self.genet.irq0(), self.genet.irq1());
        self.gic.set_level(SPI_GENET0, g0);
        self.gic.set_level(SPI_GENET1, g1);
        let usb = self.usb.irq();
        self.gic.set_level(SPI_USB, usb);
        let xhci = self.pcie.irq();
        self.gic.set_level(SPI_PCIE_INTA, xhci);
        // EMMC2 and the Wi-Fi SD host share SPI 126, as on the Pi 4
        let sd = self.sd.irq() || self.wifi.irq();
        self.gic.set_level(SPI_EMMC2, sd);
        let mb = self.mbox.irq();
        self.gic.set_level(SPI_MBOX, mb);
        self.pm.now = now;
        self.systimer.set_now(now);
        for k in 0..4 { let l = self.systimer.irq(k); self.gic.set_level(SPI_SYSTIMER + k, l); }
        let aux = self.aux.irq();
        self.gic.set_level(SPI_AUX, aux);
        for n in 0..11 { let l = self.dma.irq(n); self.gic.set_level(SPI_DMA0 + n, l); }
        if let Some(v) = self.vc4.as_mut() {
            v.tick(now);
            let l = v.irq_pv();
            self.gic.set_level(crate::vc4::SPI_PV2, l);
            let h = v.irq_hvs();
            self.gic.set_level(crate::vc4::SPI_HVS, h);
        }
        if let Some(g) = self.v3d.as_mut() { g.tick(now); let l = g.irq(); self.gic.set_level(32 + v3d::SPI, l); }
        self.dirty = false;
    }

    /// Feed DREQ-paced DMA channels what their peripherals asked for up to `now` (ns): the
    /// PCM's transmit FIFO (DREQ 2) and HDMI0's audio FIFO (DREQ 10).
    pub(crate) fn dma_pace(&mut self, now: u64) {
        let mut demands = [(crate::i2s::DREQ_TX, self.i2s.tx_demand(now)), (crate::vc4::DREQ_HDMI0, self.vc4.as_mut().map_or(0, |v| v.mai_demand(now)))];
        let mut words = Vec::new();
        let mut dma = std::mem::take(&mut self.dma);
        dma.pace(&mut demands, self, &mut words);
        self.dma = dma;
        for (dreq, v) in words {
            if dreq == crate::i2s::DREQ_TX { self.i2s.push(v); } else if let Some(vc) = self.vc4.as_mut() { vc.mai_push(v); }
        }
        // HDMI audio comes out where the DAC's does
        if let Some(vc) = self.vc4.as_mut() {
            if !vc.audio.is_empty() { self.i2s.rate = vc.audio_rate; self.i2s.out.extend(vc.audio.drain(..)); }
        }
        self.pace_next = if self.dma.paced_active() { Some(now + 500_000) } else { None };
    }

    /// DMA channel `n` was made active: walk its control blocks now, up to one that waits
    /// for a DREQ.
    fn dma_run(&mut self, n: usize) {
        let mut dma = std::mem::take(&mut self.dma);
        let paced = dma.run(n, self);
        self.dma = dma;
        if paced { self.pace_next = Some(0); }
    }

    /// The size of what the HDMI output shows now.
    /// The mode HDMI shows right now (None while the display is off).
    pub fn shown_size(&self) -> Option<(u32, u32)> {
        match self.vc4.as_ref() { Some(v) if v.active() => v.size(), _ => self.mbox.fb.allocated.then(|| self.mbox.fb_size()) }
    }

    pub fn display_size(&self) -> (u32, u32) {
        self.vc4.as_ref().and_then(|v| v.size()).unwrap_or_else(|| self.mbox.fb_size())
    }

    /// What the HDMI output shows, as RGBA: the HVS's composition while the KMS driver drives
    /// the display, else the firmware framebuffer.
    pub fn render(&self, out: &mut Vec<u8>) -> Option<(u32, u32)> {
        if let Some(v) = self.vc4.as_ref().filter(|v| v.active()) { return v.render(&self.ram, out); }
        self.mbox.render(&self.ram, out)
    }

    /// Bluetooth on the mini UART: what the host sent goes to the controller, and the
    /// controller's bytes fill the receive FIFO as it empties.
    pub(crate) fn bt_pump(&mut self) {
        let Some(bt) = self.bt.as_mut() else { return };
        if !self.aux.out.is_empty() { let b = std::mem::take(&mut self.aux.out); bt.receive(&b); }
        while self.aux.rx_room() { match bt.tx.pop_front() { Some(b) => self.aux.push_rx(b), None => break } }
    }

    /// USB time: DWC2 frames, xHCI polling of devices with input.
    pub(crate) fn usb_tick(&mut self, now: u64) {
        if let Some(bt) = self.bt.as_mut() { bt.tick(now); }
        self.bt_pump();
        self.usb.tick(now);
        // the OTG port's held transfers: a device that has data now completes them
        let port = self.usb.port;
        self.usb.poll(&mut self.ram, &mut crate::usbdev::RootPort { port, devs: &mut self.devs });
        self.pcie.xhci.tick(now, &mut self.ram, &mut self.devs);
    }

    /// The next USB deadline.
    pub(crate) fn usb_next_event(&self) -> Option<u64> {
        let x = self.pcie.xhci.next_event(&self.devs);
        let bt = self.bt.as_ref().and_then(|b| b.next_event());
        let vb = self.vc4.as_ref().and_then(|v| v.next_event());
        let gpu = self.v3d.as_ref().and_then(|g| g.next_event());
        [self.usb.next_event(), x, self.pace_next, bt, vb, gpu].into_iter().flatten().min()
    }

    fn note(&mut self, a: u64) {
        let page = a & !0xfff;
        if !self.unknown.contains(&page) {
            self.unknown.push(page);
            eprintln!("[sbc-emu] unmodelled peripheral access at {a:#x}");
        }
    }
    #[inline]
    fn ram_slice(&mut self, a: u64, n: usize) -> Option<&mut [u8]> {
        let o = a as usize;
        if a < self.ram.len() as u64 && o + n <= self.ram.len() { Some(&mut self.ram[o..o + n]) } else { None }
    }
}

macro_rules! ram_rw {
    ($r:ident, $w:ident, $t:ty, $n:expr) => {
        #[inline]
        fn $r(&mut self, a: u64) -> Result<$t, Fault> {
            if let Some(s) = self.ram_slice(a, $n) { return Ok(<$t>::from_le_bytes(s.try_into().unwrap())); }
            let v = self.mmio_read(a & !3)? as u64 >> (8 * (a & 3));
            Ok(v as $t)
        }
        #[inline]
        fn $w(&mut self, a: u64, v: $t) -> Result<(), Fault> {
            if let Some(s) = self.ram_slice(a, $n) { s.copy_from_slice(&v.to_le_bytes()); return Ok(()); }
            self.mmio_write(a, v as u32, $n)
        }
    };
}

impl Bus for Soc {
    ram_rw!(read8, write8, u8, 1);
    ram_rw!(read16, write16, u16, 2);
    ram_rw!(read32, write32, u32, 4);
    fn read64(&mut self, a: u64) -> Result<u64, Fault> {
        if let Some(s) = self.ram_slice(a, 8) { return Ok(u64::from_le_bytes(s.try_into().unwrap())); }
        let lo = self.mmio_read(a)? as u64;
        let hi = self.mmio_read(a + 4)? as u64;
        Ok(lo | (hi << 32))
    }
    fn write64(&mut self, a: u64, v: u64) -> Result<(), Fault> {
        if let Some(s) = self.ram_slice(a, 8) { s.copy_from_slice(&v.to_le_bytes()); return Ok(()); }
        self.mmio_write(a, v as u32, 4)?;
        self.mmio_write(a + 4, (v >> 32) as u32, 4)
    }
}

pub use emu_core::Stop;

/// What a core is doing between rounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreState {
    /// powered off (PSCI CPU_OFF, or a secondary never started)
    Off,
    Run,
    /// `wfi`: asleep until its interrupt line rises
    Wfi,
    /// `wfe` with no other core running: asleep until another core runs or time is skipped
    Wfe,
}

/// Virtual time each core runs per round while several cores are runnable (ns = instructions);
/// `SBC_QUANTUM` overrides it (experiments).
fn quantum() -> u64 {
    static Q: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *Q.get_or_init(|| std::env::var("SBC_QUANTUM").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000))
}

pub struct Machine {
    pub cpus: Vec<Cpu>,
    pub state: Vec<CoreState>,
    pub soc: Soc,
    /// virtual time in ns: the latest time any core or device has seen
    pub now: u64,
    pub exceptions: u64,
    pub irqs: u64,
    /// the core running now (or last): it holds the shared JIT
    cur: usize,
    /// instruction count of the current core at which interrupt lines must be re-evaluated
    next_check: u64,
    /// virtual time at which the current round ends (u64::MAX: one core runs alone)
    round_end: u64,
    /// a debugger's breakpoints (interpreter only, see `set_debugging`)
    pub breakpoints: emu_core::debug::Breakpoints,
    /// a restore failed half way: nothing but a reset may follow
    pub in_pieces: bool,
    /// the deadline of the last idle stop (`idle_until` wakes sleeping cores there, not before)
    idle_target: u64,
    /// run the cores on their own host threads (faster with several busy cores, not repeatable);
    /// false: one thread, cores in turns, deterministic
    pub multi: bool,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) mt: Option<crate::mt::Mt>,
}

impl Machine {
    pub fn new(ram: usize) -> Self { Self::with_cpus(ram, 1) }

    /// A Pi 4 with `ncpu` Cortex-A72 cores (the board has 4); only core 0 starts.
    pub fn with_cpus(ram: usize, ncpu: usize) -> Self {
        let ncpu = ncpu.clamp(1, 4);
        let fb_base = (ram as u64).saturating_sub(GPU_MEM); // tiny test machines have less RAM than that
        // the QPU JIT shares the page's function table with the CPU's: registered here, before
        // any V3D exists, so every way the page makes one (boot, restart, snapshot) has it
        #[cfg(target_arch = "wasm32")]
        v3d::jit::set_reset_count(arm_a64::wasm_jit_resets);
        let soc = Soc { ram: vec![0; ram], cur: 0, gic: Gic::with_cpus(ncpu), uart: Pl011::new(), mbox: Mailbox::new(fb_base, GPU_MEM, 1024, 768), sd: Sdhci::new(None), wifi: { let mut h = Sdhci::new(None); h.sdio = Some(Box::new(crate::wifi::Cyw43455::new())); h }, wifi_net: None, usb: { let mut d = Dwc2::new(); d.port = None; d }, pcie: { let mut p = crate::pcie::Pcie::new(); p.xhci.attach(&[crate::usbdev::DevId::Keyboard, crate::usbdev::DevId::Tablet]); p }, devs: Default::default(), genet: Genet::new(), gpio: crate::gpio::Gpio::new(), i2c: crate::i2c::I2c::new(), spi: crate::spi::Spi::new(), rng: crate::periph::Rng200::new(), avs: crate::periph::Avs { temp_mc: 45_000 }, pm: crate::periph::Pm::new(), systimer: crate::periph::SysTimer::new(), aux: crate::periph::AuxUart::new(), asb: [0; 12], dma: crate::dma::Dma::new(), i2s: crate::i2s::I2s::new(), pace_next: None, bt: None, vc4: None, v3d: None, net: None, unknown: Vec::new(), dirty: true };
        let mut m = Machine { in_pieces: false, cpus: Vec::new(), state: vec![CoreState::Off; ncpu], soc, now: 0, exceptions: 0, irqs: 0, cur: 0, next_check: 0, round_end: u64::MAX, breakpoints: Default::default(), idle_target: 0, multi: false,
                             #[cfg(not(target_arch = "wasm32"))] mt: None };
        for k in 0..ncpu { let c = m.fresh_cpu(k); m.cpus.push(c); }
        m.state[0] = CoreState::Run;
        m
    }

    fn fresh_cpu(&mut self, k: usize) -> Cpu {
        let mut cpu = Cpu::new();
        cpu.sys.cntfrq = CNTFRQ;
        cpu.sys.mpidr = k as u64;
        cpu.firmware_calls_to_host = true;
        cpu.ram = self.soc.ram.as_mut_ptr();
        cpu.ram_len = self.soc.ram.len() as u64;
        // one compiled-pages map for all cores (IC IVAU broadcasts only where code was compiled)
        cpu.code_pages = Some(match self.cpus.first().and_then(|c| c.code_pages.clone()) {
            Some(m) => m,
            None => Cpu::code_page_map(cpu.ram_len),
        });
        cpu
    }

    /// Core 0 (status displays; the boot core).
    pub fn cpu(&self) -> &Cpu { &self.cpus[0] }

    /// Instructions retired by all cores.
    pub fn instret(&self) -> u64 { self.cpus.iter().map(|c| c.instret).sum() }

    /// Turn the block JIT on (one code cache shared by all cores); returns whether it is active.
    pub fn enable_jit(&mut self) -> bool { self.cpus[self.cur].enable_jit() }
    pub fn disable_jit(&mut self) { for c in self.cpus.iter_mut() { c.jit = None; } }
    pub fn jit(&self) -> Option<&arm_a64::jit::Jit> { self.cpus[self.cur].jit.as_deref() }
    pub fn jit_mut(&mut self) -> Option<&mut arm_a64::jit::Jit> { let c = self.cur; self.cpus[c].jit.as_deref_mut() }

    pub fn load(&mut self, addr: u64, data: &[u8]) {
        self.soc.ram[addr as usize..addr as usize + data.len()].copy_from_slice(data);
    }

    /// Linux arm64 boot protocol: enter at EL1h (the firmware would enter at EL2; EL1 keeps the
    /// first bring-up free of hypervisor setup), MMU off, interrupts masked, x0 = DTB.
    pub fn boot_linux(&mut self, entry: u64, dtb: u64) {
        let cpu = &mut self.cpus[0];
        cpu.el = 1;
        cpu.spsel = true;
        cpu.daif = 0xf << 6;
        cpu.pc = entry;
        cpu.x = [0; 31];
        cpu.x[0] = dtb;
        // firmware leaves FP/SIMD accessible
        cpu.sys.cpacr_el1 = 3 << 20;
    }

    fn ns_of_count(c: u64) -> u64 { (c / 27 * 500) + (c % 27 * 500).div_ceil(27) }

    /// Move core `k`'s clock to `t` if it is behind (a sleeping core's time follows the machine).
    fn catch_up(&mut self, k: usize, t: u64) {
        let c = &mut self.cpus[k];
        if c.now_ns() < t { c.sys.time_base_ns = t; c.sys.time_base_instret = c.instret; }
    }

    /// Make core `k` the running one: it takes the shared JIT; the core that stops running
    /// loses its exclusive reservation (another core may now write the location).
    fn switch_to(&mut self, k: usize) {
        if k != self.cur {
            let (a, b) = (self.cur, k);
            let (lo, hi) = self.cpus.split_at_mut(a.max(b));
            let (pa, pb) = if a < b { (&mut lo[a], &mut hi[0]) } else { (&mut hi[0], &mut lo[b]) };
            pa.hand_jit_to(pb);
            pa.clear_exclusive();
            self.cur = k;
        }
        self.soc.cur = k;
        self.next_check = 0;
        // its turn starts at the round's start, maybe before times the others have already read
        // from the counter: it must not read the counter behind them
        arm_a64::sysreg::set_counter_floor(&mut self.cpus, k);
    }

    fn update_irqs(&mut self) {
        let c = self.cur;
        let t = self.cpus[c].now_ns();
        if t > self.now { self.now = t; }
        let now = self.now;
        for k in 0..self.cpus.len() {
            if self.state[k] == CoreState::Off { continue; }
            if k != c && self.state[k] != CoreState::Run { self.catch_up(k, now); }
            let cpu = &mut self.cpus[k];
            cpu.refresh_counter();
            cpu.sys.timers_changed = false;
            let cnt = cpu.sys.cnt;
            let v = cpu.sys.vtimer.firing(cnt.wrapping_sub(cpu.sys.cntvoff));
            let p = cpu.sys.ptimer.firing(cnt);
            self.soc.gic.set_ppi(k, PPI_VTIMER, v);
            self.soc.gic.set_ppi(k, PPI_PTIMER, p);
        }
        let now = self.now;
        self.soc.pump_network(now);
        self.soc.usb_tick(now);
        self.soc.device_lines(now);
        for k in 0..self.cpus.len() {
            if self.state[k] == CoreState::Off { continue; }
            let irq = self.soc.gic.irq_out(k);
            self.cpus[k].set_irq(irq, false);
            if irq && matches!(self.state[k], CoreState::Wfi | CoreState::Wfe) {
                // woken: from now on the cores take turns
                self.state[k] = CoreState::Run;
                self.round_end = self.round_end.min(t + quantum());
            }
        }
        self.soc.dirty = false;
        // next forced re-evaluation: the earliest deadline still ahead (of this core, a sleeping
        // core or a device), at most 1 ms ahead; cores waiting for their turn look at their own
        // timers when they run, and lines already raised stay raised
        let horizon = t + 1_000_000;
        let due = self.deadline_after(t, c).unwrap_or(horizon).min(horizon);
        self.next_check = self.cpus[c].instret + (due - t);
    }

    /// The earliest deadline after `t` that core `c` running alone must notice: its own timers,
    /// those of sleeping cores, devices.
    fn deadline_after(&self, t: u64, c: usize) -> Option<u64> {
        let mut d: Option<u64> = [self.soc.usb_next_event(), self.soc.pm.next_event(), self.soc.systimer.next_event()]
            .into_iter().flatten().filter(|&x| x > t).min();
        for (k, cpu) in self.cpus.iter().enumerate() {
            if self.state[k] == CoreState::Off || (k != c && self.state[k] == CoreState::Run) { continue; }
            let s = &cpu.sys;
            for (tm, off) in [(s.vtimer, s.cntvoff), (s.ptimer, 0)] {
                if tm.ctl & 3 == 1 {
                    let ns = Self::ns_of_count(tm.cval.wrapping_add(off));
                    if ns > t { d = Some(d.map_or(ns, |x: u64| x.min(ns))); }
                }
            }
        }
        d
    }

    /// Next timer (of any core that is on) or device deadline in ns.
    fn next_deadline(&self) -> Option<u64> {
        let mut d: Option<u64> = [self.soc.usb_next_event(), self.soc.pm.next_event(), self.soc.systimer.next_event()].into_iter().flatten().min();
        for (k, cpu) in self.cpus.iter().enumerate() {
            if self.state[k] == CoreState::Off { continue; }
            let s = &cpu.sys;
            for (t, off) in [(s.vtimer, s.cntvoff), (s.ptimer, 0)] {
                if t.ctl & 3 == 1 {
                    let ns = Self::ns_of_count(t.cval.wrapping_add(off));
                    // an expired timer whose interrupt is off wakes nobody: it must not stop time
                    if ns > self.now { d = Some(d.map_or(ns, |x: u64| x.min(ns))); }
                }
            }
        }
        d
    }

    /// Run until the cores have retired `budget` instructions between them.
    ///
    /// The cores take turns in rounds of 20 µs of virtual time (`SBC_QUANTUM` ns) each, all starting the
    /// round at the same time, as if they ran in parallel. A core that is alone (the others off
    /// or asleep) runs without rounds until something wakes another one.
    pub fn run(&mut self, budget: u64) -> Stop {
        #[cfg(not(target_arch = "wasm32"))]
        if self.multi && self.breakpoints.at.is_empty() && !self.cpus.iter().any(|c| c.jit_off || !c.watch.is_empty()) {
            return self.run_threaded(std::time::Duration::from_millis(10));
        }
        if self.cpus[0].mt {
            // back on one thread (a debugger is attached): turn-taking semantics again
            for c in self.cpus.iter_mut() { c.mt = false; }
        }
        let end = self.instret().saturating_add(budget);
        let mut total = self.instret();
        // steps, not retired instructions, bound the call: faults do not retire
        let mut steps = budget;
        let mut storm = 0u32;
        let stop = 'run: loop {
            if total >= end || steps == 0 { break Stop::Budget; }
            self.update_irqs();
            if let Some(halt) = self.soc.pm.expired() { break if halt { Stop::PowerOff } else { Stop::Reset }; }
            let any_run = self.state.contains(&CoreState::Run);
            if any_run { for s in self.state.iter_mut() { if *s == CoreState::Wfe { *s = CoreState::Run; } } }
            let runnable = self.state.iter().filter(|s| **s == CoreState::Run).count();
            if runnable == 0 {
                let until = self.next_deadline().unwrap_or(self.now + 10_000_000).max(self.now);
                self.idle_target = until;
                break Stop::Idle(until);
            }
            let round_start = self.now;
            self.round_end = if runnable == 1 { u64::MAX } else { round_start + quantum() };
            let (last, n) = (self.breakpoints.last_turn(self.cur), self.cpus.len());
            let watching = !self.cpus[0].watch.is_empty();
            for i in 0..n {
                let k = self.breakpoints.turn(i, last, n, watching);
                if self.state[k] != CoreState::Run { continue; }
                if let Some(stop) = self.slice(k, round_start, &mut total, end, &mut steps, &mut storm) { break 'run stop; }
                if total >= end || steps == 0 { break; }
            }
        };
        let t = self.cpus[self.cur].now_ns();
        if t > self.now { self.now = t; }
        stop
    }

    /// Run core `k` from `round_start` until the round ends, it sleeps, or the budget is used.
    fn slice(&mut self, k: usize, round_start: u64, total: &mut u64, end: u64, steps: &mut u64, storm: &mut u32) -> Option<Stop> {
        self.switch_to(k);
        self.catch_up(k, round_start);
        // what a debugger has set only changes between runs
        let breaks = !self.breakpoints.at.is_empty();
        loop {
            let t = self.cpus[k].now_ns();
            if t >= self.round_end || *total >= end || *steps == 0 { return None; }
            if breaks && self.breakpoints.hit(k, self.cpus[k].pc) { return Some(Stop::Breakpoint(k)); }
            *steps -= 1;
            if self.soc.dirty || self.cpus[k].sys.timers_changed || self.cpus[k].instret >= self.next_check {
                self.update_irqs();
                if let Some(halt) = self.soc.pm.expired() { return Some(if halt { Stop::PowerOff } else { Stop::Reset }); }
            }
            let cpu = &mut self.cpus[k];
            let i0 = cpu.instret;
            // compiled code may chain blocks until the slice or budget ends or a device needs a look
            cpu.chain_until = i0.saturating_add(self.round_end - t).min(self.next_check).min(i0 + (end - *total));
            let r = cpu.step(&mut self.soc);
            *total += self.cpus[k].instret - i0;
            if let Some((a, kind)) = self.cpus[k].watch_hit.take() { if r.is_ok() { return Some(Stop::Watchpoint(k, a, kind)); } }
            if let Some(op) = self.cpus[k].tlbi_bcast.take() {
                for (j, o) in self.cpus.iter_mut().enumerate() { if j != k { o.tlb_invalidate(op); } }
            }
            if let Some(op) = self.cpus[k].ic_bcast.take() {
                // cores with their own JIT (after a multi-threaded run) drop that code too
                for (j, o) in self.cpus.iter_mut().enumerate() { if j != k { o.jit_invalidate(op); } }
            }
            match r {
                Ok(()) => *storm = 0,
                Err(Trap::Exception(_, el)) => {
                    self.exceptions += 1;
                    *storm += 1;
                    if *storm >= 1_000_000 {
                        let (e, cpu) = (el as usize, &self.cpus[k]);
                        return Some(Stop::ExceptionStorm { pc: cpu.pc, esr: cpu.esr[e], elr: cpu.elr[e], far: cpu.far[e], el });
                    }
                }
                Err(Trap::Interrupt(..)) => { self.irqs += 1; self.soc.dirty = true; }
                Err(Trap::Wait) => {
                    self.update_irqs();
                    if self.cpus[k].irq { continue; }
                    let others = (0..self.cpus.len()).any(|j| j != k && self.state[j] == CoreState::Run);
                    if self.cpus[k].last_wfe && others {
                        // waiting for another core (a lock, a flag): give the rest of the round away
                        if self.round_end != u64::MAX { let r = self.round_end; self.catch_up(k, r); }
                        return None;
                    }
                    self.state[k] = if self.cpus[k].last_wfe { CoreState::Wfe } else { CoreState::Wfi };
                    return None;
                }
                Err(Trap::HostCall(_)) => {
                    if let Some(stop) = self.psci(k) { return Some(stop); }
                    if self.state[k] != CoreState::Run { return None; }
                }
                Err(Trap::Unimplemented(pc, i)) => return Some(Stop::Unimplemented(pc, i)),
                Err(Trap::Hlt(n)) => return Some(Stop::Hlt(n)),
                Err(Trap::Brk(n)) => return Some(Stop::Brk(n)),
            }
        }
    }

    /// Plug the Ethernet port into the virtual 10.0.2.0/24 network; `nat` also relays guest
    /// TCP/UDP to the host's network (native builds only).
    pub fn connect_network(&mut self, nat: bool, log: bool) {
        let mut net = sbc_net::net::VirtualNet::new(log);
        #[cfg(not(target_arch = "wasm32"))]
        if nat { net.nat = Some(sbc_net::nat::Nat::new(log)); }
        let _ = nat;
        self.soc.net = Some(net);
        // the Wi-Fi access point's network (isolated: DHCP, DNS and local services)
        self.soc.wifi_net = Some(sbc_net::net::VirtualNet::new(log));
    }

    /// Relay host TCP address `host` to the guest's TCP `guest_port` over Ethernet (QEMU's
    /// hostfwd); needs `connect_network` with NAT first.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn forward_tcp(&mut self, host: std::net::SocketAddr, guest_port: u16) -> Result<(), String> {
        let nat = self.soc.net.as_mut().and_then(|n| n.nat.as_mut()).ok_or("port forwarding needs --net nat")?;
        nat.add_forward(host, guest_port).map_err(|e| format!("{host}: {e}"))
    }

    /// Physical inputs of the emulated board's sensors: temp (degC), pressure (hPa), humidity (%RH).
    pub fn set_sensor(&mut self, what: &str, v: f64) {
        let b = &mut self.soc.i2c.bme280;
        match what {
            "temp" | "temperature" => b.temp_c = v,
            "pressure" => b.pressure_pa = v * 100.0,
            "humidity" => b.humidity = v,
            "cpu-temp" | "soc-temp" => { self.soc.avs.temp_mc = (v * 1000.0) as i32; self.soc.mbox.temp_mc = (v * 1000.0).max(0.0) as u32; }
            _ => {}
        }
    }

    /// PSCI 1.1 as the Pi 4's firmware (Trusted Firmware-A) provides it, called by core `k`.
    fn psci(&mut self, k: usize) -> Option<Stop> {
        const NOT_SUPPORTED: u64 = -1i64 as u64;
        const INVALID_PARAMETERS: u64 = -2i64 as u64;
        const ALREADY_ON: u64 = -4i64 as u64;
        let x = self.cpus[k].x;
        let f = x[0] as u32;
        let target = |m: &Self| { let t = (x[1] & 0xff_00ff_ffff) as usize; (t < m.cpus.len()).then_some(t) };
        let r = match f {
            0x8400_0000 => 0x0001_0001,                 // PSCI_VERSION 1.1
            0x8400_0002 => {                             // CPU_OFF
                self.state[k] = CoreState::Off;
                self.cpus[k].set_irq(false, false);
                return None;
            }
            0x8400_0003 | 0xc400_0003 => match target(self) { // CPU_ON(target, entry, context)
                None => INVALID_PARAMETERS,
                Some(t) if self.state[t] != CoreState::Off => ALREADY_ON,
                Some(t) => { self.cpu_on(k, t, x[2], x[3]); 0 }
            },
            0x8400_0004 | 0xc400_0004 => match target(self) { // AFFINITY_INFO: 0 on, 1 off
                None => INVALID_PARAMETERS,
                Some(t) => (self.state[t] == CoreState::Off) as u64,
            },
            0x8400_0006 => 2,                            // MIGRATE_INFO_TYPE: no migration needed
            0x8400_0008 => return Some(Stop::PowerOff),  // SYSTEM_OFF
            0x8400_0009 => return Some(Stop::Reset),     // SYSTEM_RESET
            0x8400_000a => match x[1] as u32 {           // PSCI_FEATURES
                0x8400_0000 | 0x8400_0002 | 0x8400_0003 | 0xc400_0003 | 0x8400_0004 | 0xc400_0004 | 0x8400_0006 | 0x8400_0008 | 0x8400_0009 | 0x8400_000a => 0,
                _ => NOT_SUPPORTED,
            },
            _ => NOT_SUPPORTED,
        };
        self.cpus[k].x[0] = r;
        None
    }

    /// Start core `t` at `entry` (MMU off, interrupts masked, x0 = `context`) in the caller's EL.
    fn cpu_on(&mut self, caller: usize, t: usize, entry: u64, context: u64) {
        let (el, now) = (self.cpus[caller].el, self.cpus[caller].now_ns());
        let (jit_off, crypto) = (self.cpus[caller].jit_off, self.cpus[caller].crypto);
        let c = &mut self.cpus[t];
        Self::reset_core(c, t, el, entry, context, now);
        c.jit_off = jit_off;
        c.crypto = crypto;
        self.state[t] = CoreState::Run;
        self.round_end = self.round_end.min(now + quantum());
        self.soc.dirty = true;
    }

    /// Core `k` out of reset at `entry` (PSCI CPU_ON): RAM, retired count and JIT are kept.
    pub(crate) fn reset_core(c: &mut Cpu, k: usize, el: u8, entry: u64, context: u64, now: u64) {
        let mut f = Cpu::new();
        f.sys.cntfrq = CNTFRQ;
        f.sys.mpidr = k as u64;
        f.firmware_calls_to_host = true;
        f.ram = c.ram;
        f.ram_len = c.ram_len;
        f.take_code_pages_from(c);
        f.instret = c.instret;
        f.sys.time_base_ns = now;
        f.sys.time_base_instret = c.instret;
        f.el = el;
        f.spsel = true;
        f.daif = 0xf << 6;
        f.pc = entry;
        f.x[0] = context;
        f.sys.cpacr_el1 = 3 << 20;
        f.jit_off = c.jit_off;
        f.watch = c.watch.clone();
        f.crypto = c.crypto;
        f.mt = c.mt;
        f.wall_clock = c.wall_clock;
        let mut old = std::mem::replace(c, f);
        old.hand_jit_to(c);
    }

    /// The optional Cryptographic Extension on every core (QEMU's cortex-a72 has it; a Pi 4 does not).
    pub fn set_crypto(&mut self, on: bool) { for c in self.cpus.iter_mut() { c.crypto = on; } }

    /// Debugging: interpreter only on all cores (needed while breakpoints are set).
    pub fn set_debugging(&mut self, on: bool) { for c in self.cpus.iter_mut() { c.jit_off = on; } }

    /// Debugging: set or clear (`insert` false) a watchpoint on [addr, addr + len) for
    /// accesses of `kind` (1 write, 2 read, 3 either), on every core.
    pub fn watchpoint(&mut self, addr: u64, len: u64, kind: u8, insert: bool) {
        for c in self.cpus.iter_mut() {
            c.watch.retain(|&w| w != (addr, len, kind));
            if insert { c.watch.push((addr, len, kind)); }
        }
        let on = !self.breakpoints.at.is_empty() || !self.cpus[0].watch.is_empty();
        self.set_debugging(on);
    }

    /// Debugging: execute one instruction on core `k` (interpreter); a stop it causes, if any.
    pub fn debug_step(&mut self, k: usize) -> Option<Stop> {
        if self.state[k] == CoreState::Off { return None; }
        self.state[k] = CoreState::Run;
        let jit_off = self.cpus[k].jit_off;
        self.cpus[k].jit_off = true;
        let turn = self.breakpoints.last_turn(self.cur);
        self.breakpoints.begin_step(k, self.cpus[k].pc);
        self.round_end = u64::MAX;
        let (mut total, mut steps, mut storm) = (self.instret(), 1, 0);
        // not behind what another core has seen
        let t = self.cpus[k].now_ns().max(self.now);
        let r = self.slice(k, t, &mut total, u64::MAX, &mut steps, &mut storm);
        self.breakpoints.end_step(k);
        self.breakpoints.keep_turn(turn);
        self.cpus[k].jit_off = jit_off;
        let t = self.cpus[k].now_ns();
        if t > self.now { self.now = t; }
        r
    }

    /// Debugging: read guest memory at virtual address `va` as core `k` sees it (RAM only).
    pub fn debug_read(&mut self, k: usize, va: u64, len: usize) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let a = va.wrapping_add(out.len() as u64);
            let pa = self.cpus[k].debug_translate(&mut self.soc, a)?;
            let n = (len - out.len()).min(0x1000 - (a & 0xfff) as usize);
            out.extend_from_slice(self.soc.ram.get(pa as usize..pa as usize + n)?);
        }
        Some(out)
    }

    /// Debugging: write guest memory at virtual address `va` (RAM only); compiled code is dropped.
    pub fn debug_write(&mut self, k: usize, va: u64, data: &[u8]) -> bool {
        let mut done = 0;
        while done < data.len() {
            let a = va.wrapping_add(done as u64);
            let Some(pa) = self.cpus[k].debug_translate(&mut self.soc, a) else { return false };
            let n = (data.len() - done).min(0x1000 - (a & 0xfff) as usize);
            let Some(dst) = self.soc.ram.get_mut(pa as usize..pa as usize + n) else { return false };
            dst.copy_from_slice(&data[done..done + n]);
            done += n;
        }
        for c in self.cpus.iter_mut() { c.jit_invalidate(u64::MAX); } // the 32-bit core's code too
        true
    }

    /// Advance idle time to `t` (after an `Idle` stop) and re-evaluate interrupts.
    pub fn idle_until(&mut self, t: u64) {
        if t > self.now { self.now = t; }
        let now = self.now;
        // waking happens at the idle stop's own deadline only: the caller may get there in
        // wall-clock steps, and those steps must not show (runs stay repeatable)
        let reached = now >= self.idle_target;
        for k in 0..self.cpus.len() {
            if self.state[k] == CoreState::Off { continue; }
            self.catch_up(k, now);
            // a core waiting for an event wakes when time is skipped (its timer, the event stream)
            if reached && self.state[k] == CoreState::Wfe { self.state[k] = CoreState::Run; }
        }
        self.update_irqs();
        if !reached { return; }
        // the old single-core behaviour: an idle stop ends at a deadline, and `wfi` may wake
        // spuriously: a core whose own timer deadline has passed resumes
        for k in 0..self.cpus.len() {
            if self.state[k] != CoreState::Wfi { continue; }
            let s = &self.cpus[k].sys;
            let due = [(s.vtimer, s.cntvoff), (s.ptimer, 0)].iter().any(|(tm, off)| tm.ctl & 3 == 1 && Self::ns_of_count(tm.cval.wrapping_add(*off)) <= now);
            if due { self.state[k] = CoreState::Run; }
        }
    }
}

const SNAP_MAGIC: &[u8; 8] = b"SBCSNAP1";

impl Machine {
    /// Serialize the whole machine (deflate-compressed; RAM keeps only non-zero pages).
    pub fn save(&self) -> Vec<u8> {
        let mut w = emu_core::snap::W::default();
        w.tag("machine-v10");
        w.u64(self.soc.ram.len() as u64);
        w.u64(self.now); w.u64(self.exceptions); w.u64(self.irqs);
        w.u32(self.cpus.len() as u32);
        for (c, st) in self.cpus.iter().zip(&self.state) {
            w.u8(match st { CoreState::Off => 0, CoreState::Run => 1, CoreState::Wfi => 2, CoreState::Wfe => 3 });
            c.save_state(&mut w);
        }
        self.soc.gic.save_state(&mut w);
        self.soc.uart.save_state(&mut w);
        self.soc.mbox.save_state(&mut w);
        self.soc.sd.save_state(&mut w);
        self.soc.usb.save_state(&mut w);
        self.soc.genet.save_state(&mut w);
        self.soc.wifi.save_state(&mut w);
        self.soc.gpio.save_state(&mut w);
        self.soc.pm.save_state(&mut w);
        self.soc.systimer.save_state(&mut w);
        self.soc.aux.save_state(&mut w);
        self.soc.dma.save_state(&mut w);
        self.soc.devs.save_state(&mut w);
        self.soc.pcie.save_state(&mut w);
        self.soc.rng.save_state(&mut w);
        self.soc.i2s.save_state(&mut w);
        w.bool(self.soc.bt.is_some());
        if let Some(bt) = self.soc.bt.as_ref() { bt.save_state(&mut w); }
        // v9: the display pipeline and the firmware clock rates
        w.bool(self.soc.vc4.is_some());
        if let Some(v) = self.soc.vc4.as_ref() { v.save_state(&mut w); }
        for r in self.soc.mbox.rates { w.u32(r); }
        // v10: the 3D GPU
        w.bool(self.soc.v3d.is_some());
        if let Some(g) = self.soc.v3d.as_ref() { g.save_state(&mut w); }
        // RAM: list of non-zero 4 KiB pages
        let pages: Vec<usize> = (0..self.soc.ram.len() / 4096).filter(|&p| self.soc.ram[p * 4096..(p + 1) * 4096].iter().any(|&b| b != 0)).collect();
        w.u64(pages.len() as u64);
        for p in pages { w.u32(p as u32); w.0.extend_from_slice(&self.soc.ram[p * 4096..(p + 1) * 4096]); }
        let mut out = SNAP_MAGIC.to_vec();
        out.extend_from_slice(&miniz_oxide::deflate::compress_to_vec(&w.0, 1));
        out
    }

    /// Restore a snapshot into a machine that already has the same SD card attached. Snapshots
    /// of the single-core machine (v4) restore into any machine; their extra cores stay off.
    pub fn restore(&mut self, snap: &[u8]) -> Result<(), String> {
        if snap.len() < 8 || &snap[..8] != SNAP_MAGIC { return Err("not an sbc-emu snapshot".into()); }
        let raw = miniz_oxide::inflate::decompress_to_vec(&snap[8..]).map_err(|e| format!("the snapshot is damaged ({:?})", e.status))?;
        self.restore_raw(&raw)
    }

    /// Restore from a snapshot's body after the magic, already inflated: the browser build takes
    /// snapshots recompressed with zstd (`tools/snap-zstd.sh`), a third smaller than deflate.
    pub fn restore_raw(&mut self, raw: &[u8]) -> Result<(), String> {
        let mut r = emu_core::snap::R::new(raw);
        let (version, cores) = self.check_raw(&mut r)?;
        let sd = self.soc.sd.disk.as_ref().map(|d| d.overlay());
        let stick = self.soc.devs.storage.as_ref().map(|s| s.disk.overlay());
        // the JIT's code is stale after a restore; keep one (empty) cache with core 0
        let mut jit = self.cpus[self.cur].jit.take();
        if let Some(j) = jit.as_mut() { j.flush(); }
        // from here on an error leaves the machine in pieces
        self.in_pieces = true;
        let result = self.load_raw(r, version, cores);
        self.cpus[0].jit = jit;
        match result {
            Ok(()) => self.in_pieces = false,
            // the disks outlive the machine: they keep what this session has written
            Err(_) => {
                if let (Some(d), Some(o)) = (self.soc.sd.disk.as_mut(), sd) { d.restore_overlay(o); }
                if let (Some(s), Some(o)) = (self.soc.devs.storage.as_mut(), stick) { s.disk.restore_overlay(o); }
            }
        }
        result
    }

    /// Whether a snapshot is this machine's, as far as its head says: its version and its time,
    /// counters and number of cores.
    fn check_raw(&self, r: &mut emu_core::snap::R) -> Result<(u32, (u64, u64, u64, Option<usize>)), String> {
        let e = |e: emu_core::snap::SnapError| e.0;
        let version = (4..=10).rev().find(|v| {
            r.p = 0;
            r.tag(&format!("machine-v{v}")).is_ok()
        }).ok_or("not a snapshot this version knows")?;
        let ram = r.u64().map_err(e)? as usize;
        if ram != self.soc.ram.len() { return Err(format!("snapshot RAM is {} MiB, machine has {} MiB", ram >> 20, self.soc.ram.len() >> 20)); }
        // an image written through (--sd-persist) since it was opened is not what any snapshot has seen
        if self.soc.sd.disk.as_ref().is_some_and(|d| d.written_through()) {
            return Err("the guest has written to the image since it was opened (--sd-persist): going back would corrupt it".into());
        }
        let (now, exceptions, irqs) = (r.u64().map_err(e)?, r.u64().map_err(e)?, r.u64().map_err(e)?);
        let cores = if version >= 5 { Some(r.u32().map_err(e)? as usize) } else { None };
        if let Some(n) = cores.filter(|&n| n != self.cpus.len()) {
            return Err(format!("snapshot has {n} cores, machine has {} (use --smp {n})", self.cpus.len()));
        }
        Ok((version, (now, exceptions, irqs, cores)))
    }

    fn load_raw(&mut self, mut r: emu_core::snap::R, version: u32, (now, exceptions, irqs, cores): (u64, u64, u64, Option<usize>)) -> Result<(), String> {
        let e = |e: emu_core::snap::SnapError| e.0;
        let [v6, v7, v8, v9, v10] = [6, 7, 8, 9, 10].map(|v| version >= v);
        (self.now, self.exceptions, self.irqs) = (now, exceptions, irqs);
        self.cur = 0;
        self.soc.cur = 0;
        for k in 0..self.cpus.len() {
            let mut c = self.fresh_cpu(k);
            // what is set on the core from outside stays
            let old = &mut self.cpus[k];
            (c.jit_off, c.crypto) = (old.jit_off, old.crypto);
            c.watch = std::mem::take(&mut old.watch);
            // the old core's JIT goes with it: the new one takes its lane of the compiled-pages
            // map (its bits are only too high, and clear on the next IC IVAU of each page), so
            // loads do not use up the lanes
            c.take_code_pages_from(old);
            self.cpus[k] = c;
            self.state[k] = CoreState::Off;
        }
        if let Some(n) = cores {
            for k in 0..n {
                self.state[k] = match r.u8().map_err(e)? { 0 => CoreState::Off, 2 => CoreState::Wfi, 3 => CoreState::Wfe, _ => CoreState::Run };
                self.cpus[k].load_state(&mut r).map_err(e)?;
            }
        } else {
            self.cpus[0].load_state(&mut r).map_err(e)?;
            self.state[0] = CoreState::Run;
        }
        // what the cores read from the counter before the snapshot is not in it
        arm_a64::sysreg::counter_reads_after_restore(&mut self.cpus, now);
        self.soc.gic.load_state(&mut r).map_err(e)?;
        self.soc.uart.load_state(&mut r).map_err(e)?;
        self.soc.mbox.load_state(&mut r).map_err(e)?;
        self.soc.sd.load_state(&mut r).map_err(e)?;
        self.soc.usb.load_state(&mut r, &mut self.soc.devs.kbd, !v8).map_err(e)?;
        self.soc.genet.load_state(&mut r).map_err(e)?;
        self.soc.wifi.load_state(&mut r).map_err(e)?;
        self.soc.gpio.load_state(&mut r).map_err(e)?;
        if v6 {
            self.soc.pm.load_state(&mut r).map_err(e)?;
            self.soc.systimer.load_state(&mut r).map_err(e)?;
            self.soc.aux.load_state(&mut r).map_err(e)?;
        }
        if v7 { self.soc.dma.load_state(&mut r).map_err(e)?; }
        if v8 {
            self.soc.devs.load_state(&mut r).map_err(e)?;
            self.soc.pcie.load_state(&mut r).map_err(e)?;
            self.soc.rng.load_state(&mut r).map_err(e)?;
            self.soc.i2s.load_state(&mut r).map_err(e)?;
            self.soc.mbox.audio_clk = self.soc.i2s.bclk;
            if r.bool().map_err(e)? {
                let bt = self.soc.bt.get_or_insert_with(crate::bluetooth::Bluetooth::new);
                bt.load_state(&mut r).map_err(e)?;
            } else {
                self.soc.bt = None;
            }
            if v9 {
                if r.bool().map_err(e)? {
                    let v = self.soc.vc4.get_or_insert_with(crate::vc4::Vc4::new);
                    v.load_state(&mut r).map_err(e)?;
                } else {
                    self.soc.vc4 = None;
                }
                for x in self.soc.mbox.rates.iter_mut() { *x = r.u32().map_err(e)?; }
            }
            if v10 {
                if r.bool().map_err(e)? {
                    let g = self.soc.v3d.get_or_insert_with(v3d::V3d::new);
                    g.load_state(&mut r).map_err(e)?;
                } else {
                    self.soc.v3d = None;
                }
            }
            self.soc.pace_next = Some(0);
        } else {
            // before PCIe: the keyboard was on the OTG port and the guest never saw the xHCI
            self.soc.pcie = crate::pcie::Pcie::new();
            // and the RNG's control register was not saved: it was enabled by then
            if v7 { self.soc.rng.write(0, 0x00ff_2001); }
        }
        self.soc.ram.fill(0);
        for _ in 0..r.u64().map_err(e)? {
            let p = r.u32().map_err(e)? as usize;
            let b = r.b.get(r.p..r.p + 4096).ok_or("truncated RAM page")?;
            self.soc.ram.get_mut(p * 4096..(p + 1) * 4096).ok_or("a RAM page out of range")?.copy_from_slice(b);
            r.p += 4096;
        }
        for c in self.cpus.iter_mut() { c.ram = self.soc.ram.as_mut_ptr(); c.ram_len = self.soc.ram.len() as u64; }
        self.next_check = 0;
        self.soc.dirty = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two cores' counter slots, then the count of reads behind the other core's
    /// (`arm_a64::sysreg::COUNTER_TEST_LOOP`)
    const SLOTS: u64 = 0x20000;

    /// Two cores running `COUNTER_TEST_LOOP` (with the block JIT if `jit`; None: the host has none).
    fn counter_loop_machine(jit: bool) -> Option<Machine> {
        let mut m = Machine::with_cpus(64 << 20, 2);
        if jit && !m.enable_jit() { return None; }
        m.load(0x10000, &arm_a64::sysreg::COUNTER_TEST_LOOP.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>());
        m.boot_linux(0x10000, SLOTS);
        m.cpu_on(0, 1, 0x10000, SLOTS + 8);
        Some(m)
    }

    fn word(m: &Machine, a: u64) -> u64 { u64::from_le_bytes(m.soc.ram[a as usize..a as usize + 8].try_into().unwrap()) }

    /// The cores take turns on one thread, each on its own clock, every turn from the round's
    /// start: a core must still never read the counter behind a value another core already read
    /// (it is one system counter; Linux's vDSO turns a counter one cycle behind into a time
    /// (mult mod 256) x 2^32 ns ahead, 691 s at 54 MHz).
    #[test]
    fn the_counter_never_runs_backwards_between_cores() {
        // interpreted, and with the block JIT where the host has one
        for jit in [false, true] {
            let Some(mut m) = counter_loop_machine(jit) else { continue };
            for _ in 0..4 { assert!(matches!(m.run(1_000_000), Stop::Budget)); }
            assert!(m.cpus.iter().all(|c| c.instret > 1_900_000), "both cores ran their share");
            // two cores sharing 4 M instructions: 2 ms each, 108 000 ticks of 54 MHz
            let last = word(&m, SLOTS).max(word(&m, SLOTS + 8));
            assert!((107_000..=109_000).contains(&last), "counter {last}");
            assert_eq!(word(&m, SLOTS + 16), 0, "reads of the counter behind another core's (JIT {jit})");
        }
    }

    /// A snapshot taken in the middle of a round: core 0 has finished its turn, up to a turn ahead
    /// of the machine's time, and read the counter there. After the restore core 1 (stepped as a
    /// debugger would after loading it) must not read the counter behind that.
    #[test]
    fn a_restore_does_not_take_the_counter_back() {
        let mut m = counter_loop_machine(false).unwrap();
        assert!(matches!(m.run(1_031_000), Stop::Budget));
        assert!(m.cpus[0].now_ns() > m.now, "core 0 is ahead of the machine's time at the snapshot");
        let snap = m.save();
        let mut n = Machine::with_cpus(64 << 20, 2);
        n.restore(&snap).unwrap();
        // a few passes of core 1's loop: each loads core 0's last read before reading the counter
        for _ in 0..40 { n.debug_step(1); }
        assert!(n.cpus[1].instret >= m.cpus[1].instret + 40, "core 1 stepped");
        assert_eq!(word(&n, SLOTS + 16), word(&m, SLOTS + 16), "reads of the counter behind core 0's after the restore");
    }

    /// A snapshot load rebuilds the cores: each takes the old core's lane of the compiled-pages
    /// map, so loads do not use up the lanes (before, every load of a four-core Pi took four new
    /// ones, and from the fourth load on new cores shared the lane that is never cleared).
    #[test]
    fn snapshot_loads_keep_the_cores_lanes() {
        let Some(mut m) = counter_loop_machine(true) else { return };
        assert!(matches!(m.run(1_000_000), Stop::Budget));
        let claimed = m.cpus[0].code_lanes_claimed();
        assert!(claimed >= 1, "a core compiled");
        let snap = m.save();
        for k in 0..5 {
            m.restore(&snap).unwrap();
            // the JIT starts empty: the cores compile again
            assert!(matches!(m.run(1_000_000), Stop::Budget));
            assert_eq!(m.cpus[0].code_lanes_claimed(), claimed, "lanes claimed after load {k}");
        }
    }
}
