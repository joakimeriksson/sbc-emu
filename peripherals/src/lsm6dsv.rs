//! ST LSM6DSV 6-axis IMU (accelerometer and gyroscope) on I²C, as software reads it through
//! its registers: the Asimov 1 motion control board's IMU on I2C7, which the robot's software
//! drives from user space (`/dev/i2c-7`), and Linux's `st_lsm6dsx` driver.
//!
//! Samples come from outside (a co-simulator's physics, or a test) in physical units: angular
//! rate in rad/s and specific force in m/s² (+9.81 on the up axis at rest), both in the chip's
//! own axes. The chip publishes them at its output data rate: an accelerometer or gyroscope
//! output only changes on its ODR tick, and stays at its last value while powered down.
//!
//! Registers (addresses, fields and sensitivities as in Linux's `st_lsm6dsx` LSM6DSV entry):
//! - WHO_AM_I 0x0F reads 0x70.
//! - CTRL1 0x10 / CTRL2 0x11: ODR_XL / ODR_G in bits 3:0 (0 power-down; 1 1.875 Hz,
//!   2 7.5 Hz .. 12 7.68 kHz, doubling).
//! - CTRL3 0x12: BOOT (7) and SW_RESET (0) self-clear, SW_RESET restores the power-on values;
//!   IF_INC (2) makes multi-byte accesses advance the address (power-on 0x44: BDU and IF_INC).
//! - CTRL6 0x15 FS_G (3:0): 0 ±125 dps (4.375 mdps/LSB), 1 ±250, 2 ±500, 3 ±1000, 4 ±2000,
//!   12 ±4000 (140 mdps/LSB). CTRL8 0x17 FS_XL (1:0): ±2/4/8/16 g (0.061 .. 0.488 mg/LSB).
//! - STATUS_REG 0x1E: XLDA (0), GDA (1), TDA (2), set by a new output and cleared when it is
//!   read.
//! - OUT_TEMP 0x20 (256 LSB/°C, 0 at 25 °C), OUTX_L_G 0x22..0x27, OUTX_L_A 0x28..0x2D,
//!   little-endian, two's complement, saturating at the full scale.
//! - TIMESTAMP0..3 0x40..0x43: a 25 µs counter since power-on or reset.
//! - Every other register keeps what is written. The FIFO is not modelled: FIFO_STATUS reads
//!   empty and FIFO_DATA_OUT reads 0. Filters (LPF1, LPF2, high-pass) are registers only;
//!   the samples are the physics' values. Block data update needs no model: samples change
//!   only between bus transactions, and a burst read is one transaction.

use crate::i2c::I2cDevice;

/// SA0/SDO low; 0x6B with it high.
pub const ADDRESS: u8 = 0x6a;
pub const WHO_AM_I_VALUE: u8 = 0x70;

const NREGS: usize = 0x80;
const WHO_AM_I: usize = 0x0f;
const CTRL1: usize = 0x10;
const CTRL2: usize = 0x11;
const CTRL3: usize = 0x12;
const CTRL6: usize = 0x15;
const CTRL8: usize = 0x17;
const STATUS_REG: usize = 0x1e;
const OUT_TEMP_L: usize = 0x20;
const OUTX_L_G: usize = 0x22;
const OUTX_L_A: usize = 0x28;
const TIMESTAMP0: usize = 0x40;

const XLDA: u8 = 1 << 0;
const GDA: u8 = 1 << 1;
const TDA: u8 = 1 << 2;
const CTRL3_BOOT: u8 = 1 << 7;
const CTRL3_IF_INC: u8 = 1 << 2;
const CTRL3_SW_RESET: u8 = 1 << 0;
const CTRL3_RESET: u8 = 0x44;

const G: f64 = 9.80665;

/// Output period in ns of an ODR code (bits 3:0 of CTRL1/CTRL2), None while powered down.
pub fn odr_period_ns(code: u8) -> Option<u64> {
    match code & 0x0f {
        0 => None,
        // 1.875 Hz, then 7.5 Hz doubling up to 7.68 kHz
        1 => Some(533_333_333),
        c @ 2..=12 => Some((1_000_000_000.0 / (7.5 * f64::from(1u32 << (c - 2)))).round() as u64),
        _ => Some(130_208), // reserved codes: the fastest rate
    }
}

/// Gyroscope sensitivity in rad/s per LSB for FS_G.
pub fn gyro_lsb(fs: u8) -> f64 {
    let mdps = match fs & 0x0f {
        0 => 4.375,
        1 => 8.75,
        2 => 17.5,
        3 => 35.0,
        4 => 70.0,
        _ => 140.0,
    };
    mdps / 1000.0 * std::f64::consts::PI / 180.0
}

/// Accelerometer sensitivity in m/s² per LSB for FS_XL.
pub fn accel_lsb(fs: u8) -> f64 {
    [0.061, 0.122, 0.244, 0.488][usize::from(fs & 3)] / 1000.0 * G
}

pub struct Lsm6dsv {
    pub regs: [u8; NREGS],
    pointer: u8,
    expect_pointer: bool,
    /// The physics' latest sample: rad/s, m/s², °C.
    pub gyro: [f64; 3],
    pub accel: [f64; 3],
    pub temp: f64,
    now_ns: u64,
    /// The timestamp counter's zero (power-on or the last reset).
    epoch_ns: u64,
    /// The next ODR tick of the accelerometer and the gyroscope.
    next_xl_ns: u64,
    next_g_ns: u64,
}

impl Default for Lsm6dsv {
    fn default() -> Self {
        let mut s = Self {
            regs: [0; NREGS],
            pointer: 0,
            expect_pointer: false,
            gyro: [0.0; 3],
            accel: [0.0, 0.0, G],
            temp: 25.0,
            now_ns: 0,
            epoch_ns: 0,
            next_xl_ns: 0,
            next_g_ns: 0,
        };
        s.reset();
        s
    }
}

impl Lsm6dsv {
    fn reset(&mut self) {
        self.regs = [0; NREGS];
        self.regs[WHO_AM_I] = WHO_AM_I_VALUE;
        self.regs[CTRL3] = CTRL3_RESET;
        self.epoch_ns = self.now_ns;
        self.next_xl_ns = self.now_ns;
        self.next_g_ns = self.now_ns;
    }

    /// A sample from the physics at virtual time `t_ns`: angular rate (rad/s), specific force
    /// (m/s²), die temperature (°C). The outputs follow at their next ODR tick.
    pub fn sample(&mut self, t_ns: u64, gyro: [f64; 3], accel: [f64; 3], temp: f64) {
        self.gyro = gyro;
        self.accel = accel;
        self.temp = temp;
        self.clock(t_ns);
    }

    fn publish(&mut self) {
        let now = self.now_ns;
        let mut fresh = 0;
        if let Some(p) = odr_period_ns(self.regs[CTRL1]) {
            if now >= self.next_xl_ns {
                let lsb = accel_lsb(self.regs[CTRL8]);
                for (i, v) in self.accel.into_iter().enumerate() {
                    self.put(OUTX_L_A + 2 * i, v / lsb);
                }
                self.next_xl_ns = now + p - (now - self.next_xl_ns) % p;
                fresh |= XLDA;
            }
        } else {
            self.next_xl_ns = now;
        }
        if let Some(p) = odr_period_ns(self.regs[CTRL2]) {
            if now >= self.next_g_ns {
                let lsb = gyro_lsb(self.regs[CTRL6]);
                for (i, v) in self.gyro.into_iter().enumerate() {
                    self.put(OUTX_L_G + 2 * i, v / lsb);
                }
                self.next_g_ns = now + p - (now - self.next_g_ns) % p;
                fresh |= GDA;
            }
        } else {
            self.next_g_ns = now;
        }
        if fresh != 0 {
            self.put(OUT_TEMP_L, (self.temp - 25.0) * 256.0);
            fresh |= TDA;
        }
        self.regs[STATUS_REG] |= fresh;
        let ts = ((now - self.epoch_ns) / 25_000) as u32;
        self.regs[TIMESTAMP0..TIMESTAMP0 + 4].copy_from_slice(&ts.to_le_bytes());
    }

    fn put(&mut self, reg: usize, counts: f64) {
        let v = counts.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        self.regs[reg..reg + 2].copy_from_slice(&v.to_le_bytes());
    }

    /// The register the next byte goes to or comes from; IF_INC advances it.
    fn next(&mut self) -> usize {
        let reg = self.pointer;
        if self.regs[CTRL3] & CTRL3_IF_INC != 0 {
            self.pointer = (reg + 1) & 0x7f;
        }
        usize::from(reg & 0x7f)
    }
}

impl I2cDevice for Lsm6dsv {
    fn start(&mut self, read: bool) -> bool {
        self.expect_pointer = !read;
        true
    }

    fn write(&mut self, byte: u8) -> bool {
        if self.expect_pointer {
            self.pointer = byte & 0x7f;
            self.expect_pointer = false;
            return true;
        }
        let reg = self.next();
        match reg {
            WHO_AM_I | STATUS_REG | 0x1b | 0x1c | OUT_TEMP_L..=0x2d | TIMESTAMP0..=0x43 | 0x78..=0x7e => {}
            CTRL3 => {
                if byte & CTRL3_SW_RESET != 0 {
                    self.reset();
                } else {
                    self.regs[CTRL3] = byte & !CTRL3_BOOT;
                }
            }
            _ => self.regs[reg] = byte,
        }
        true
    }

    fn read(&mut self) -> u8 {
        let reg = self.next();
        let v = self.regs[reg];
        match reg {
            OUT_TEMP_L..=0x21 => self.regs[STATUS_REG] &= !TDA,
            OUTX_L_G..=0x27 => self.regs[STATUS_REG] &= !GDA,
            OUTX_L_A..=0x2d => self.regs[STATUS_REG] &= !XLDA,
            _ => {}
        }
        v
    }

    fn clock(&mut self, now_ns: u64) {
        self.now_ns = self.now_ns.max(now_ns);
        self.publish();
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

emu_core::snap_struct!(Lsm6dsv { regs, pointer, expect_pointer, gyro, accel, temp, now_ns, epoch_ns, next_xl_ns, next_g_ns });

#[cfg(test)]
mod tests {
    use super::*;

    fn wr(d: &mut Lsm6dsv, reg: u8, bytes: &[u8]) {
        d.start(false);
        d.write(reg);
        for b in bytes {
            d.write(*b);
        }
        d.stop();
    }

    fn rd(d: &mut Lsm6dsv, reg: u8, n: usize) -> Vec<u8> {
        d.start(false);
        d.write(reg);
        d.start(true);
        let v = (0..n).map(|_| d.read()).collect();
        d.stop();
        v
    }

    fn i16s(b: &[u8]) -> Vec<i16> {
        b.chunks(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect()
    }

    #[test]
    fn identity_and_power_on_values() {
        let mut d = Lsm6dsv::default();
        assert_eq!(rd(&mut d, 0x0f, 1), [0x70]);
        assert_eq!(rd(&mut d, 0x10, 3), [0, 0, 0x44]);
        // powered down: no data, outputs zero
        d.sample(1_000_000, [1.0; 3], [0.0, 0.0, G], 30.0);
        assert_eq!(rd(&mut d, 0x1e, 1), [0]);
        assert_eq!(rd(&mut d, 0x22, 12), [0; 12]);
    }

    #[test]
    fn samples_scale_with_full_scale_and_status_clears_on_read() {
        let mut d = Lsm6dsv::default();
        wr(&mut d, 0x10, &[0x09, 0x09]); // CTRL1/CTRL2: 960 Hz (IF_INC on: one burst)
        wr(&mut d, 0x15, &[0x04]); // ±2000 dps
        wr(&mut d, 0x17, &[0x02]); // ±8 g
        d.sample(2_000_000, [1.0, -0.5, 0.0], [0.0, 0.0, G], 26.0);
        assert_eq!(rd(&mut d, 0x1e, 1), [XLDA | GDA | TDA]);
        let out = i16s(&rd(&mut d, 0x20, 14));
        assert_eq!(out[0], 256); // 26 °C
        let g = gyro_lsb(4);
        assert_eq!(&out[1..4], &[(1.0 / g).round() as i16, (-0.5 / g).round() as i16, 0]);
        assert_eq!(&out[4..7], &[0, 0, (1000.0 / 0.244f64).round() as i16]); // 1 g at 0.244 mg/LSB
        assert_eq!(rd(&mut d, 0x1e, 1), [0]);
        // a full-scale overflow saturates
        d.sample(4_000_000, [100.0, 0.0, 0.0], [0.0; 3], 25.0);
        assert_eq!(i16s(&rd(&mut d, 0x22, 2))[0], i16::MAX);
    }

    #[test]
    fn outputs_change_only_on_odr_ticks() {
        let mut d = Lsm6dsv::default();
        wr(&mut d, 0x10, &[0x05]); // accelerometer 60 Hz: a 16.7 ms period
        d.sample(0, [0.0; 3], [0.0, 0.0, 1.0], 25.0);
        let first = rd(&mut d, 0x2c, 2);
        d.sample(10_000_000, [0.0; 3], [0.0, 0.0, 2.0], 25.0);
        assert_eq!(rd(&mut d, 0x2c, 2), first, "before the next tick");
        assert_eq!(rd(&mut d, 0x1e, 1)[0] & XLDA, 0, "no new accelerometer data");
        d.sample(17_000_000, [0.0; 3], [0.0, 0.0, 2.0], 25.0);
        assert_ne!(rd(&mut d, 0x2c, 2), first);
    }

    #[test]
    fn if_inc_off_rereads_one_register_and_reset_restores() {
        let mut d = Lsm6dsv::default();
        wr(&mut d, 0x12, &[0x40]); // BDU only
        assert_eq!(rd(&mut d, 0x0f, 3), [0x70, 0x70, 0x70]);
        wr(&mut d, 0x10, &[0x09]);
        wr(&mut d, 0x12, &[0x01]); // SW_RESET
        assert_eq!(rd(&mut d, 0x10, 3), [0, 0, 0x44]);
    }

    #[test]
    fn timestamp_counts_25_us() {
        let mut d = Lsm6dsv::default();
        d.sample(1_000_000, [0.0; 3], [0.0; 3], 25.0);
        assert_eq!(u32::from_le_bytes(rd(&mut d, 0x40, 4).try_into().unwrap()), 40);
    }
}
