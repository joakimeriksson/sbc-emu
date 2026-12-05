//! Rockchip SPI controller (`rockchip,rk3588-spi`/`rockchip,rk3066-spi`, Linux
//! `spi-rockchip`) as host, without DMA: Linux then moves every word through the FIFOs itself
//! (interrupt-driven PIO). The RK3588 has five; the machine places SPI0, SPI1 and SPI4, the
//! controllers a CM5 carrier wires (SPI2 is the PMIC's on the module).
//!
//! The controller reports the version 2 FIFO (64 frames, `ROCKCHIP_SPI_VER2_TYPE2`). Frames
//! are 4, 8 or 16 bits, most significant bit first unless CTRLR0 asks for LSB first; a 16-bit
//! frame is two bytes on the wire. While the controller is enabled and a chip select is
//! active, a frame written to TXDR shifts through the selected device at once and its answer
//! lands in the RX FIFO. Receive-only (XFM_RO) clocks CTRLR1 + 1 frames out of nothing (MOSI
//! low) as soon as it is enabled; transmit-only drops what comes back. A frame waits in the
//! TX FIFO while the RX FIFO is full, as the real controller stops the clock, so the FIFOs
//! never overflow in the way Linux uses them. Transfers take no virtual time.
//!
//! Interrupts: TX FIFO at or below its threshold, RX FIFO above its threshold (the one Linux
//! uses), and the overflow and underflow errors, each latched until ICR clears it.
//!
//! The chip selects are the machine's to resolve (`set_selected`): the controller's own SER
//! bits, or the GPIOs a device tree's `cs-gpios` names. The device sees its select go active
//! and inactive.

use std::collections::VecDeque;

pub use peripherals::spi::{Loopback, SpiDevice};

pub const SIZE: u64 = 0x1000;
/// The controllers the machine has: (base, GIC interrupt), as `rk3588-base.dtsi` places them.
pub const CONTROLLERS: [(u64, usize); 3] = [(0xfeb0_0000, 32 + 326), (0xfeb1_0000, 32 + 327), (0xfecb_0000, 32 + 330)];
/// Their names in the SoC (spi0, spi1, spi4).
pub const NAMES: [&str; 3] = ["spi0", "spi1", "spi4"];
/// The controller's clock (CLK_SPIn): Linux divides it down to the device's rate.
pub const SPICLK_HZ: u32 = 200_000_000;
pub const FIFO: usize = 64;
pub const CHIP_SELECTS: usize = 2;
pub const VERSION: u32 = 0x0011_0002;

const CTRLR0: u64 = 0x00;
const CTRLR1: u64 = 0x04;
const SSIENR: u64 = 0x08;
const SER: u64 = 0x0c;
const BAUDR: u64 = 0x10;
const TXFTLR: u64 = 0x14;
const RXFTLR: u64 = 0x18;
const TXFLR: u64 = 0x1c;
const RXFLR: u64 = 0x20;
const SR: u64 = 0x24;
const IPR: u64 = 0x28;
const IMR: u64 = 0x2c;
const ISR: u64 = 0x30;
const RISR: u64 = 0x34;
const ICR: u64 = 0x38;
const DMACR: u64 = 0x3c;
const DMATDLR: u64 = 0x40;
const DMARDLR: u64 = 0x44;
const VERSION_REG: u64 = 0x48;
const TXDR: u64 = 0x400;
const RXDR: u64 = 0x800;

// SR
const SR_BUSY: u32 = 1 << 0;
const SR_TF_FULL: u32 = 1 << 1;
const SR_TF_EMPTY: u32 = 1 << 2;
const SR_RF_EMPTY: u32 = 1 << 3;
const SR_RF_FULL: u32 = 1 << 4;
// RISR, ISR, IMR
const INT_TF_EMPTY: u32 = 1 << 0;
const INT_TF_OVERFLOW: u32 = 1 << 1;
const INT_RF_UNDERFLOW: u32 = 1 << 2;
const INT_RF_OVERFLOW: u32 = 1 << 3;
const INT_RF_FULL: u32 = 1 << 4;
// ICR
const ICR_ALL: u32 = 1 << 0;
const ICR_RF_UNDERFLOW: u32 = 1 << 1;
const ICR_RF_OVERFLOW: u32 = 1 << 2;
const ICR_TF_OVERFLOW: u32 = 1 << 3;
// CTRLR0
const CR0_DFS: u32 = 3;
const CR0_FBM_LSB: u32 = 1 << 12;
const CR0_XFM_SHIFT: u32 = 18;
const XFM_TO: u32 = 1;
const XFM_RO: u32 = 2;

/// A device of this machine: one a snapshot can hold, and the device tree describes.
pub trait BusDevice: SpiDevice + emu_core::snap::Snap + Send {
    /// Its node in the device tree.
    fn of_node(&self) -> OfNode;
}

/// How the device tree describes a device on the bus (the chip select is its unit address).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OfNode {
    pub name: &'static str,
    pub compatible: &'static str,
    pub max_hz: u32,
    /// its clock input (a fixed oscillator of this rate), if the binding has one
    pub clock_hz: Option<u32>,
}

/// The loopback is a spidev: Linux's spidev binds a few chips' compatibles (it refuses a bare
/// "spidev"), and this is the one boards use for a raw device.
impl BusDevice for Loopback {
    fn of_node(&self) -> OfNode {
        OfNode { name: "spidev", compatible: "rohm,dh2228fv", max_hz: 10_000_000, clock_hz: None }
    }
}

/// One controller and the devices on its chip selects.
pub struct Spi {
    ctrlr0: u32,
    ctrlr1: u32,
    enabled: bool,
    ser: u32,
    baudr: u32,
    txftlr: u32,
    rxftlr: u32,
    ipr: u32,
    imr: u32,
    dmacr: u32,
    dmatdlr: u32,
    dmardlr: u32,
    tx: VecDeque<u16>,
    rx: VecDeque<u16>,
    /// the latched error interrupts (overflows, underflow)
    errors: u32,
    /// receive-only frames still to clock
    ro_left: u32,
    /// the active chip selects, as the devices last saw them (bit n: chip select n)
    selected: u8,
    pub devices: [Option<Box<dyn BusDevice>>; CHIP_SELECTS],
    /// virtual time (ns), set by the machine before each access, given to the devices (not in
    /// a snapshot: the next access sets it again)
    pub now_ns: u64,
}

impl Default for Spi {
    fn default() -> Self {
        Self {
            ctrlr0: 0, ctrlr1: 0, enabled: false, ser: 0, baudr: 0, txftlr: 0, rxftlr: 0, ipr: 0, imr: 0,
            dmacr: 0, dmatdlr: 0, dmardlr: 0, tx: VecDeque::new(), rx: VecDeque::new(), errors: 0, ro_left: 0,
            selected: 0, devices: [None, None], now_ns: 0,
        }
    }
}

impl Spi {
    pub fn read(&mut self, off: u64) -> u32 {
        match off {
            CTRLR0 => self.ctrlr0,
            CTRLR1 => self.ctrlr1,
            SSIENR => self.enabled as u32,
            SER => self.ser,
            BAUDR => self.baudr,
            TXFTLR => self.txftlr,
            RXFTLR => self.rxftlr,
            TXFLR => self.tx.len() as u32,
            RXFLR => self.rx.len() as u32,
            SR => self.status(),
            IPR => self.ipr,
            IMR => self.imr,
            ISR => self.raw() & self.imr,
            RISR => self.raw(),
            DMACR => self.dmacr,
            DMATDLR => self.dmatdlr,
            DMARDLR => self.dmardlr,
            VERSION_REG => VERSION,
            RXDR..=0xbff => {
                let v = match self.rx.pop_front() {
                    Some(v) => v as u32,
                    None => { self.errors |= INT_RF_UNDERFLOW; 0 }
                };
                self.pump();
                v
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u64, v: u32) {
        match off {
            CTRLR0 => self.ctrlr0 = v,
            CTRLR1 => self.ctrlr1 = v & 0xffff,
            SSIENR => {
                let on = v & 1 != 0;
                if !on {
                    // disabling stops the transfer and empties both FIFOs
                    self.tx.clear();
                    self.rx.clear();
                    self.ro_left = 0;
                } else if !self.enabled && (self.ctrlr0 >> CR0_XFM_SHIFT) & 3 == XFM_RO {
                    self.ro_left = self.ctrlr1 + 1;
                }
                self.enabled = on;
            }
            SER => self.ser = v & 3,
            BAUDR => self.baudr = v & 0xffff,
            TXFTLR => self.txftlr = v & 0x3f,
            RXFTLR => self.rxftlr = v & 0x3f,
            IPR => self.ipr = v,
            IMR => self.imr = v,
            ICR => {
                if v & ICR_ALL != 0 { self.errors = 0 }
                if v & ICR_RF_UNDERFLOW != 0 { self.errors &= !INT_RF_UNDERFLOW }
                if v & ICR_RF_OVERFLOW != 0 { self.errors &= !INT_RF_OVERFLOW }
                if v & ICR_TF_OVERFLOW != 0 { self.errors &= !INT_TF_OVERFLOW }
            }
            DMACR => self.dmacr = v & 3,
            DMATDLR => self.dmatdlr = v,
            DMARDLR => self.dmardlr = v,
            TXDR..=0x7ff if self.enabled => {
                if self.tx.len() < FIFO { self.tx.push_back(v as u16) } else { self.errors |= INT_TF_OVERFLOW }
            }
            _ => {}
        }
        self.pump();
    }

    /// The controller's own chip-select bits (SER): what the machine resolves the selects from
    /// when the device tree gives no `cs-gpios`.
    pub fn ser(&self) -> u32 {
        self.ser
    }

    /// The chip selects now active (bit n: chip select n). A device whose select changes sees it.
    pub fn set_selected(&mut self, active: u8) {
        let changed = (active ^ self.selected) & ((1 << CHIP_SELECTS) - 1);
        self.selected = active;
        for (n, device) in self.devices.iter_mut().enumerate() {
            if changed & (1 << n) != 0 {
                if let Some(d) = device { d.select(active & (1 << n) != 0) }
            }
        }
        self.pump();
    }

    /// The interrupt line: a pending interrupt it does not mask.
    pub fn irq(&self) -> bool {
        self.raw() & self.imr != 0
    }

    fn status(&self) -> u32 {
        let mut s = 0;
        if self.enabled && (!self.tx.is_empty() || self.ro_left > 0) { s |= SR_BUSY }
        if self.tx.len() == FIFO { s |= SR_TF_FULL }
        if self.tx.is_empty() { s |= SR_TF_EMPTY }
        if self.rx.is_empty() { s |= SR_RF_EMPTY }
        if self.rx.len() == FIFO { s |= SR_RF_FULL }
        s
    }

    fn raw(&self) -> u32 {
        let mut r = self.errors;
        if self.tx.len() as u32 <= self.txftlr { r |= INT_TF_EMPTY }
        if self.rx.len() as u32 > self.rxftlr { r |= INT_RF_FULL }
        r
    }

    /// Shift what can be shifted: frames from the TX FIFO (or receive-only frames) through the
    /// selected device while the RX FIFO has room.
    fn pump(&mut self) {
        if !self.enabled || self.selected == 0 { return }
        let xfm = (self.ctrlr0 >> CR0_XFM_SHIFT) & 3;
        loop {
            let out = if xfm == XFM_RO {
                if self.ro_left == 0 { break }
                0
            } else {
                match self.tx.front() { Some(&f) => f, None => break }
            };
            if xfm != XFM_TO && self.rx.len() == FIFO { break }
            let answer = self.shift(out);
            if xfm == XFM_RO { self.ro_left -= 1 } else { self.tx.pop_front(); }
            if xfm != XFM_TO { self.rx.push_back(answer) }
        }
    }

    /// One frame through the selected device (the lowest active chip select; none answers 0).
    fn shift(&mut self, frame: u16) -> u16 {
        let lsb = self.ctrlr0 & CR0_FBM_LSB != 0;
        let n = self.selected.trailing_zeros() as usize;
        let now = self.now_ns;
        if let Some(Some(d)) = self.devices.get_mut(n) { d.clock(now) }
        let mut byte = |b: u8| -> u8 {
            let out = if lsb { b.reverse_bits() } else { b };
            let back = self.devices.get_mut(n).and_then(|d| d.as_mut()).map_or(0, |d| d.transfer(out));
            if lsb { back.reverse_bits() } else { back }
        };
        match self.ctrlr0 & CR0_DFS {
            0 => (byte((frame as u8 & 0xf) << 4) >> 4) as u16,
            1 => byte(frame as u8) as u16,
            _ if lsb => {
                let lo = byte(frame as u8) as u16;
                lo | (byte((frame >> 8) as u8) as u16) << 8
            }
            _ => {
                let hi = byte((frame >> 8) as u8) as u16;
                hi << 8 | byte(frame as u8) as u16
            }
        }
    }
}

impl emu_core::snap::Snap for Spi {
    fn save(&self, w: &mut emu_core::snap::W) {
        let Self { ctrlr0, ctrlr1, enabled, ser, baudr, txftlr, rxftlr, ipr, imr, dmacr, dmatdlr, dmardlr, tx, rx, errors, ro_left, selected, devices, now_ns: _ } = self;
        for v in [ctrlr0, ctrlr1, ser, baudr, txftlr, rxftlr, ipr, imr, dmacr, dmatdlr, dmardlr, errors, ro_left] { v.save(w) }
        enabled.save(w);
        tx.save(w);
        rx.save(w);
        selected.save(w);
        for d in devices {
            d.is_some().save(w);
            if let Some(d) = d { d.save(w) }
        }
    }
    fn load(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        let Self { ctrlr0, ctrlr1, enabled, ser, baudr, txftlr, rxftlr, ipr, imr, dmacr, dmatdlr, dmardlr, tx, rx, errors, ro_left, selected, devices, now_ns: _ } = self;
        for v in [ctrlr0, ctrlr1, ser, baudr, txftlr, rxftlr, ipr, imr, dmacr, dmatdlr, dmardlr, errors, ro_left] { v.load(r)? }
        enabled.load(r)?;
        tx.load(r)?;
        rx.load(r)?;
        selected.load(r)?;
        if tx.len() > FIFO || rx.len() > FIFO {
            return Err(emu_core::snap::SnapError("SPI FIFO deeper than the controller's".into()));
        }
        for d in devices {
            let mut present = false;
            present.load(r)?;
            match d {
                Some(d) if present => d.load(r)?,
                None if !present => {}
                _ => return Err(emu_core::snap::SnapError("other SPI devices in the snapshot".into())),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records what it sees (in a log the test keeps) and answers each byte with its complement.
    #[derive(Default)]
    struct Probe(std::sync::Arc<std::sync::Mutex<(Vec<u8>, Vec<bool>)>>);
    impl SpiDevice for Probe {
        fn select(&mut self, active: bool) { self.0.lock().unwrap().1.push(active) }
        fn transfer(&mut self, mosi: u8) -> u8 { self.0.lock().unwrap().0.push(mosi); !mosi }
    }
    impl emu_core::snap::Snap for Probe {
        fn save(&self, _: &mut emu_core::snap::W) {}
        fn load(&mut self, _: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> { Ok(()) }
    }
    impl BusDevice for Probe {
        fn of_node(&self) -> OfNode { OfNode { name: "probe", compatible: "test,probe", max_hz: 1, clock_hz: None } }
    }

    /// What `rockchip_spi_config` + `rockchip_spi_prepare_irq` write for an 8-bit transfer of
    /// `len` bytes with both buffers (XFM_TR), the FIFO being 64.
    fn start(s: &mut Spi, len: u32, cs: u32) {
        s.write(CTRLR0, 1 << 13 | 1 << 10 | 1 << 11 | 1);
        s.write(CTRLR1, len - 1);
        s.write(RXFTLR, if len < 64 { len - 1 } else { 31 });
        s.write(BAUDR, 20);
        s.write(SER, 1 << cs);
        s.set_selected(1 << cs);
        s.write(ICR, u32::MAX);
        s.write(SSIENR, 1);
    }

    #[test]
    fn reports_the_64_frame_fifo() {
        assert_eq!(Spi::default().read(VERSION_REG), 0x0011_0002);
    }

    #[test]
    fn a_short_transfer_completes_in_the_rx_fifo_and_interrupts() {
        let mut s = Spi::default();
        s.devices[1] = Some(Box::new(Loopback));
        start(&mut s, 4, 1);
        for b in [0xde, 0xad, 0xbe, 0xef] { s.write(TXDR, b) }
        s.write(IMR, INT_RF_FULL);
        assert!(s.irq());
        assert_eq!(s.read(RXFLR), 4);
        assert_eq!(s.read(SR) & SR_BUSY, 0);
        let got: Vec<u32> = (0..4).map(|_| s.read(RXDR)).collect();
        assert_eq!(got, [0xde, 0xad, 0xbe, 0xef]);
        assert!(!s.irq());
        assert_eq!(s.read(RISR) & INT_RF_UNDERFLOW, 0);
    }

    #[test]
    fn frames_wait_while_the_rx_fifo_is_full() {
        let mut s = Spi::default();
        s.devices[0] = Some(Box::new(Loopback));
        start(&mut s, 200, 0);
        for b in 0..64 { s.write(TXDR, b) }
        // the ISR refills the TX FIFO before it drains the RX FIFO
        assert_eq!(s.read(RXFLR), 64);
        for b in 64..80 { s.write(TXDR, b) }
        assert_eq!(s.read(TXFLR), 16, "no room to receive: no clock");
        assert_eq!(s.read(RISR) & (INT_RF_OVERFLOW | INT_TF_OVERFLOW), 0);
        assert_eq!(s.read(RXDR), 0);
        assert_eq!(s.read(TXFLR), 15, "one read, one frame through");
        let all: Vec<u32> = (0..79).map(|_| s.read(RXDR)).collect();
        assert_eq!(all, (1..80).collect::<Vec<u32>>());
    }

    #[test]
    fn nothing_moves_without_a_chip_select_or_while_disabled() {
        let mut s = Spi::default();
        s.write(TXDR, 1);
        assert_eq!(s.read(TXFLR), 0, "disabled: the FIFO takes no frames");
        start(&mut s, 2, 0);
        s.set_selected(0);
        s.write(TXDR, 7);
        assert_eq!(s.read(TXFLR), 1);
        s.set_selected(1);
        assert_eq!(s.read(TXFLR), 0);
        assert_eq!(s.read(RXDR), 0, "no device: MISO reads 0");
        s.write(SSIENR, 0);
        assert_eq!((s.read(TXFLR), s.read(RXFLR)), (0, 0));
    }

    #[test]
    fn devices_see_their_select_and_16_bit_frames_go_msb_first() {
        let mut s = Spi::default();
        let log = Probe::default();
        let seen = log.0.clone();
        s.devices[0] = Some(Box::new(log));
        start(&mut s, 2, 0);
        s.write(SSIENR, 0);
        s.write(CTRLR0, 2);
        s.write(SSIENR, 1);
        s.write(TXDR, 0x1234);
        assert_eq!(s.read(RXDR), 0xedcb);
        s.set_selected(0);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.0, [0x12, 0x34]);
        assert_eq!(seen.1, [true, false]);
    }

    #[test]
    fn receive_only_clocks_ctrlr1_plus_one_frames_on_enable() {
        let mut s = Spi::default();
        s.devices[0] = Some(Box::new(Probe::default()));
        s.write(CTRLR0, XFM_RO << CR0_XFM_SHIFT | 1);
        s.write(CTRLR1, 2);
        s.set_selected(1);
        s.write(SSIENR, 1);
        assert_eq!(s.read(RXFLR), 3);
        assert_eq!(s.read(RXDR), 0xff, "MOSI low, the probe answers its complement");
        assert_eq!(s.read(SR) & SR_BUSY, 0);
    }

    #[test]
    fn errors_latch_until_cleared() {
        let mut s = Spi::default();
        start(&mut s, 1, 0);
        s.read(RXDR);
        assert_eq!(s.read(RISR) & INT_RF_UNDERFLOW, INT_RF_UNDERFLOW);
        s.write(ICR, ICR_RF_UNDERFLOW);
        assert_eq!(s.read(RISR) & INT_RF_UNDERFLOW, 0);
    }

    #[test]
    fn snapshot_round_trip() {
        use emu_core::snap::{Snap, R, W};
        let mut s = Spi::default();
        s.devices[1] = Some(Box::new(Loopback));
        start(&mut s, 3, 1);
        s.write(TXDR, 5);
        let mut w = W(Vec::new());
        s.save(&mut w);
        let mut t = Spi::default();
        t.devices[1] = Some(Box::new(Loopback));
        t.load(&mut R::new(&w.0)).unwrap();
        assert_eq!((t.read(RXFLR), t.read(RXDR), t.read(SER)), (1, 5, 2));
        let mut none = Spi::default();
        assert!(none.load(&mut R::new(&w.0)).is_err(), "a device the machine lacks");
    }
}
