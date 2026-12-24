//! The RK3588's GPIO banks (`rockchip,gpio-bank`, Linux `gpio-rockchip`, version 2 registers):
//! five banks of 32 pins, GPIO0 in the PMU domain and GPIO1..4 on the bus. Each 32-bit
//! setting is a pair of registers, the low 16 pins at the offset and the high 16 at offset + 4,
//! and a write changes only the pins whose bit is set in its upper half (Rockchip's write mask).
//! The status registers (interrupt status, raw status, pin levels) are plain 32-bit reads.
//!
//! A pin reads what it drives when it is an output, else what is outside drives on it (the
//! `gpio` script command, a device's output); nothing outside reads high, as the pull-ups on a
//! carrier's interrupt lines make it. Interrupts: per pin enable, mask, edge or level, polarity,
//! and both edges (the v2 bank has it in hardware: a pin with its BOTHEDGE bit set interrupts on
//! either edge whatever its type and polarity say — `gpio-rockchip` sets that bit alone, leaving
//! the type at level). Edges latch until end-of-interrupt; levels follow the pin. The bank's line into the GIC is high while any unmasked pin is pending.
//! Debounce settings are kept as written (the pins never bounce).

pub const SIZE: u64 = 0x100;
/// The banks: (base, GIC interrupt), as `rk3588-base.dtsi` places them.
pub const BANKS: [(u64, usize); 5] = [
    (0xfd8a_0000, 32 + 277),
    (0xfec2_0000, 32 + 278),
    (0xfec3_0000, 32 + 279),
    (0xfec4_0000, 32 + 280),
    (0xfec5_0000, 32 + 281),
];

// The paired registers, in `regs` order (offset / 8).
const DR: usize = 0;
const DDR: usize = 1;
const INT_EN: usize = 2;
const INT_MASK: usize = 3;
const INT_TYPE: usize = 4;
const INT_POLARITY: usize = 5;
const INT_BOTHEDGE: usize = 6;
// 7 DEBOUNCE, 8 DBCLK_DIV_EN: kept as written
const PAIRED: usize = 9;
const DBCLK_DIV_CON: u64 = 0x48;
const INT_STATUS: u64 = 0x50;
const INT_RAWSTATUS: u64 = 0x58;
const PORT_EOI: u64 = 0x60;
const EXT_PORT: u64 = 0x70;
const VERSION_ID: u64 = 0x78;
/// A version 2 ID (`GPIO_TYPE_V2_1`); Linux treats the three v2 IDs alike.
pub const VERSION: u32 = 0x0101_157c;

/// A pin by its Rockchip name, `GPIO4_A2` (bank 4, group A..D of eight, pin 2): (bank, pin).
pub fn parse_pin(name: &str) -> Option<(usize, u32)> {
    let rest = name.strip_prefix("GPIO").or_else(|| name.strip_prefix("gpio"))?;
    let (bank, pin) = rest.split_once('_')?;
    let bank: usize = bank.parse().ok().filter(|b| *b < BANKS.len())?;
    let mut chars = pin.chars();
    let group = chars.next()?.to_ascii_uppercase();
    let n: u32 = chars.as_str().parse().ok().filter(|n| *n < 8)?;
    Some((bank, ('A'..='D').position(|g| g == group)? as u32 * 8 + n))
}

/// One bank of 32 pins.
pub struct GpioBank {
    regs: [u32; PAIRED],
    dbclk_div_con: u32,
    /// edge interrupts seen and not yet ended (PORT_EOI)
    edges: u32,
    /// what outside drives on each pin (an input reads it)
    external: u32,
    /// the pin levels when edges were last looked for
    last: u32,
}

impl Default for GpioBank {
    fn default() -> Self {
        Self { regs: [0; PAIRED], dbclk_div_con: 0, edges: 0, external: u32::MAX, last: u32::MAX }
    }
}

impl GpioBank {
    pub fn read(&self, off: u64) -> u32 {
        match off {
            0..=0x44 => (self.regs[(off / 8) as usize] >> if off & 4 != 0 { 16 } else { 0 }) & 0xffff,
            DBCLK_DIV_CON => self.dbclk_div_con,
            INT_STATUS => self.raw() & !self.regs[INT_MASK],
            INT_RAWSTATUS => self.raw(),
            EXT_PORT => self.levels(),
            VERSION_ID => VERSION,
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u64, v: u32) {
        let shift = if off & 4 != 0 { 16 } else { 0 };
        let (mask, bits) = ((v >> 16) << shift, (v & 0xffff) << shift);
        match off {
            0..=0x44 => {
                let r = &mut self.regs[(off / 8) as usize];
                *r = (*r & !mask) | (bits & mask);
            }
            DBCLK_DIV_CON => self.dbclk_div_con = v,
            PORT_EOI | 0x64 => self.edges &= !(bits & mask),
            _ => {}
        }
        // a pin that stops being an interrupt forgets its edge
        self.edges &= self.regs[INT_EN] & self.edge_pins();
        self.update();
    }

    /// The pin levels: outputs what they drive, inputs what outside drives.
    pub fn levels(&self) -> u32 {
        let ddr = self.regs[DDR];
        (self.regs[DR] & ddr) | (self.external & !ddr)
    }

    /// Drive pin `pin` from outside: `Some(level)`, or `None` to let it float (it reads high).
    pub fn set_input(&mut self, pin: u32, level: Option<bool>) {
        let bit = 1 << (pin & 31);
        if level.unwrap_or(true) { self.external |= bit } else { self.external &= !bit }
        self.update();
    }

    /// The bank's interrupt line: an unmasked pin is pending.
    pub fn irq(&self) -> bool {
        self.raw() & !self.regs[INT_MASK] != 0
    }

    /// The pins that interrupt on edges: edge type, or both edges.
    fn edge_pins(&self) -> u32 {
        self.regs[INT_TYPE] | self.regs[INT_BOTHEDGE]
    }

    /// Latch the edges since the last look.
    fn update(&mut self) {
        let now = self.levels();
        let (rose, fell) = (now & !self.last, !now & self.last);
        let (pol, both) = (self.regs[INT_POLARITY], self.regs[INT_BOTHEDGE]);
        let one = self.regs[INT_TYPE] & !both;
        self.edges |= self.regs[INT_EN] & ((both & (rose | fell)) | (one & ((rose & pol) | (fell & !pol))));
        self.last = now;
    }

    /// Pending interrupts before the mask: latched edges, and level pins at their active level.
    fn raw(&self) -> u32 {
        let level = self.regs[INT_EN] & !self.edge_pins() & !(self.levels() ^ self.regs[INT_POLARITY]);
        self.edges | level
    }
}

emu_core::snap_struct!(GpioBank { dbclk_div_con, edges, external, last } fixed { regs });

#[cfg(test)]
mod tests {
    use super::*;

    /// `gpio-rockchip` asks a v2 bank for both edges by setting BOTHEDGE alone, the type left at
    /// level: the pin must interrupt once per edge, not for as long as it is low (an interrupt
    /// storm that starved every other device on the CPU).
    #[test]
    fn both_edges_with_the_type_left_at_level() {
        let mut b = GpioBank::default();
        let pin = 24u32;
        let w = |b: &mut GpioBank, off: u64, on: bool| b.write(off + 4, (1 << (pin - 16 + 16)) | if on { 1 << (pin - 16) } else { 0 });
        w(&mut b, 0x30, true); // INT_BOTHEDGE
        w(&mut b, 0x10, true); // INT_EN
        assert!(!b.irq());
        b.set_input(pin, Some(false));
        assert!(b.irq(), "the falling edge");
        w(&mut b, PORT_EOI, true);
        assert!(!b.irq(), "held low: no level interrupt");
        b.set_input(pin, Some(true));
        assert!(b.irq(), "the rising edge");
    }

    /// Linux's `gpio_writel_v2`: a 32-bit value as two masked halves.
    fn write32(b: &mut GpioBank, off: u64, v: u32) {
        b.write(off, (v & 0xffff) | 0xffff_0000);
        b.write(off + 4, (v >> 16) | 0xffff_0000);
    }
    /// Linux's `rockchip_gpio_writel_bit`.
    fn write_bit(b: &mut GpioBank, off: u64, pin: u32, on: bool) {
        let bit = 1 << (pin % 16);
        b.write(if pin >= 16 { off + 4 } else { off }, (bit << 16) | if on { bit } else { 0 });
    }

    #[test]
    fn pins_by_name() {
        assert_eq!(parse_pin("GPIO4_A2"), Some((4, 2)));
        assert_eq!(parse_pin("gpio0_d4"), Some((0, 28)));
        assert_eq!(parse_pin("GPIO3_C5"), Some((3, 21)));
        for bad in ["GPIO5_A0", "GPIO1_E0", "GPIO1_A8", "GPIO1", "4.2"] { assert_eq!(parse_pin(bad), None, "{bad}") }
    }

    #[test]
    fn reports_a_version_2_bank() {
        assert_eq!(GpioBank::default().read(VERSION_ID), 0x0101_157c);
    }

    #[test]
    fn writes_change_only_the_masked_pins_of_their_half() {
        let mut b = GpioBank::default();
        write_bit(&mut b, 0x08, 21, true);
        write_bit(&mut b, 0x00, 21, true);
        write_bit(&mut b, 0x08, 3, true);
        assert_eq!(b.read(0x08), 1 << 3);
        assert_eq!(b.read(0x0c), 1 << 5);
        assert_eq!(b.read(0x00), 0, "pin 3 stays low");
        b.write(0x04, 0x0000_ffff);
        assert_eq!(b.read(0x04), 1 << 5, "no mask, no change");
        assert_eq!(b.levels() & (1 << 21 | 1 << 3), 1 << 21);
    }

    #[test]
    fn inputs_read_what_outside_drives_and_float_high() {
        let mut b = GpioBank::default();
        assert_eq!(b.read(EXT_PORT), u32::MAX);
        b.set_input(13, Some(false));
        assert_eq!(b.read(EXT_PORT), !(1 << 13));
        b.set_input(13, None);
        assert_eq!(b.read(EXT_PORT), u32::MAX);
    }

    /// The setup `rockchip_interrupts_register` does, then a falling-edge pin unmasked as
    /// `rockchip_irq_set_type` and `irq_gc_mask_clr_bit` leave it.
    fn falling_edge_on(pin: u32) -> GpioBank {
        let mut b = GpioBank::default();
        write32(&mut b, 0x18, u32::MAX);
        write32(&mut b, PORT_EOI, u32::MAX);
        write32(&mut b, 0x10, u32::MAX);
        write_bit(&mut b, 0x20, pin, true);
        write_bit(&mut b, 0x28, pin, false);
        write_bit(&mut b, 0x18, pin, false);
        b
    }

    #[test]
    fn a_falling_edge_latches_until_end_of_interrupt() {
        let mut b = falling_edge_on(2);
        assert!(!b.irq());
        b.set_input(2, Some(false));
        assert!(b.irq());
        assert_eq!(b.read(INT_STATUS), 1 << 2);
        b.set_input(2, Some(true));
        assert!(b.irq(), "an edge stays pending after the pin goes back");
        write_bit(&mut b, PORT_EOI, 2, true);
        assert!(!b.irq());
        b.set_input(2, Some(true));
        assert!(!b.irq(), "a rising edge is not a falling one");
    }

    #[test]
    fn a_masked_edge_is_raw_but_not_pending() {
        let mut b = falling_edge_on(2);
        b.set_input(5, Some(false));
        assert_eq!(b.read(INT_RAWSTATUS), 1 << 5, "an enabled pin is pending in the raw status even when masked");
        assert_eq!(b.read(INT_STATUS), 0);
        assert!(!b.irq());
    }

    #[test]
    fn both_edges_and_levels() {
        let mut b = falling_edge_on(1);
        write_bit(&mut b, 0x30, 1, true);
        b.set_input(1, Some(false));
        write_bit(&mut b, PORT_EOI, 1, true);
        b.set_input(1, Some(true));
        assert!(b.irq(), "both edges: the rising one too");
        write_bit(&mut b, PORT_EOI, 1, true);
        // a low-level pin: pending while low, whatever the end-of-interrupt says (the driver
        // clears BOTHEDGE for a level type: set, it would win)
        write_bit(&mut b, 0x30, 1, false);
        write_bit(&mut b, 0x20, 1, false);
        b.set_input(1, Some(false));
        write_bit(&mut b, PORT_EOI, 1, true);
        assert!(b.irq());
        b.set_input(1, Some(true));
        assert!(!b.irq());
    }

    #[test]
    fn an_output_pin_reads_back_and_its_edge_counts() {
        let mut b = falling_edge_on(4);
        write_bit(&mut b, 0x00, 4, true);
        write_bit(&mut b, 0x08, 4, true);
        assert!(!b.irq());
        write_bit(&mut b, 0x00, 4, false);
        assert_eq!(b.read(EXT_PORT) & (1 << 4), 0);
        assert!(b.irq());
    }
}
