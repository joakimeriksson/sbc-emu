//! Small BCM2712 blocks the Pi 5's stock device tree needs for the SD card, the Wi-Fi and the
//! console that the BCM2711 does not have: the Broadcom STB GPIO controller
//! (`brcm,brcmstb-gpio`) and the level-triggered L2 interrupt controller in front of the main
//! bank (`brcm,bcm7271-l2-intc`), the pin controllers' registers (`brcm,bcm2712c0-pinctrl`,
//! `-aon-pinctrl`), plain register blocks the SD hosts' driver writes (`SDIO_CFG`, the
//! command-queue engine) and the AVS temperature monitor with the BCM2712's coefficients.

/// Broadcom STB GPIO (`drivers/gpio/gpio-brcmstb.c`): banks of 32 lines, eight registers
/// each at a 0x20 stride (`GIO_BANK_SIZE`): ODEN 0x00, DATA 0x04, IODIR 0x08 (1 = input),
/// EC 0x0c, EI 0x10, MASK 0x14, LEVEL 0x18, STAT 0x1c. The driver hands DATA and IODIR to
/// `gpio-mmio` (`bgpio_init`, `BGPIOF_REG_DIRECT` for `brcm,gpio-direct`): DATA reads the
/// output latch of output lines and the pin level of input lines. The bank's interrupt output
/// (`irq`: STAT under MASK) goes to the main bank's L2 controller; nothing on the board drives
/// an input line's edge yet, so STAT stays clear (the always-on bank, `gio_aon`, has no
/// interrupt in the device tree).
pub struct BrcmstbGpio {
    /// per bank: [ODEN, DATA (output latch), IODIR, EC, EI, MASK, LEVEL, STAT]
    regs: Vec<[u32; 8]>,
    /// what drives each input line from outside (the board's wiring)
    pub input: Vec<u32>,
}

impl BrcmstbGpio {
    /// `banks` banks; every line an input after reset (IODIR all ones), pulled high.
    pub fn new(banks: usize) -> Self {
        BrcmstbGpio { regs: vec![[0, 0, u32::MAX, 0, 0, 0, 0, 0]; banks], input: vec![u32::MAX; banks] }
    }

    /// Line `n`'s level as the board sees it: the latch when the line is an output.
    pub fn level(&self, n: usize) -> bool {
        let (b, bit) = (n / 32, 1u32 << (n % 32));
        let Some(r) = self.regs.get(b) else { return false };
        if r[2] & bit != 0 { self.input[b] & bit != 0 } else { r[1] & bit != 0 }
    }

    /// Drive input line `n` (the board: a card-detect switch, a pull-up).
    pub fn set_input(&mut self, n: usize, high: bool) {
        if let Some(w) = self.input.get_mut(n / 32) { if high { *w |= 1 << (n % 32) } else { *w &= !(1 << (n % 32)) } }
    }

    /// The bank's interrupt output: a line's STAT bit with its MASK bit set (1 = enabled).
    pub fn irq(&self) -> bool { self.regs.iter().any(|r| r[7] & r[5] != 0) }

    pub fn read(&self, off: u64) -> u32 {
        let (b, r) = ((off / 0x20) as usize, ((off % 0x20) / 4) as usize);
        let Some(bank) = self.regs.get(b) else { return 0 };
        match r {
            // inputs read the pin, outputs their latch
            1 => (bank[1] & !bank[2]) | (self.input[b] & bank[2]),
            _ => bank[r],
        }
    }

    pub fn write(&mut self, off: u64, v: u32) {
        let (b, r) = ((off / 0x20) as usize, ((off % 0x20) / 4) as usize);
        let Some(bank) = self.regs.get_mut(b) else { return };
        match r {
            // STAT: write 1 to clear
            7 => bank[7] &= !v,
            _ => bank[r] = v,
        }
    }

    pub fn save_state(&self, w: &mut emu_core::snap::W) {
        w.tag("brcmstb-gpio-v1");
        w.u32(self.regs.len() as u32);
        for (bank, input) in self.regs.iter().zip(&self.input) {
            for r in bank { w.u32(*r); }
            w.u32(*input);
        }
    }

    pub fn load_state(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        r.tag("brcmstb-gpio-v1")?;
        if r.u32()? as usize != self.regs.len() { return Err(emu_core::snap::SnapError("GPIO bank count differs".into())); }
        for (bank, input) in self.regs.iter_mut().zip(self.input.iter_mut()) {
            for x in bank.iter_mut() { *x = r.u32()?; }
            *input = r.u32()?;
        }
        Ok(())
    }
}

/// The BCM7271-style level L2 interrupt controller (`brcm,bcm7271-l2-intc`,
/// `drivers/irqchip/irq-brcmstb-l2.c`'s `l2_lvl_intc_init`): CPU_STATUS 0x0 (the inputs' levels,
/// read only), CPU_MASK_STATUS 0x4 (1 = masked), CPU_MASK_SET 0x8 and CPU_MASK_CLEAR 0xc (write
/// 1 to mask, to unmask). The output is any unmasked input that is high. On the Pi 5 it is
/// `main_irq`, in front of the main GPIO bank (input 0) and on GIC SPI 0xf4.
pub struct L2Intc {
    /// the inputs' levels (the board's wiring sets them)
    pub status: u32,
    pub mask: u32,
}

impl Default for L2Intc {
    /// every input masked after reset
    fn default() -> Self { L2Intc { status: 0, mask: u32::MAX } }
}

impl L2Intc {
    pub fn read(&self, off: u64) -> u32 {
        match off {
            0x0 => self.status,
            0x4 => self.mask,
            _ => 0,
        }
    }
    pub fn write(&mut self, off: u64, v: u32) {
        match off {
            0x8 => self.mask |= v,
            0xc => self.mask &= !v,
            _ => {}
        }
    }
    /// Input `n` at `high`.
    pub fn set_input(&mut self, n: u32, high: bool) {
        if high { self.status |= 1 << n } else { self.status &= !(1 << n) }
    }
    pub fn irq(&self) -> bool { self.status & !self.mask != 0 }
    pub fn save_state(&self, w: &mut emu_core::snap::W) {
        w.tag("brcmstb-l2-v1");
        w.u32(self.status);
        w.u32(self.mask);
    }
    pub fn load_state(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        r.tag("brcmstb-l2-v1")?;
        self.status = r.u32()?;
        self.mask = r.u32()?;
        Ok(())
    }
}

/// A block of plain read/write registers (`n` bytes). The BCM2712's pin controllers
/// (`drivers/pinctrl/bcm/pinctrl-bcm2712.c`: mux and pad registers only, read-modify-written),
/// the SD host's `cfg` registers (`drivers/mmc/host/sdhci-brcmstb.c`: SDIO_CFG_CTRL 0x0,
/// SD_PIN_SEL 0x44, CQ_CAPABILITY 0x4c, MAX_50MHZ_MODE 0x1ac, written at probe and on clock
/// changes, nothing the controller acts on here) and its command-queue engine's registers at
/// host + 0x200 (CQHCI: `cqhci_init` reads its version; it is only enabled for cards with
/// command queueing, which the emulated card does not offer).
pub struct Regs {
    regs: Vec<u32>,
}

impl Regs {
    pub fn new(bytes: usize) -> Self { Regs { regs: vec![0; bytes.div_ceil(4)] } }
    pub fn read(&self, off: u64) -> u32 { self.regs.get((off / 4) as usize).copied().unwrap_or(0) }
    pub fn write(&mut self, off: u64, v: u32, size: u32) {
        let Some(r) = self.regs.get_mut((off / 4) as usize) else { return };
        let shift = (off as u32 & 3) * 8;
        let mask = if size >= 4 { u32::MAX } else { ((1u32 << (8 * size)) - 1) << shift };
        *r = (*r & !mask) | ((v << shift) & mask);
    }
    pub fn save_state(&self, w: &mut emu_core::snap::W) {
        w.u32(self.regs.len() as u32);
        for r in &self.regs { w.u32(*r); }
    }
    pub fn load_state(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        if r.u32()? as usize != self.regs.len() { return Err(emu_core::snap::SnapError("register block size differs".into())); }
        for x in self.regs.iter_mut() { *x = r.u32()?; }
        Ok(())
    }
}

/// The AVS monitor's temperature register as `brcm,bcm2711-thermal` reads it on the BCM2712
/// (AVS_RO_TEMP_STATUS at 0x200: the code in bits 9:0, valid bits 10 and 16). The driver turns
/// the code into millidegrees with the thermal zone's coefficients, which the Pi 5's device
/// tree gives as slope -550, offset 450000 (the Pi 4's are -487, 410040).
pub struct Thermal {
    pub temp_mc: i32,
}

impl Thermal {
    pub const SLOPE: i64 = -550;
    pub const OFFSET: i64 = 450_000;
    pub fn read(&self, off: u64) -> u32 {
        match off {
            0x200 => {
                let code = ((Self::OFFSET - self.temp_mc as i64) / -Self::SLOPE).clamp(0, 0x3ff) as u32;
                code | (1 << 10) | (1 << 16)
            }
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// gpio-mmio's view through DATA and IODIR: an output reads back its latch, an input the
    /// pin; the always-on bank's card-detect line (5, active low) as the SD driver sees it.
    #[test]
    fn brcmstb_gpio_data_and_direction() {
        let mut g = BrcmstbGpio::new(2);
        g.set_input(5, false); // SD_CDET_N: a card is in
        assert_eq!(g.read(0x08), u32::MAX, "inputs after reset");
        assert_eq!(g.read(0x04) & (1 << 5), 0, "card detect low");
        assert!(g.read(0x04) & (1 << 6) != 0, "other inputs pulled high");
        // SD_PWR_ON (4) as an output, driven high; SD_IOVDD_SEL (3) low
        g.write(0x08, u32::MAX & !(1 << 4) & !(1 << 3));
        g.write(0x04, 1 << 4);
        assert!(g.level(4) && !g.level(3));
        assert_eq!(g.read(0x04) & 0x38, 1 << 4);
        // the second bank's registers are 0x20 further on
        g.write(0x28, 0);
        g.write(0x24, 0x3);
        assert_eq!(g.read(0x24), 0x3);
        assert!(g.level(32) && g.level(33) && !g.level(34));
        // STAT is write-one-to-clear, the rest plain
        g.write(0x14, 0xff);
        assert_eq!(g.read(0x14), 0xff);
        let mut w = emu_core::snap::W::default();
        g.save_state(&mut w);
        let mut h = BrcmstbGpio::new(2);
        h.load_state(&mut emu_core::snap::R::new(&w.0)).unwrap();
        assert_eq!((h.read(0x04), h.read(0x24), h.level(4)), (g.read(0x04), g.read(0x24), true));
    }

    #[test]
    fn register_block_byte_writes() {
        let mut r = Regs::new(0x30);
        r.write(0x04, 0x1234_5678, 4);
        r.write(0x05, 0xab, 1);
        assert_eq!(r.read(0x04), 0x1234_ab78);
        r.write(0x100, 1, 4); // past the block: ignored
        assert_eq!(r.read(0x100), 0);
    }

    /// The thermal zone's coefficients turn the code back into the temperature.
    #[test]
    fn thermal_code_with_the_pi5_coefficients() {
        let t = Thermal { temp_mc: 45_000 };
        let v = t.read(0x200);
        assert_eq!(v & ((1 << 16) | (1 << 10)), (1 << 16) | (1 << 10));
        let mc = Thermal::SLOPE * (v & 0x3ff) as i64 + Thermal::OFFSET;
        assert!((44_500..=45_600).contains(&mc), "{mc}");
    }

    /// The L2 controller as `irq-brcmstb-l2` drives it: everything masked at probe (MASK_SET
    /// all ones), the GPIO bank's input unmasked by MASK_CLEAR; CPU_STATUS shows the level
    /// whether masked or not, the output only when unmasked.
    #[test]
    fn l2_intc_masks_and_levels() {
        let mut l2 = L2Intc::default();
        l2.write(0x8, u32::MAX);
        l2.set_input(0, true);
        assert_eq!(l2.read(0x0), 1);
        assert!(!l2.irq(), "masked");
        l2.write(0xc, 1);
        assert_eq!(l2.read(0x4), !1);
        assert!(l2.irq());
        l2.set_input(0, false);
        assert!(!l2.irq(), "a level: gone when the input drops");
        l2.write(0x0, 1);
        assert_eq!(l2.read(0x0), 0, "CPU_STATUS is read only");
    }

    /// The bank's output: a STAT bit counts only with its MASK bit set.
    #[test]
    fn brcmstb_gpio_interrupt_output() {
        let mut g = BrcmstbGpio::new(2);
        assert!(!g.irq());
        g.regs[1][7] = 1 << 2;
        assert!(!g.irq(), "not enabled");
        g.write(0x20 + 0x14, 1 << 2);
        assert!(g.irq());
        g.write(0x20 + 0x1c, 1 << 2);
        assert!(!g.irq(), "STAT cleared by writing 1");
    }
}
