//! Awinic constant-current LED drivers on I²C, as the Microduck's face board V1.0 has them on
//! I2C3 and as Pollen's own Linux drivers drive them (`microduck_yocto`,
//! `0005-leds-add-Awinic-AW2023-LED-driver.patch`, `0006-leds-add-Awinic-AW21009-LED-driver.patch`):
//!
//! - **AW21009** (0x20), nine channels, the face's indicator LEDs. RESET 0x70 reads the chip id
//!   0x12. GCR 0x20 bit 0 (CHIPEN) powers the outputs; BR0 0x21 + channel is a channel's PWM
//!   level, which takes effect when UPDATE 0x45 is written (any value); SL0 0x46 + channel scales
//!   it (the driver writes 0xff); GCCR 0x58 is the global current (the driver writes 0xff).
//! - **AW2023** (0x45), three channels, the RGB flashlight. RSTR 0x00 reads the chip id 0x09 and
//!   resets on 0x55. GCR1 0x01 bit 0 (CHIPEN); LCTR 0x30 enables channels (bits 2:0); LCFG0 0x31
//!   + channel holds the current (bits 3:0) and the mode; PWM0 0x34 + channel is the level.
//!
//! What a viewer wants is `levels()`: each channel's light, 0..=255, as the LED shows it — the
//! PWM level scaled by what else gates it (chip enable, channel enable, scale and current).
//! Breathing patterns and the AW2023's autonomous mode are registers only; Pollen's drivers use
//! neither.
use crate::i2c::{I2cDevice, RegisterPointer};

pub const AW21009_ADDRESS: u8 = 0x20;
pub const AW21009_CHIP_ID: u8 = 0x12;
const AW21009_GCR: usize = 0x20;
const AW21009_BR0: usize = 0x21;
const AW21009_UPDATE: usize = 0x45;
const AW21009_SL0: usize = 0x46;
const AW21009_GCCR: usize = 0x58;
const AW21009_RESET: usize = 0x70;

pub struct Aw21009 {
    regs: [u8; 256],
    /// the PWM levels in force: BR as latched by the last UPDATE
    latched: [u8; 9],
    ptr: RegisterPointer,
    /// counts every change of what the LEDs show
    pub changes: u64,
}

impl Default for Aw21009 {
    fn default() -> Self {
        Self::new()
    }
}

impl Aw21009 {
    pub fn new() -> Self {
        let mut d = Self { regs: [0; 256], latched: [0; 9], ptr: RegisterPointer::default(), changes: 0 };
        d.reset();
        d
    }

    fn reset(&mut self) {
        self.regs = [0; 256];
        self.regs[AW21009_RESET] = AW21009_CHIP_ID;
        for c in 0..9 {
            self.regs[AW21009_SL0 + c] = 0xff;
        }
        self.latched = [0; 9];
        self.changes += 1;
    }

    fn write_reg(&mut self, reg: usize, v: u8) {
        match reg {
            AW21009_UPDATE => {
                let new: [u8; 9] = std::array::from_fn(|c| self.regs[AW21009_BR0 + c]);
                if new != self.latched {
                    self.latched = new;
                    self.changes += 1;
                }
            }
            AW21009_RESET => self.reset(),
            _ => {
                let before = self.levels();
                self.regs[reg] = v;
                if self.levels() != before {
                    self.changes += 1;
                }
            }
        }
    }

    /// Each channel's light, 0..=255 (channel 0 is the DT's `led@1`).
    pub fn levels(&self) -> [u8; 9] {
        if self.regs[AW21009_GCR] & 1 == 0 {
            return [0; 9];
        }
        let gccr = u32::from(self.regs[AW21009_GCCR]);
        std::array::from_fn(|c| {
            let sl = u32::from(self.regs[AW21009_SL0 + c]);
            // the current scales are what the eye sees as brightness; a dark GCCR is a dark face
            (u32::from(self.latched[c]) * sl / 255 * gccr.max(1) / 255) as u8
        })
    }
}

impl I2cDevice for Aw21009 {
    fn start(&mut self, read: bool) -> bool {
        self.ptr.start(read);
        true
    }
    fn write(&mut self, byte: u8) -> bool {
        if let Some(reg) = self.ptr.written(byte) {
            self.write_reg(reg as usize, byte);
        }
        true
    }
    fn read(&mut self) -> u8 {
        self.regs[self.ptr.next() as usize]
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

pub const AW2023_ADDRESS: u8 = 0x45;
pub const AW2023_CHIP_ID: u8 = 0x09;
const AW2023_RSTR: usize = 0x00;
const AW2023_GCR1: usize = 0x01;
const AW2023_LCTR: usize = 0x30;
const AW2023_LCFG0: usize = 0x31;
const AW2023_PWM0: usize = 0x34;

pub struct Aw2023 {
    regs: [u8; 256],
    ptr: RegisterPointer,
    pub changes: u64,
}

impl Default for Aw2023 {
    fn default() -> Self {
        Self::new()
    }
}

impl Aw2023 {
    pub fn new() -> Self {
        let mut d = Self { regs: [0; 256], ptr: RegisterPointer::default(), changes: 0 };
        d.reset();
        d
    }

    fn reset(&mut self) {
        self.regs = [0; 256];
        self.regs[AW2023_RSTR] = AW2023_CHIP_ID;
        self.changes += 1;
    }

    fn write_reg(&mut self, reg: usize, v: u8) {
        if reg == AW2023_RSTR {
            if v == 0x55 {
                self.reset();
            }
            return;
        }
        let before = self.levels();
        self.regs[reg] = v;
        if self.levels() != before {
            self.changes += 1;
        }
    }

    /// Each channel's light, 0..=255 (the DT's `led@0` blue, `led@1` green, `led@2` red).
    pub fn levels(&self) -> [u8; 3] {
        if self.regs[AW2023_GCR1] & 1 == 0 {
            return [0; 3];
        }
        std::array::from_fn(|c| {
            if self.regs[AW2023_LCTR] & (1 << c) == 0 {
                return 0;
            }
            let cur = u32::from(self.regs[AW2023_LCFG0 + c] & 0x0f);
            (u32::from(self.regs[AW2023_PWM0 + c]) * cur / 15) as u8
        })
    }
}

impl I2cDevice for Aw2023 {
    fn start(&mut self, read: bool) -> bool {
        self.ptr.start(read);
        true
    }
    fn write(&mut self, byte: u8) -> bool {
        if let Some(reg) = self.ptr.written(byte) {
            self.write_reg(reg as usize, byte);
        }
        true
    }
    fn read(&mut self) -> u8 {
        self.regs[self.ptr.next() as usize]
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

emu_core::snap_struct!(Aw21009 { regs, latched, ptr, changes });
emu_core::snap_struct!(Aw2023 { regs, ptr, changes });

#[cfg(test)]
mod tests {
    use super::*;

    fn wr(d: &mut dyn I2cDevice, reg: u8, v: u8) {
        d.start(false);
        d.write(reg);
        d.write(v);
        d.stop();
    }
    fn rd(d: &mut dyn I2cDevice, reg: u8) -> u8 {
        d.start(false);
        d.write(reg);
        d.start(true);
        let v = d.read();
        d.stop();
        v
    }

    /// Pollen's AW21009 probe and a brightness write: dark until UPDATE latches it.
    #[test]
    fn aw21009_as_pollens_driver_drives_it() {
        let mut d = Aw21009::new();
        assert_eq!(rd(&mut d, 0x70), AW21009_CHIP_ID);
        for (r, v) in [(0x20, 1), (0x61, 2), (0x8b, 0x40), (0x58, 0xff)] {
            wr(&mut d, r, v);
        }
        for c in 0..9 {
            wr(&mut d, 0x46 + c, 0xff);
            wr(&mut d, 0x21 + c, 0);
        }
        wr(&mut d, 0x45, 0);
        assert_eq!(d.levels(), [0; 9]);
        wr(&mut d, 0x21 + 6, 200); // led@7, face:gr2:green
        assert_eq!(d.levels()[6], 0);
        wr(&mut d, 0x45, 0);
        assert_eq!(d.levels()[6], 200);
        wr(&mut d, 0x20, 0); // remove: chip off
        assert_eq!(d.levels(), [0; 9]);
    }

    /// Pollen's AW2023 probe and the flashlight's red channel.
    #[test]
    fn aw2023_as_pollens_driver_drives_it() {
        let mut d = Aw2023::new();
        assert_eq!(rd(&mut d, 0x00), AW2023_CHIP_ID);
        wr(&mut d, 0x00, 0x55);
        wr(&mut d, 0x01, 1);
        wr(&mut d, 0x30, 0x07);
        for c in 0..3 {
            wr(&mut d, 0x31 + c, 0x0f);
        }
        wr(&mut d, 0x34 + 2, 128);
        assert_eq!(d.levels(), [0, 0, 128]);
        wr(&mut d, 0x30, 0x03);
        assert_eq!(d.levels(), [0, 0, 0]);
    }
}
