//! ST LSM6DSV / LSM6DSV16X 6-axis IMU (accelerometer and gyroscope) on I²C, as software reads it
//! through its registers: the Asimov 1 motion control board's IMU on I2C7, which the robot's
//! software drives from user space (`/dev/i2c-7`), and Linux's `st_lsm6dsx` driver; and the
//! Microduck beta's head IMU (an LSM6DSV16X on the face board), which Pollen's `robotd` reads
//! through the FIFO with the chip's sensor fusion (SFLP) batching a game rotation vector.
//!
//! Samples come from outside (a co-simulator's physics, or a test) in physical units: angular
//! rate in rad/s and specific force in m/s² (+9.81 on the up axis at rest), both in the chip's
//! own axes. The chip publishes them at its output data rate: an accelerometer or gyroscope
//! output only changes on its ODR tick, and stays at its last value while powered down.
//! `sample_with_orientation` also gives the orientation the SFLP reports: a unit quaternion
//! (w, x, y, z) taking the chip's axes to the world's, world z up, yaw the caller's (a game
//! vector has no north). `sample` derives one instead: its rate is integrated over the time since
//! the last sample and pulled toward the accelerometer's "up" (a complementary filter with a ~1 s
//! time constant); the first sample sets it level from the accelerometer with an arbitrary yaw.
//! A sample stands for the time since the one before: ticks not yet processed take its values.
//!
//! Registers (addresses, fields and sensitivities as in Linux's `st_lsm6dsx` LSM6DSV entry and
//! ST's DS13510 / AN5763 for the LSM6DSV16X):
//! - WHO_AM_I 0x0F reads 0x70.
//! - CTRL1 0x10 / CTRL2 0x11: ODR_XL / ODR_G in bits 3:0 (0 power-down; 1 1.875 Hz,
//!   2 7.5 Hz .. 12 7.68 kHz, doubling).
//! - CTRL3 0x12: BOOT (7) and SW_RESET (0) self-clear, SW_RESET restores the power-on values
//!   of the main bank and empties the FIFO; IF_INC (2) makes multi-byte accesses advance the
//!   address (power-on 0x44: BDU and IF_INC).
//! - CTRL6 0x15 FS_G (3:0): 0 ±125 dps (4.375 mdps/LSB), 1 ±250, 2 ±500, 3 ±1000, 4 ±2000,
//!   12 ±4000 (140 mdps/LSB). CTRL8 0x17 FS_XL (1:0): ±2/4/8/16 g (0.061 .. 0.488 mg/LSB).
//! - STATUS_REG 0x1E: XLDA (0), GDA (1), TDA (2), set by a new output and cleared when it is
//!   read.
//! - OUT_TEMP 0x20 (256 LSB/°C, 0 at 25 °C), OUTX_L_G 0x22..0x27, OUTX_L_A 0x28..0x2D,
//!   little-endian, two's complement, saturating at the full scale.
//! - TIMESTAMP0..3 0x40..0x43: a 25 µs counter since power-on or reset.
//! - FUNC_CFG_ACCESS 0x01, in every bank: EMB_FUNC_REG_ACCESS (7) puts the embedded-functions
//!   bank at 0x02..0x7F, SHUB_REG_ACCESS (6) the sensor-hub bank (registers only); SW_POR (2)
//!   self-clears and resets everything, the embedded functions included.
//!
//! The FIFO (DS13510 §6.12, AN5763 §9): 256 words of a tag byte (TAG_SENSOR 7:3, TAG_CNT 2:1)
//! and 6 data bytes. Every rate derives from one 7.68 kHz clock counted from power-on or reset,
//! so the ticks of different rates coincide.
//! - FIFO_CTRL3 0x09 BDR_XL (3:0), BDR_GY (7:4): batch rates, coded as the ODRs; a sensor is
//!   batched at most at its ODR, and not while powered down. Words: tag 0x02 accelerometer,
//!   0x01 gyroscope, X/Y/Z as the output registers at the current full scale.
//! - FIFO_CTRL4 0x0A FIFO_MODE (2:0): 0 bypass (empties the FIFO), 1 FIFO (stops when full, until
//!   FIFO_MODE changes), 6 continuous (the oldest word goes; FIFO_OVR_IA). The trigger modes
//!   have no trigger here, so stay in their first phase: 2 continuous with the depth limited to
//!   WTM and FIFO_FULL_IA masked, 3 continuous, 4 and 7 bypass (5 is reserved: bypass).
//!   ODR_T_BATCH (5:4) batches the temperature (tag 0x03, OUT_TEMP) at 1.875/15/60 Hz, written
//!   with the next accelerometer or gyroscope words; DEC_TS_BATCH (7:6) a timestamp (tag 0x04:
//!   TIMESTAMP, then G_EIS_FIFO_EN at Z_L bit 4 and BDR_GY:BDR_XL in Z_H) every 1/8/32 time
//!   slots while FUNCTIONS_ENABLE 0x50 TIMESTAMP_EN (6) is set.
//! - A time slot is a tick of the fastest batched accelerometer or gyroscope; TAG_CNT counts
//!   them. Within a slot: timestamp, gyroscope, accelerometer, temperature, then the SFLP (the
//!   order `robotd` read off a board: gyro, accel, quaternion).
//! - FIFO_CTRL1 0x07 WTM; FIFO_CTRL2 0x08 STOP_ON_WTM (7) limits the depth to WTM (WTM 0: no
//!   limit). COUNTER_BDR_REG1/2 0x0B/0x0C: CNT_BDR_TH (9:0, 0 off) counts the accelerometer
//!   (TRIG_COUNTER_BDR 0) or gyroscope (1) words batched; reaching it sets COUNTER_BDR_IA and
//!   starts over, as does emptying the FIFO.
//! - FIFO_STATUS1/2 0x1B/0x1C: DIFF_FIFO (8:0) the words held; FIFO_WTM_IA (7) level >= WTM
//!   (never with WTM 0, so it reads 0 at power-on as the datasheet has it);
//!   FIFO_OVR_IA (6) a word was overwritten, until a word is read; FIFO_FULL_IA (5) the next
//!   write fills or overruns the FIFO; COUNTER_BDR_IA (4) and FIFO_OVR_LATCHED (3) clear when
//!   FIFO_STATUS2 is read.
//! - FIFO_DATA_OUT_TAG 0x78 .. FIFO_DATA_OUT_Z_H 0x7E: reading the tag takes the oldest word (the
//!   empty tag 0 and zeros when there is none); with IF_INC the address wraps from 0x7E back to
//!   0x78, so one burst reads word after word (measured on a board by `robotd`).
//!
//! The embedded-functions bank (power-on PAGE_SEL 0x01, SFLP_ODR 0x5B, FSM_ODR 0x4B, MLC_ODR
//! 0x15, the rest 0; every register keeps what is written; SW_RESET leaves the bank alone):
//! - EMB_FUNC_EN_A 0x04 SFLP_GAME_EN (1) and EMB_FUNC_FIFO_EN_A 0x44 SFLP_GAME_FIFO_EN (1):
//!   with both set and both sensors on, the game rotation vector is batched (tag 0x13) at
//!   SFLP_ODR 0x5E SFLP_GAME_ODR (5:3: 15 Hz × 2ⁿ, 120 Hz at power-on), at most at the slower
//!   sensor's ODR. Its words are x, y, z of the orientation, w >= 0, as IEEE half floats.
//!
//! Every other register keeps what is written. Not modelled: the SFLP's gravity vector and
//! gyroscope bias words (their FIFO enables are registers only), SFLP_GAME_INIT (the orientation
//! is the caller's or the model's, not restarted), FIFO compression, CFG-Change words, the
//! trigger events (tap, wake-up, free-fall, 6D), the EIS and dual-channel accelerometer, the
//! sensor hub, the MLC and FSM, interrupt pins, ODR deviation (INTERNAL_FREQ_FINE), turn-on
//! times. Filters (LPF1, LPF2, high-pass) are registers only; the samples are the physics'
//! values. Block data update needs no model: samples change only between bus transactions, and
//! a burst read is one transaction.

use std::collections::VecDeque;

use crate::i2c::I2cDevice;

/// SA0/SDO low; 0x6B with it high.
pub const ADDRESS: u8 = 0x6a;
pub const WHO_AM_I_VALUE: u8 = 0x70;
/// FIFO depth in words (tag + 6 bytes): 1.5 KB of data, without compression (AN5763 §9.1).
pub const FIFO_WORDS: usize = 256;

const NREGS: usize = 0x80;
const FUNC_CFG_ACCESS: usize = 0x01;
const FIFO_CTRL1: usize = 0x07;
const FIFO_CTRL2: usize = 0x08;
const FIFO_CTRL3: usize = 0x09;
const FIFO_CTRL4: usize = 0x0a;
const COUNTER_BDR_REG1: usize = 0x0b;
const COUNTER_BDR_REG2: usize = 0x0c;
const WHO_AM_I: usize = 0x0f;
const CTRL1: usize = 0x10;
const CTRL2: usize = 0x11;
const CTRL3: usize = 0x12;
const CTRL6: usize = 0x15;
const CTRL8: usize = 0x17;
const FIFO_STATUS1: usize = 0x1b;
const FIFO_STATUS2: usize = 0x1c;
const STATUS_REG: usize = 0x1e;
const OUT_TEMP_L: usize = 0x20;
const OUTX_L_G: usize = 0x22;
const OUTX_L_A: usize = 0x28;
const TIMESTAMP0: usize = 0x40;
const FUNCTIONS_ENABLE: usize = 0x50;
const FIFO_DATA_OUT_TAG: usize = 0x78;
const FIFO_DATA_OUT_Z_H: usize = 0x7e;

// Embedded-functions bank.
const PAGE_SEL: usize = 0x02;
const EMB_FUNC_EN_A: usize = 0x04;
const EMB_FUNC_FIFO_EN_A: usize = 0x44;
const SFLP_ODR: usize = 0x5e;
const FSM_ODR: usize = 0x5f;
const MLC_ODR: usize = 0x60;

const XLDA: u8 = 1 << 0;
const GDA: u8 = 1 << 1;
const TDA: u8 = 1 << 2;
const CTRL3_BOOT: u8 = 1 << 7;
const CTRL3_IF_INC: u8 = 1 << 2;
const CTRL3_SW_RESET: u8 = 1 << 0;
const CTRL3_RESET: u8 = 0x44;
const EMB_FUNC_REG_ACCESS: u8 = 1 << 7;
const SHUB_REG_ACCESS: u8 = 1 << 6;
const SW_POR: u8 = 1 << 2;
/// SFLP_GAME_EN in EMB_FUNC_EN_A, SFLP_GAME_FIFO_EN in EMB_FUNC_FIFO_EN_A.
const SFLP_GAME: u8 = 1 << 1;
const STOP_ON_WTM: u8 = 1 << 7;
const FIFO_MODE: u8 = 0x07;
const G_EIS_FIFO_EN: u8 = 1 << 3;
const TIMESTAMP_EN: u8 = 1 << 6;

// FIFO_STATUS2.
const FIFO_WTM_IA: u8 = 1 << 7;
const FIFO_OVR_IA: u8 = 1 << 6;
const FIFO_FULL_IA: u8 = 1 << 5;
const COUNTER_BDR_IA: u8 = 1 << 4;
const FIFO_OVR_LATCHED: u8 = 1 << 3;

// FIFO tags (TAG_SENSOR, the tag byte's bits 7:3).
const TAG_GYRO: u8 = 0x01;
const TAG_ACCEL: u8 = 0x02;
const TAG_TEMPERATURE: u8 = 0x03;
const TAG_TIMESTAMP: u8 = 0x04;
const TAG_SFLP_GAME: u8 = 0x13;

const G: f64 = 9.80665;
/// The clock every output and batch rate divides.
const BASE_HZ: u128 = 7680;
const TIMESTAMP_LSB_NS: u64 = 25_000;
/// The pull of the accelerometer's "up" on a derived orientation, rad/s per unit of error.
const TILT_GAIN: f64 = 1.0;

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

/// The 7.68 kHz clock's divider for an ODR or BDR code (CTRL1/CTRL2, FIFO_CTRL3), None for
/// off.
fn divider(code: u8) -> Option<u64> {
    match code & 0x0f {
        0 => None,
        1 => Some(4096),
        c @ 2..=12 => Some(1 << (12 - c)),
        _ => Some(1), // reserved codes: the fastest rate, as odr_period_ns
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

/// A value in LSBs as the chip writes it: rounded, saturating, little-endian.
fn counts(v: f64, lsb: f64) -> [u8; 2] {
    ((v / lsb).round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16).to_le_bytes()
}

fn triple(v: [f64; 3], lsb: f64) -> [u8; 6] {
    let mut d = [0; 6];
    for (i, x) in v.into_iter().enumerate() {
        d[2 * i..2 * i + 2].copy_from_slice(&counts(x, lsb));
    }
    d
}

/// IEEE 754 half precision of `v`, rounded to nearest even (as ST's `npy_float_to_half`).
fn half(v: f64) -> u16 {
    let b = (v as f32).to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xff) as i32;
    let man = b & 0x7f_ffff;
    if exp == 0xff {
        return sign | 0x7c00 | if man != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    let round = |h: u32, rem: u32, halfway: u32| if rem > halfway || (rem == halfway && h & 1 == 1) { h + 1 } else { h };
    if e <= 0 {
        // a subnormal half (or zero): the 24-bit significand shifted down to 2^-24 units
        if e < -10 {
            return sign;
        }
        let m = man | 0x80_0000;
        let shift = (14 - e) as u32;
        return sign | round(m >> shift, m & ((1 << shift) - 1), 1 << (shift - 1)) as u16;
    }
    // a carry out of the significand rightly bumps the exponent (to infinity at the top)
    sign | round(((e as u32) << 10) | (man >> 13), man & 0x1fff, 0x1000) as u16
}

fn qmul(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[0] * b[0] - a[1] * b[1] - a[2] * b[2] - a[3] * b[3],
        a[0] * b[1] + a[1] * b[0] + a[2] * b[3] - a[3] * b[2],
        a[0] * b[2] - a[1] * b[3] + a[2] * b[0] + a[3] * b[1],
        a[0] * b[3] + a[1] * b[2] - a[2] * b[1] + a[3] * b[0],
    ]
}

fn unit(q: [f64; 4]) -> Option<[f64; 4]> {
    let n = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    (n > 1e-9 && n.is_finite()).then(|| q.map(|v| v / n))
}

/// The orientation that puts the accelerometer's "up" (`accel`, at rest) on world +z by the
/// shortest turn: a level start with an arbitrary yaw.
fn level(accel: [f64; 3]) -> Option<[f64; 4]> {
    let n = accel.iter().map(|v| v * v).sum::<f64>().sqrt();
    if n.is_nan() || n <= 1e-6 {
        return None;
    }
    let u = accel.map(|v| v / n);
    // the turn from u to z: (1 + u·z, u × z), or half a turn about x when u is -z
    unit([1.0 + u[2], u[1], 0.0 - u[0], 0.0]).or(Some([0.0, 1.0, 0.0, 0.0]))
}

#[derive(Clone, Copy, PartialEq)]
enum Bank {
    Main,
    Embedded,
    SensorHub,
}

/// The batching the registers ask for, while the FIFO is not bypassed: dividers of the 7.68 kHz
/// clock per batched sensor.
struct Batch {
    gyro: Option<u64>,
    accel: Option<u64>,
    temp: Option<u64>,
    sflp: Option<u64>,
    /// A timestamp word every this many time slots.
    ts_every: Option<u64>,
    /// Words the FIFO holds, and whether it then stops (FIFO mode) or drops the oldest.
    capacity: usize,
    stops: bool,
    /// FIFO_FULL_IA masked (continuousWTM-to-full before its trigger).
    full_masked: bool,
    /// The words the BDR counter counts (TAG_GYRO or TAG_ACCEL) and its threshold.
    count_tag: Option<u8>,
    count_threshold: u16,
}

impl Batch {
    /// The first tick after `after` with anything to batch.
    fn next(&self, after: u64) -> Option<u64> {
        [self.gyro, self.accel, self.temp, self.sflp].into_iter().flatten().map(|d| (after / d + 1) * d).min()
    }

    /// The time slots' divider: the fastest batched accelerometer or gyroscope.
    fn slot(&self) -> Option<u64> {
        [self.gyro, self.accel].into_iter().flatten().min()
    }
}

pub struct Lsm6dsv {
    pub regs: [u8; NREGS],
    /// The embedded-functions and sensor-hub banks, at 0x02..0x7F when FUNC_CFG_ACCESS
    /// selects them.
    emb: [u8; NREGS],
    shub: [u8; NREGS],
    pointer: u8,
    expect_pointer: bool,
    /// The physics' latest sample: rad/s, m/s², °C.
    pub gyro: [f64; 3],
    pub accel: [f64; 3],
    pub temp: f64,
    /// The orientation the SFLP reports: a unit quaternion (w, x, y, z), the chip's axes to the
    /// world's (z up).
    pub quat: [f64; 4],
    /// When the last sample came, for `sample`'s integration.
    last_sample_ns: Option<u64>,
    now_ns: u64,
    /// The timestamp counter's zero (power-on or the last reset), and the 7.68 kHz clock's.
    epoch_ns: u64,
    /// The next ODR tick of the accelerometer and the gyroscope.
    next_xl_ns: u64,
    next_g_ns: u64,
    fifo: VecDeque<[u8; 7]>,
    /// The word FIFO_DATA_OUT_TAG last took, which 0x78..0x7E read.
    fifo_out: [u8; 7],
    /// The 7.68 kHz tick batching has been done up to.
    fifo_tick: u64,
    /// Time slots since the FIFO left bypass (TAG_CNT, timestamp decimation).
    fifo_slots: u64,
    /// A temperature batch tick came since the last slot.
    temp_due: bool,
    /// FIFO mode filled up: no more words until FIFO_MODE is written.
    fifo_stopped: bool,
    fifo_ovr: bool,
    fifo_ovr_latched: bool,
    bdr_count: u16,
    bdr_ia: bool,
}

impl Default for Lsm6dsv {
    fn default() -> Self {
        let mut s = Self {
            regs: [0; NREGS],
            emb: [0; NREGS],
            shub: [0; NREGS],
            pointer: 0,
            expect_pointer: false,
            gyro: [0.0; 3],
            accel: [0.0, 0.0, G],
            temp: 25.0,
            quat: [1.0, 0.0, 0.0, 0.0],
            last_sample_ns: None,
            now_ns: 0,
            epoch_ns: 0,
            next_xl_ns: 0,
            next_g_ns: 0,
            fifo: VecDeque::new(),
            fifo_out: [0; 7],
            fifo_tick: 0,
            fifo_slots: 0,
            temp_due: false,
            fifo_stopped: false,
            fifo_ovr: false,
            fifo_ovr_latched: false,
            bdr_count: 0,
            bdr_ia: false,
        };
        s.power_on();
        s
    }
}

impl Lsm6dsv {
    /// Power-on (and SW_POR): every bank to its power-on values.
    fn power_on(&mut self) {
        self.emb = [0; NREGS];
        self.emb[PAGE_SEL] = 0x01;
        self.emb[SFLP_ODR] = 0x5b;
        self.emb[FSM_ODR] = 0x4b;
        self.emb[MLC_ODR] = 0x15;
        self.shub = [0; NREGS];
        self.reset();
    }

    /// SW_RESET: the main bank to its power-on values, the FIFO empty, the clocks restarted.
    fn reset(&mut self) {
        self.regs = [0; NREGS];
        self.regs[WHO_AM_I] = WHO_AM_I_VALUE;
        self.regs[CTRL3] = CTRL3_RESET;
        self.epoch_ns = self.now_ns;
        self.next_xl_ns = self.now_ns;
        self.next_g_ns = self.now_ns;
        self.fifo_reset();
        self.fifo_out = [0; 7];
        self.fifo_tick = 0;
    }

    fn fifo_reset(&mut self) {
        self.fifo.clear();
        self.fifo_slots = 0;
        self.temp_due = false;
        self.fifo_stopped = false;
        self.fifo_ovr = false;
        self.fifo_ovr_latched = false;
        self.bdr_count = 0;
        self.bdr_ia = false;
    }

    /// A sample from the physics at virtual time `t_ns`: angular rate (rad/s), specific force
    /// (m/s²), die temperature (°C). The outputs follow at their next ODR tick; the orientation
    /// the SFLP reports is carried on from the last sample with this rate (module doc).
    pub fn sample(&mut self, t_ns: u64, gyro: [f64; 3], accel: [f64; 3], temp: f64) {
        self.track(t_ns, gyro, accel);
        self.gyro = gyro;
        self.accel = accel;
        self.temp = temp;
        self.clock(t_ns);
    }

    /// A sample with the orientation the SFLP reports: `quat` (w, x, y, z) takes the chip's
    /// axes to the world's (z up, yaw the caller's). It need not be unit or have w >= 0.
    pub fn sample_with_orientation(&mut self, t_ns: u64, gyro: [f64; 3], accel: [f64; 3], temp: f64, quat: [f64; 4]) {
        if let Some(q) = unit(quat) {
            self.quat = q;
        }
        self.last_sample_ns = Some(t_ns);
        self.gyro = gyro;
        self.accel = accel;
        self.temp = temp;
        self.clock(t_ns);
    }

    /// Words in the FIFO.
    pub fn fifo_level(&self) -> usize {
        self.fifo.len()
    }

    /// Carry the orientation on to `t_ns`: the rate integrated over the step, plus a pull of
    /// the estimated "up" toward the accelerometer's (Mahony's proportional term).
    fn track(&mut self, t_ns: u64, gyro: [f64; 3], accel: [f64; 3]) {
        let Some(last) = self.last_sample_ns.replace(t_ns) else {
            if let Some(q) = level(accel) {
                self.quat = q;
            }
            return;
        };
        let dt = t_ns.saturating_sub(last) as f64 * 1e-9;
        if dt == 0.0 {
            return;
        }
        let [w, x, y, z] = self.quat;
        // world up in the chip's axes
        let up = [2.0 * (x * z - w * y), 2.0 * (y * z + w * x), w * w - x * x - y * y + z * z];
        let mut rate = gyro;
        let n = accel.iter().map(|v| v * v).sum::<f64>().sqrt();
        if n > 1e-6 {
            let a = accel.map(|v| v / n);
            let e = [a[1] * up[2] - a[2] * up[1], a[2] * up[0] - a[0] * up[2], a[0] * up[1] - a[1] * up[0]];
            for i in 0..3 {
                rate[i] += TILT_GAIN * e[i];
            }
        }
        let speed = rate.iter().map(|v| v * v).sum::<f64>().sqrt();
        if speed * dt > 0.0 {
            let (s, c) = (speed * dt / 2.0).sin_cos();
            let step = [c, rate[0] / speed * s, rate[1] / speed * s, rate[2] / speed * s];
            if let Some(q) = unit(qmul(self.quat, step)) {
                self.quat = q;
            }
        }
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
        let ts = ((now - self.epoch_ns) / TIMESTAMP_LSB_NS) as u32;
        self.regs[TIMESTAMP0..TIMESTAMP0 + 4].copy_from_slice(&ts.to_le_bytes());
    }

    fn put(&mut self, reg: usize, counts: f64) {
        let v = counts.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        self.regs[reg..reg + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn bank(&self) -> Bank {
        let f = self.regs[FUNC_CFG_ACCESS];
        if f & EMB_FUNC_REG_ACCESS != 0 {
            Bank::Embedded
        } else if f & SHUB_REG_ACCESS != 0 {
            Bank::SensorHub
        } else {
            Bank::Main
        }
    }

    /// The register the next byte goes to or comes from; IF_INC advances it, and wraps the
    /// FIFO output from its last byte back to its tag.
    fn next(&mut self) -> usize {
        let reg = self.pointer;
        if self.regs[CTRL3] & CTRL3_IF_INC != 0 {
            self.pointer = if usize::from(reg) == FIFO_DATA_OUT_Z_H && self.bank() == Bank::Main {
                FIFO_DATA_OUT_TAG as u8
            } else {
                (reg + 1) & 0x7f
            };
        }
        usize::from(reg & 0x7f)
    }

    // ---- the FIFO ------------------------------------------------------------------------

    /// The 7.68 kHz ticks from the epoch to `t_ns`.
    fn ticks_at(&self, t_ns: u64) -> u64 {
        (u128::from(t_ns - self.epoch_ns) * BASE_HZ / 1_000_000_000) as u64
    }

    /// The batching configured, None while the FIFO is bypassed.
    fn batch(&self) -> Option<Batch> {
        let ctrl4 = self.regs[FIFO_CTRL4];
        let (stops, wtm_sized, full_masked) = match ctrl4 & FIFO_MODE {
            1 => (true, false, false),
            2 => (false, true, true),
            3 | 6 => (false, false, false),
            _ => return None,
        };
        let wtm = usize::from(self.regs[FIFO_CTRL1]);
        let limited = wtm_sized || self.regs[FIFO_CTRL2] & STOP_ON_WTM != 0;
        let capacity = if limited && wtm > 0 { wtm } else { FIFO_WORDS };
        let (odr_xl, odr_g) = (divider(self.regs[CTRL1]), divider(self.regs[CTRL2]));
        let batched = |bdr: u8, odr: Option<u64>| Some(divider(bdr)?.max(odr?));
        let gyro = batched(self.regs[FIFO_CTRL3] >> 4, odr_g);
        let accel = batched(self.regs[FIFO_CTRL3], odr_xl);
        let temp = [None, Some(4096), Some(512), Some(128)][usize::from((ctrl4 >> 4) & 3)];
        let ts_every = if self.regs[FUNCTIONS_ENABLE] & TIMESTAMP_EN != 0 { [None, Some(1), Some(8), Some(32)][usize::from(ctrl4 >> 6)] } else { None };
        let sflp_on = self.emb[EMB_FUNC_EN_A] & SFLP_GAME != 0 && self.emb[EMB_FUNC_FIFO_EN_A] & SFLP_GAME != 0;
        let sflp = match (sflp_on, odr_xl, odr_g) {
            (true, Some(x), Some(g)) => Some((512u64 >> ((self.emb[SFLP_ODR] >> 3) & 7).min(5)).max(x).max(g)),
            _ => None,
        };
        let count_tag = match (self.regs[COUNTER_BDR_REG1] >> 5) & 3 {
            0 => Some(TAG_ACCEL),
            1 => Some(TAG_GYRO),
            _ => None, // the EIS gyroscope, not modelled
        };
        let count_threshold = u16::from(self.regs[COUNTER_BDR_REG1] & 3) << 8 | u16::from(self.regs[COUNTER_BDR_REG2]);
        Some(Batch { gyro, accel, temp, sflp, ts_every, capacity, stops, full_masked, count_tag, count_threshold })
    }

    /// Batch everything due up to now.
    fn fifo_advance(&mut self) {
        let target = self.ticks_at(self.now_ns);
        if target <= self.fifo_tick {
            return;
        }
        let Some(b) = self.batch().filter(|_| !self.fifo_stopped) else {
            self.fifo_tick = target;
            return;
        };
        self.skip_ahead(&b, target);
        while let Some(n) = b.next(self.fifo_tick).filter(|&n| n <= target) {
            self.fifo_tick = n;
            self.batch_tick(&b, n);
            if self.fifo_stopped {
                break;
            }
        }
        self.fifo_tick = target;
    }

    /// Over a long stretch of continuous batching only the last words stay. Jump over all but
    /// the last two FIFOs' worth, by whole periods of the batching pattern so every rate keeps
    /// its phase, and count the slots and BDR events jumped over; what follows still overruns
    /// the FIFO, so it ends as if every tick had been batched.
    fn skip_ahead(&mut self, b: &Batch, target: u64) {
        if b.stops {
            return;
        }
        let Some(word) = [b.gyro, b.accel, b.sflp].into_iter().flatten().min() else { return };
        let ts = b.slot().zip(b.ts_every).map(|(s, k)| s * k);
        let Some(period) = [b.gyro, b.accel, b.temp, b.sflp, ts].into_iter().flatten().max() else { return };
        let keep = 2 * FIFO_WORDS as u64 * word + period;
        let jump = (target - self.fifo_tick).saturating_sub(keep) / period * period;
        if jump == 0 {
            return;
        }
        if let Some(s) = b.slot() {
            self.fifo_slots += jump / s;
        }
        let counted = match b.count_tag {
            Some(TAG_GYRO) => b.gyro,
            Some(_) => b.accel,
            None => None,
        };
        if let (Some(d), th @ 1..) = (counted, b.count_threshold) {
            let n = u64::from(self.bdr_count) + jump / d;
            self.bdr_ia |= n >= u64::from(th);
            self.bdr_count = (n % u64::from(th)) as u16;
        }
        self.fifo_tick += jump;
    }

    /// The words due at tick `n`, in the chip's order.
    fn batch_tick(&mut self, b: &Batch, n: u64) {
        let on = |d: Option<u64>| d.is_some_and(|d| n.is_multiple_of(d));
        if on(b.temp) {
            self.temp_due = true;
        }
        let (gyro, accel) = (on(b.gyro), on(b.accel));
        if gyro || accel {
            let slot = self.fifo_slots;
            self.fifo_slots += 1;
            let cnt = (slot & 3) as u8;
            if b.ts_every.is_some_and(|k| slot.is_multiple_of(k)) {
                let mut d = [0; 6];
                d[..4].copy_from_slice(&((u128::from(n) * 1_000_000_000 / BASE_HZ) as u64 / TIMESTAMP_LSB_NS).to_le_bytes()[..4]);
                d[4] = (self.regs[FIFO_CTRL4] & G_EIS_FIFO_EN) << 1;
                d[5] = self.regs[FIFO_CTRL3];
                self.push(b, TAG_TIMESTAMP, cnt, d);
            }
            if gyro {
                let d = triple(self.gyro, gyro_lsb(self.regs[CTRL6]));
                self.push(b, TAG_GYRO, cnt, d);
            }
            if accel {
                let d = triple(self.accel, accel_lsb(self.regs[CTRL8]));
                self.push(b, TAG_ACCEL, cnt, d);
            }
            if std::mem::take(&mut self.temp_due) {
                let mut d = [0; 6];
                d[..2].copy_from_slice(&counts(self.temp - 25.0, 1.0 / 256.0));
                self.push(b, TAG_TEMPERATURE, cnt, d);
            }
        }
        if on(b.sflp) {
            // x, y, z of the orientation with w >= 0 (the reader recovers w)
            let s = if self.quat[0] < 0.0 { -1.0 } else { 1.0 };
            let mut d = [0; 6];
            for i in 0..3 {
                d[2 * i..2 * i + 2].copy_from_slice(&half(s * self.quat[1 + i]).to_le_bytes());
            }
            let cnt = (self.fifo_slots.saturating_sub(1) & 3) as u8;
            self.push(b, TAG_SFLP_GAME, cnt, d);
        }
    }

    fn push(&mut self, b: &Batch, tag: u8, cnt: u8, data: [u8; 6]) {
        if self.fifo_stopped {
            return;
        }
        while self.fifo.len() >= b.capacity {
            if b.stops {
                self.fifo_stopped = true;
                return;
            }
            self.fifo.pop_front();
            self.fifo_ovr = true;
            self.fifo_ovr_latched = true;
        }
        let mut word = [tag << 3 | cnt << 1, 0, 0, 0, 0, 0, 0];
        word[1..].copy_from_slice(&data);
        self.fifo.push_back(word);
        if b.stops && self.fifo.len() >= b.capacity {
            self.fifo_stopped = true;
        }
        if b.count_tag == Some(tag) && b.count_threshold > 0 {
            self.bdr_count += 1;
            if self.bdr_count >= b.count_threshold {
                self.bdr_count = 0;
                self.bdr_ia = true;
            }
        }
    }

    /// Words the next FIFO write brings (FIFO_FULL_IA looks one write ahead).
    fn next_write(&self, b: &Batch) -> usize {
        let (mut tick, mut temp_due) = (self.fifo_tick, self.temp_due);
        // temperature ticks alone write nothing: at most 32 of them come before a slot
        for _ in 0..64 {
            let Some(n) = b.next(tick) else { return 0 };
            tick = n;
            let on = |d: Option<u64>| d.is_some_and(|d| n.is_multiple_of(d));
            temp_due |= on(b.temp);
            let (gyro, accel) = (on(b.gyro), on(b.accel));
            let mut words = usize::from(on(b.sflp));
            if gyro || accel {
                let ts = b.ts_every.is_some_and(|k| self.fifo_slots.is_multiple_of(k));
                words += usize::from(gyro) + usize::from(accel) + usize::from(temp_due) + usize::from(ts);
            }
            if words > 0 {
                return words;
            }
        }
        0
    }

    fn fifo_status2(&self) -> u8 {
        let level = self.fifo.len();
        let wtm = usize::from(self.regs[FIFO_CTRL1]);
        let mut v = (level >> 8) as u8 & 1;
        if wtm > 0 && level >= wtm {
            v |= FIFO_WTM_IA;
        }
        if self.fifo_ovr {
            v |= FIFO_OVR_IA;
        }
        if let Some(b) = self.batch().filter(|b| !b.full_masked) {
            if level + self.next_write(&b) >= b.capacity {
                v |= FIFO_FULL_IA;
            }
        }
        if self.bdr_ia {
            v |= COUNTER_BDR_IA;
        }
        if self.fifo_ovr_latched {
            v |= FIFO_OVR_LATCHED;
        }
        v
    }

    /// The oldest word out of the FIFO, or the empty tag.
    fn fifo_pop(&mut self) -> [u8; 7] {
        let Some(word) = self.fifo.pop_front() else { return [0; 7] };
        self.fifo_ovr = false;
        if self.fifo.is_empty() {
            self.bdr_count = 0;
        }
        word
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
        if reg == FUNC_CFG_ACCESS {
            if byte & SW_POR != 0 {
                self.power_on();
            } else {
                self.regs[reg] = byte;
            }
            return true;
        }
        match self.bank() {
            Bank::Embedded => self.emb[reg] = byte,
            Bank::SensorHub => self.shub[reg] = byte,
            Bank::Main => match reg {
                WHO_AM_I | STATUS_REG | FIFO_STATUS1 | FIFO_STATUS2 | OUT_TEMP_L..=0x2d | TIMESTAMP0..=0x43 | FIFO_DATA_OUT_TAG..=FIFO_DATA_OUT_Z_H => {}
                CTRL3 => {
                    if byte & CTRL3_SW_RESET != 0 {
                        self.reset();
                    } else {
                        self.regs[CTRL3] = byte & !CTRL3_BOOT;
                    }
                }
                FIFO_CTRL4 => {
                    let old = std::mem::replace(&mut self.regs[FIFO_CTRL4], byte);
                    if (old ^ byte) & FIFO_MODE != 0 {
                        self.fifo_stopped = false;
                        if self.batch().is_none() {
                            self.fifo_reset();
                        }
                    }
                }
                _ => self.regs[reg] = byte,
            },
        }
        true
    }

    fn read(&mut self) -> u8 {
        let reg = self.next();
        match self.bank() {
            Bank::Embedded if reg != FUNC_CFG_ACCESS => return self.emb[reg],
            Bank::SensorHub if reg != FUNC_CFG_ACCESS => return self.shub[reg],
            _ => {}
        }
        match reg {
            OUT_TEMP_L..=0x21 => self.regs[STATUS_REG] &= !TDA,
            OUTX_L_G..=0x27 => self.regs[STATUS_REG] &= !GDA,
            OUTX_L_A..=0x2d => self.regs[STATUS_REG] &= !XLDA,
            _ => {}
        }
        match reg {
            FIFO_STATUS1 => (self.fifo.len() & 0xff) as u8,
            FIFO_STATUS2 => {
                let v = self.fifo_status2();
                self.bdr_ia = false;
                self.fifo_ovr_latched = false;
                v
            }
            FIFO_DATA_OUT_TAG => {
                self.fifo_out = self.fifo_pop();
                self.fifo_out[0]
            }
            0x79..=FIFO_DATA_OUT_Z_H => self.fifo_out[reg - FIFO_DATA_OUT_TAG],
            _ => self.regs[reg],
        }
    }

    fn clock(&mut self, now_ns: u64) {
        self.now_ns = self.now_ns.max(now_ns);
        self.publish();
        self.fifo_advance();
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

emu_core::snap_struct!(Lsm6dsv {
    regs, emb, shub, pointer, expect_pointer, gyro, accel, temp, quat, last_sample_ns, now_ns, epoch_ns, next_xl_ns, next_g_ns,
    fifo, fifo_out, fifo_tick, fifo_slots, temp_due, fifo_stopped, fifo_ovr, fifo_ovr_latched, bdr_count, bdr_ia
});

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

    // ---- robotd's head IMU (duck-sim upstream/microduck/robotd/src/head_imu.rs) --------------

    // Its register map and CONFIG, as it has them.
    const R_FUNC_CFG_ACCESS: u8 = 0x01;
    const R_FIFO_CTRL3: u8 = 0x09;
    const R_FIFO_CTRL4: u8 = 0x0a;
    const R_CTRL1: u8 = 0x10;
    const R_CTRL2: u8 = 0x11;
    const R_CTRL3: u8 = 0x12;
    const R_CTRL6: u8 = 0x15;
    const R_CTRL8: u8 = 0x17;
    const R_CTRL9: u8 = 0x18;
    const R_FIFO_STATUS1: u8 = 0x1b;
    const R_OUT_TEMP_L: u8 = 0x20;
    const R_FIFO_DATA_OUT_TAG: u8 = 0x78;
    const R_EMB_FUNC_EN_A: u8 = 0x04;
    const R_EMB_FUNC_FIFO_EN_A: u8 = 0x44;
    const R_SFLP_ODR: u8 = 0x5e;
    const R_EMB_FUNC_INIT_A: u8 = 0x66;
    const SFLP_ODR_MASK: u8 = 0b0011_1000;
    const SFLP_ODR_60HZ: u8 = 0b010 << 3;
    const SFLP_GAME_BIT: u8 = 1 << 1;
    const CONFIG: &[(u8, u8)] = &[
        (R_CTRL3, 0x44),
        (R_CTRL6, 0x02),
        (R_CTRL8, 0x41),
        (R_CTRL9, 0x08),
        (R_CTRL1, 0x06),
        (R_CTRL2, 0x06),
        (R_FIFO_CTRL3, 0x55),
        (R_FIFO_CTRL4, 0x06),
    ];
    const MAX_WORDS: usize = 48;
    const RECORD: usize = 7;
    const GYRO_RAD_PER_LSB: f32 = 0.0175 * std::f32::consts::PI / 180.0;
    const ACCEL_MS2_PER_LSB: f32 = 0.000122 * 9.806_65;

    /// robotd's `Chip::write`: one transaction, the register then the value.
    fn put(d: &mut Lsm6dsv, reg: u8, value: u8) {
        wr(d, reg, &[value]);
    }

    /// robotd's `Chip::read`: the register in one write, then the bytes in a read of their own
    /// (`write_all` then `read_exact` on i2c-dev: two transactions, no repeated start).
    fn get(d: &mut Lsm6dsv, reg: u8, n: usize) -> Vec<u8> {
        d.start(false);
        d.write(reg);
        d.stop();
        d.start(true);
        let v = (0..n).map(|_| d.read()).collect();
        d.stop();
        v
    }

    fn set_bits(d: &mut Lsm6dsv, reg: u8, mask: u8) {
        let v = get(d, reg, 1)[0];
        put(d, reg, v | mask);
    }

    fn f16_to_f32(h: u16) -> f32 {
        let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
        let exp = i32::from((h >> 10) & 0x1f);
        let frac = f32::from(h & 0x3ff);
        match exp {
            0 => sign * frac * 2f32.powi(-24),
            31 if frac == 0.0 => sign * f32::INFINITY,
            31 => f32::NAN,
            _ => sign * (1.0 + frac / 1024.0) * 2f32.powi(exp - 15),
        }
    }

    /// robotd's `decode` without the mount: (gyro, accel, quat wxyz) per quaternion, in the
    /// chip's axes.
    #[allow(clippy::type_complexity)]
    fn decode(burst: &[u8], last: &mut ([f32; 3], [f32; 3])) -> Vec<([f32; 3], [f32; 3], [f32; 4])> {
        let mut out = Vec::new();
        for record in burst.as_chunks::<RECORD>().0 {
            let tag = record[0] >> 3;
            let axes = |scale: f32| [0, 1, 2].map(|i| f32::from(i16::from_le_bytes([record[1 + 2 * i], record[2 + 2 * i]])) * scale);
            match tag {
                0x01 => last.0 = axes(GYRO_RAD_PER_LSB),
                0x02 => last.1 = axes(ACCEL_MS2_PER_LSB),
                0x13 => {
                    let [x, y, z] = [0, 1, 2].map(|i| f16_to_f32(u16::from_le_bytes([record[1 + 2 * i], record[2 + 2 * i]])));
                    let w = (1.0 - x * x - y * y - z * z).max(0.0).sqrt();
                    out.push((last.0, last.1, [w, x, y, z]));
                }
                _ => {}
            }
        }
        out
    }

    /// The physics of one wakeup: a distinct rate, specific force and orientation.
    fn physics(k: usize) -> ([f64; 3], [f64; 3], [f64; 4]) {
        let f = k as f64;
        let gyro = [0.4 * (0.7 * f).sin(), -0.3 + 0.05 * f, 0.2 * (1.3 * f).cos()];
        let accel = [1.5 * (0.5 * f).sin(), 9.6 - 0.1 * f, -2.0 + 0.2 * f];
        let axis = [(0.3 * f).cos(), (0.3 * f).sin(), 0.5];
        let n = axis.iter().map(|v| v * v).sum::<f64>().sqrt();
        // turns up to 80°: the reader recovers w from x, y, z, which near a half turn (w ~ 0)
        // amplifies the half floats' rounding, on the chip as here
        let angle = 0.8 + 0.6 * (0.9 * f).sin();
        let (s, c) = (angle / 2.0).sin_cos();
        let quat = [c, axis[0] / n * s, axis[1] / n * s, axis[2] / n * s];
        // un-normalised, as a physics engine's may drift, and either sign (-q is the same turn,
        // which the chip sends with w >= 0)
        let scale = if k % 2 == 1 { -1.001 } else { 1.001 };
        (gyro, accel, quat.map(|v| v * scale))
    }

    /// head_imu.rs's bring-up and FIFO drain, register for register, against the model: what
    /// robotd decodes is what the physics fed, within the chip's quantisation.
    #[test]
    fn robotd_bring_up_and_fifo_drain_see_the_fed_samples() {
        let mut d = Lsm6dsv::default();
        let mut t = 3_100_000_000u64; // robotd starts a while after power-on
        let (g0, a0, q0) = physics(0);
        d.sample_with_orientation(t, g0, a0, 31.0, q0);

        // find(): WHO_AM_I
        assert_eq!(get(&mut d, 0x0f, 1), [WHO_AM_I_VALUE]);
        // bring_up(): reset, wait for it
        put(&mut d, R_CTRL3, CTRL3_SW_RESET);
        let mut polls = 0;
        for _ in 0..20 {
            t += 1_000_000;
            d.clock(t);
            polls += 1;
            if get(&mut d, R_CTRL3, 1)[0] & CTRL3_SW_RESET == 0 {
                break;
            }
        }
        assert_eq!(polls, 1, "SW_RESET self-clears");
        put(&mut d, R_CTRL3, CTRL3_BOOT | 0x44);
        t += 30_000_000;
        d.clock(t);
        for &(reg, value) in CONFIG {
            put(&mut d, reg, value);
        }
        for &(reg, value) in CONFIG {
            assert_eq!(get(&mut d, reg, 1)[0], value, "register {reg:#04x} reads back");
        }
        put(&mut d, R_FUNC_CFG_ACCESS, 0x80);
        let odr = get(&mut d, R_SFLP_ODR, 1)[0];
        assert_eq!(odr, 0x5b, "SFLP_ODR's power-on value: 120 Hz");
        put(&mut d, R_SFLP_ODR, (odr & !SFLP_ODR_MASK) | SFLP_ODR_60HZ);
        set_bits(&mut d, R_EMB_FUNC_EN_A, SFLP_GAME_BIT);
        set_bits(&mut d, R_EMB_FUNC_FIFO_EN_A, SFLP_GAME_BIT);
        set_bits(&mut d, R_EMB_FUNC_INIT_A, SFLP_GAME_BIT);
        assert_eq!(get(&mut d, R_SFLP_ODR, 1)[0], 0x53);
        assert_eq!(get(&mut d, R_EMB_FUNC_FIFO_EN_A, 1)[0], SFLP_GAME_BIT);
        put(&mut d, R_FUNC_CFG_ACCESS, 0x00);
        // back in the main bank, and the embedded bank's writes did not land in it
        assert_eq!(get(&mut d, 0x0f, 1), [WHO_AM_I_VALUE]);
        assert_eq!(get(&mut d, 0x44, 1), [0]);
        assert_eq!(get(&mut d, R_FIFO_CTRL4, 1), [0x06]);

        // run(): wake at 15 Hz, read the level, drain it in one burst. The physics changes
        // just after each drain, and is sampled at 1 kHz.
        let wake = 1_000_000_000 / 15;
        let mut last = ([0.0; 3], [0.0; 3]);
        let mut seen = 0;
        let mut tag_cnt = None;
        for k in 0..40 {
            let (gyro, accel, quat) = physics(k);
            let until = t + wake;
            while t + 1_000_000 <= until {
                t += 1_000_000;
                d.sample_with_orientation(t, gyro, accel, 31.0, quat);
            }
            t = until;
            d.clock(t);
            let level = get(&mut d, R_FIFO_STATUS1, 2);
            let words = (usize::from(level[0]) | (usize::from(level[1] & 0x01) << 8)).min(MAX_WORDS);
            assert!(words > 0, "wakeup {k}: nothing queued");
            let burst = get(&mut d, R_FIFO_DATA_OUT_TAG, words * RECORD);
            if k % 15 == 0 {
                let temp = 25.0 + f32::from(i16::from_le_bytes(get(&mut d, R_OUT_TEMP_L, 2).try_into().unwrap())) / 256.0;
                assert_eq!(temp, 31.0);
            }
            assert_eq!(get(&mut d, R_FIFO_STATUS1, 2), [0, 0], "wakeup {k}: drained");
            // every word is a real one, and TAG_CNT steps once per gyro + accel slot
            for r in burst.chunks(RECORD) {
                assert!(matches!(r[0] >> 3, 0x01 | 0x02 | 0x13), "wakeup {k}: tag {:#04x}", r[0]);
                let cnt = (r[0] >> 1) & 3;
                if r[0] >> 3 == 0x01 {
                    if let Some(prev) = tag_cnt {
                        assert_eq!(cnt, (prev + 1) & 3);
                    }
                    tag_cnt = Some(cnt);
                } else {
                    assert_eq!(Some(cnt), tag_cnt);
                }
            }
            let samples = decode(&burst, &mut last);
            if k > 0 {
                // 60 Hz batching, a 15 Hz reader: four gyro, accel, quaternion triples
                assert_eq!(burst.len(), 4 * 3 * RECORD, "wakeup {k}");
                assert_eq!(burst.chunks(RECORD).map(|r| r[0] >> 3).collect::<Vec<_>>(), [1u8, 2, 0x13].repeat(4));
                assert_eq!(samples.len(), 4);
            }
            let q = unit(quat).unwrap();
            let q = if q[0] < 0.0 { q.map(|v| -v) } else { q };
            for (got_g, got_a, got_q) in &samples {
                for i in 0..3 {
                    assert!((f64::from(got_g[i]) - gyro[i]).abs() < 2e-4, "wakeup {k}: gyro {got_g:?} vs {gyro:?}");
                    assert!((f64::from(got_a[i]) - accel[i]).abs() < 7e-4, "wakeup {k}: accel {got_a:?} vs {accel:?}");
                }
                for i in 0..4 {
                    assert!((f64::from(got_q[i]) - q[i]).abs() < 2e-3, "wakeup {k}: quaternion {got_q:?} vs {q:?}");
                }
            }
            seen += samples.len();
        }
        assert!(seen >= 39 * 4, "{seen} samples");
    }

    /// FIFO_DATA_OUT_Z_H wraps to FIFO_DATA_OUT_TAG: one burst reads consecutive words, and
    /// reads past the last word return the empty tag.
    #[test]
    fn a_burst_reads_word_after_word_then_empty_words() {
        let mut d = Lsm6dsv::default();
        wr(&mut d, 0x10, &[0x05, 0x05]); // 60 Hz
        wr(&mut d, 0x09, &[0x55, 0x06]); // batch both at 60 Hz, continuous
        d.sample(20_000_000, [0.1, 0.2, 0.3], [0.0, 0.0, G], 25.0); // one slot, at 16.7 ms
        assert_eq!(d.fifo_level(), 2);
        let burst = rd(&mut d, 0x78, 21);
        assert_eq!(burst[0] >> 3, 0x01);
        assert_eq!(i16s(&burst[1..7]), [0.1, 0.2, 0.3].map(|v: f64| (v / gyro_lsb(0)).round() as i16));
        assert_eq!(burst[7] >> 3, 0x02);
        assert_eq!(i16s(&burst[8..14]), [0, 0, (1000.0 / 0.061f64).round() as i16]);
        assert_eq!(&burst[14..], [0; 7], "the empty tag");
        assert_eq!(rd(&mut d, 0x1b, 2), [0, 0]);
    }

    fn status2(d: &mut Lsm6dsv) -> u8 {
        rd(d, 0x1c, 1)[0]
    }

    /// Words batched from a gyroscope x rate that steps by 1 mrad/s each ms.
    fn ramp(d: &mut Lsm6dsv, from_ms: u64, to_ms: u64) {
        for ms in from_ms..=to_ms {
            d.sample(ms * 1_000_000, [ms as f64 * 1e-3, 0.0, 0.0], [0.0; 3], 25.0);
        }
    }

    fn word_x(word: &[u8]) -> f64 {
        f64::from(i16::from_le_bytes([word[1], word[2]])) * gyro_lsb(0)
    }

    #[test]
    fn continuous_mode_keeps_the_newest_256_words_and_flags_the_overrun() {
        let mut d = Lsm6dsv::default();
        wr(&mut d, 0x11, &[0x09]); // gyroscope 960 Hz
        wr(&mut d, 0x09, &[0x90, 0x06]); // batched at 960 Hz, continuous
        ramp(&mut d, 1, 200);
        assert!(d.fifo_level() < FIFO_WORDS);
        assert_eq!(status2(&mut d) & (FIFO_OVR_IA | FIFO_OVR_LATCHED | FIFO_FULL_IA), 0);
        ramp(&mut d, 201, 400); // 384 words batched
        assert_eq!(rd(&mut d, 0x1b, 2), [0x00, 0x01 | FIFO_OVR_IA | FIFO_FULL_IA | FIFO_OVR_LATCHED], "256 words, overrun");
        assert_eq!(status2(&mut d) & (FIFO_OVR_IA | FIFO_OVR_LATCHED), FIFO_OVR_IA, "the latched flag clears on reading");
        // the oldest kept is word 384 - 256 = 128, batched at 134.4 ms by the 135 ms sample
        let first = rd(&mut d, 0x78, 7);
        assert!((word_x(&first) - 0.135).abs() < 1.5e-3, "{}", word_x(&first));
        assert_eq!(status2(&mut d) & FIFO_OVR_IA, 0, "reading a word clears the overrun");
        let rest = rd(&mut d, 0x78, 255 * 7);
        assert!((word_x(&rest[254 * 7..]) - 0.400).abs() < 1.5e-3);
        assert!(rest.chunks(7).all(|w| w[0] >> 3 == 0x01));
    }

    #[test]
    fn fifo_mode_stops_when_full_until_the_mode_is_written() {
        let mut d = Lsm6dsv::default();
        wr(&mut d, 0x11, &[0x09]);
        wr(&mut d, 0x09, &[0x90, 0x01]); // FIFO mode
        ramp(&mut d, 1, 260);
        assert_eq!(d.fifo_level(), 249);
        assert_eq!(status2(&mut d) & FIFO_FULL_IA, 0);
        ramp(&mut d, 261, 266); // word 254 at 265.6 ms; the 256th comes at 266.7 ms
        assert_eq!(d.fifo_level(), 255);
        assert_eq!(status2(&mut d) & FIFO_FULL_IA, FIFO_FULL_IA, "full at the next write");
        ramp(&mut d, 267, 400);
        assert_eq!(rd(&mut d, 0x1b, 2), [0x00, 0x01 | FIFO_FULL_IA], "256 words, no overrun");
        // the first 256 were kept
        assert!(word_x(&rd(&mut d, 0x78, 7)) < 2.5e-3);
        rd(&mut d, 0x78, 9 * 7);
        ramp(&mut d, 401, 500);
        assert_eq!(d.fifo_level(), 246, "stopped");
        wr(&mut d, 0x0a, &[0x00]); // bypass empties it
        assert_eq!(rd(&mut d, 0x1b, 2), [0, 0]);
        wr(&mut d, 0x0a, &[0x01]);
        ramp(&mut d, 501, 510); // ticks of 1.04 ms from 501.0 to 509.4 ms
        assert_eq!(d.fifo_level(), 9, "collecting again");
        assert!((word_x(&rd(&mut d, 0x78, 7)) - 0.502).abs() < 1.5e-3);
    }

    #[test]
    fn watermark_and_stop_on_watermark() {
        let mut d = Lsm6dsv::default();
        wr(&mut d, 0x07, &[10]); // WTM
        wr(&mut d, 0x11, &[0x09]);
        wr(&mut d, 0x09, &[0x90, 0x06]);
        ramp(&mut d, 1, 9);
        assert_eq!(d.fifo_level(), 8);
        assert_eq!(status2(&mut d) & FIFO_WTM_IA, 0);
        ramp(&mut d, 10, 11);
        assert_eq!(d.fifo_level(), 10);
        assert_eq!(status2(&mut d) & FIFO_WTM_IA, FIFO_WTM_IA);
        wr(&mut d, 0x08, &[STOP_ON_WTM]);
        ramp(&mut d, 12, 50);
        assert_eq!(d.fifo_level(), 10, "the depth is the watermark");
        assert_eq!(status2(&mut d) & (FIFO_OVR_LATCHED | FIFO_FULL_IA), FIFO_OVR_LATCHED | FIFO_FULL_IA);
        assert!((word_x(&rd(&mut d, 0x78, 7)) - 0.041).abs() < 1.5e-3, "the newest ten");
    }

    /// Timestamp, gyroscope, accelerometer, temperature in one slot; the BDR counter.
    #[test]
    fn a_slot_with_every_word_and_the_bdr_counter() {
        let mut d = Lsm6dsv::default();
        wr(&mut d, 0x0b, &[0x20, 3]); // count gyroscope words, threshold 3
        wr(&mut d, 0x10, &[0x05, 0x06]); // accelerometer 60 Hz, gyroscope 120 Hz
        wr(&mut d, 0x50, &[TIMESTAMP_EN]);
        wr(&mut d, 0x09, &[0x65, 0b0111_0110]); // gyro 120, accel 60; timestamp every slot, temperature 60 Hz, continuous
        d.sample(17_000_000, [0.0; 3], [0.0, 0.0, G], 27.0); // slots at 8.3 and 16.7 ms
        assert_eq!(status2(&mut d) & COUNTER_BDR_IA, 0, "two gyroscope words");
        d.sample(26_000_000, [0.0; 3], [0.0, 0.0, G], 27.0); // and 25 ms
        assert_eq!(status2(&mut d) & COUNTER_BDR_IA, COUNTER_BDR_IA, "the third");
        assert_eq!(status2(&mut d) & COUNTER_BDR_IA, 0, "cleared by reading");
        let n = d.fifo_level();
        let words = rd(&mut d, 0x78, n * 7);
        let tags: Vec<(u8, u8)> = words.chunks(7).map(|w| (w[0] >> 3, (w[0] >> 1) & 3)).collect();
        // the first slot has no temperature yet (its first tick is the second slot's)
        assert_eq!(tags, [(4, 0), (1, 0), (4, 1), (1, 1), (2, 1), (3, 1), (4, 2), (1, 2)]);
        let ts = &words[2 * 7..3 * 7];
        assert_eq!(u32::from_le_bytes(ts[1..5].try_into().unwrap()), 666, "16.67 ms in 25 µs");
        assert_eq!(ts[6], 0x65, "BDR_GY:BDR_XL");
        assert_eq!(&words[5 * 7 + 1..6 * 7], [0, 2, 0, 0, 0, 0], "27 °C");
    }

    fn sflp_on(d: &mut Lsm6dsv, odr: u8) {
        wr(d, 0x01, &[0x80]);
        wr(d, 0x04, &[SFLP_GAME]);
        wr(d, 0x44, &[SFLP_GAME]);
        wr(d, 0x5e, &[0x43 | odr << 3]);
        wr(d, 0x01, &[0x00]);
    }

    /// A long gap in one step ends where many small steps do: same words, same flags.
    #[test]
    fn a_long_gap_batches_as_small_steps_do() {
        let setup = |d: &mut Lsm6dsv| {
            wr(d, 0x0b, &[0x20 | 0x01, 0x2d]); // count gyroscope words, threshold 301
            wr(d, 0x10, &[0x08, 0x0c]); // accelerometer 480 Hz, gyroscope 7.68 kHz
            wr(d, 0x50, &[TIMESTAMP_EN]);
            wr(d, 0x09, &[0xb7, 0b1010_0110]); // gyro 3.84 kHz, accel 240 Hz; timestamp every 8 slots, temperature 15 Hz
            sflp_on(d, 3);
            d.sample_with_orientation(1_000_000, [0.1, 0.2, 0.3], [0.0, 1.0, 9.7], 30.0, [0.9, 0.1, -0.3, 0.2]);
        };
        let (mut a, mut b) = (Lsm6dsv::default(), Lsm6dsv::default());
        setup(&mut a);
        setup(&mut b);
        let end = 7_345_678_901;
        // the one step does jump (and the small ones never do)
        let (start, target) = (a.fifo_tick, a.ticks_at(end));
        let mut probe = Lsm6dsv::default();
        setup(&mut probe);
        probe.now_ns = end;
        probe.skip_ahead(&probe.batch().unwrap(), target);
        assert!(probe.fifo_tick - start > (target - start) * 9 / 10, "jumped {} of {}", probe.fifo_tick - start, target - start);
        a.clock(end);
        let mut t = 1_000_000;
        while t < end {
            t = (t + 700_001).min(end);
            b.clock(t);
        }
        assert_eq!(a.fifo_level(), FIFO_WORDS);
        assert_eq!((a.fifo_slots, a.bdr_count, a.bdr_ia), (b.fifo_slots, b.bdr_count, b.bdr_ia));
        assert_eq!(rd(&mut a, 0x1b, 2), rd(&mut b, 0x1b, 2));
        assert_eq!(rd(&mut a, 0x78, 300 * 7), rd(&mut b, 0x78, 300 * 7));
    }

    /// Without an orientation from outside, the model's own: level from the accelerometer, then
    /// the rate integrated.
    #[test]
    fn sample_alone_derives_the_orientation() {
        let mut d = Lsm6dsv::default();
        wr(&mut d, 0x10, &[0x06, 0x06]);
        wr(&mut d, 0x09, &[0x00, 0x06]); // nothing but the SFLP batched
        sflp_on(&mut d, 2);
        let up_y = [0.0, G, 0.0]; // the chip's +y up, as on the beta's face board
        let mut t = 0;
        for _ in 0..500 {
            t += 1_000_000;
            d.sample(t, [0.0; 3], up_y, 25.0);
        }
        let r = std::f64::consts::FRAC_1_SQRT_2;
        let level = [r, r, 0.0, 0.0];
        assert!(d.quat.iter().zip(level).all(|(a, b)| (a - b).abs() < 1e-9), "{:?}", d.quat);
        // the words: x, y, z of it
        let n = d.fifo_level();
        assert_eq!(n, 30, "60 Hz for 0.5 s");
        let words = rd(&mut d, 0x78, n * 7);
        assert_eq!(words[0] >> 3, 0x13);
        assert_eq!(&words[1..7], [half(r).to_le_bytes(), [0, 0], [0, 0]].concat());
        // a turn about the chip's y (the world's up) at 1 rad/s for 1 s: yaw only
        for _ in 0..1000 {
            t += 1_000_000;
            d.sample(t, [0.0, 1.0, 0.0], up_y, 25.0);
        }
        let (s, c) = 0.5f64.sin_cos();
        let want = qmul(level, [c, 0.0, s, 0.0]);
        assert!(d.quat.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-6), "{:?} vs {want:?}", d.quat);
        // a wrong tilt is pulled back to the accelerometer's up
        d.sample_with_orientation(t, [0.0; 3], up_y, 25.0, [1.0, 0.0, 0.0, 0.0]);
        for _ in 0..8000 {
            t += 1_000_000;
            d.sample(t, [0.0; 3], up_y, 25.0);
        }
        let [w, x, y, z] = d.quat;
        let up = [2.0 * (x * z - w * y), 2.0 * (y * z + w * x), w * w - x * x - y * y + z * z];
        assert!((up[1] - 1.0).abs() < 1e-3, "world up in the chip's axes: {up:?}");
    }

    /// The embedded-functions bank is a bank of its own; SW_RESET leaves it, SW_POR resets it.
    #[test]
    fn the_embedded_bank_is_separate() {
        let mut d = Lsm6dsv::default();
        wr(&mut d, 0x5e, &[0x11]); // MD1_CFG in the main bank
        wr(&mut d, 0x01, &[0x80]);
        assert_eq!(rd(&mut d, 0x01, 2), [0x80, 0x01], "FUNC_CFG_ACCESS, then PAGE_SEL");
        assert_eq!(rd(&mut d, 0x5e, 1), [0x5b]);
        wr(&mut d, 0x5e, &[0x53]);
        wr(&mut d, 0x01, &[0x00]);
        assert_eq!(rd(&mut d, 0x5e, 1), [0x11]);
        wr(&mut d, 0x12, &[0x01]); // SW_RESET
        assert_eq!(rd(&mut d, 0x5e, 1), [0x00]);
        wr(&mut d, 0x01, &[0x80]);
        assert_eq!(rd(&mut d, 0x5e, 1), [0x53], "kept over SW_RESET");
        wr(&mut d, 0x01, &[SW_POR]);
        assert_eq!(rd(&mut d, 0x01, 1), [0x00], "SW_POR self-clears, back to the main bank");
        wr(&mut d, 0x01, &[0x80]);
        assert_eq!(rd(&mut d, 0x5e, 1), [0x5b], "reset by SW_POR");
    }

    #[test]
    fn half_floats() {
        assert_eq!(half(1.0), 0x3c00);
        assert_eq!(half(-1.0), 0xbc00);
        assert_eq!(half(0.5), 0x3800);
        assert_eq!(half(0.0), 0x0000);
        assert_eq!(half(-0.0), 0x8000);
        assert_eq!(half(5.96e-8), 0x0001, "the smallest subnormal");
        assert_eq!(half(2.0e-8), 0x0000);
        assert_eq!(half(1e6), 0x7c00);
        assert_eq!(half(1.0 + 1.5 / 2048.0), 0x3c01, "to nearest");
        assert_eq!(half(1.0 + 1.0 / 2048.0), 0x3c00, "a tie to even");
        assert_eq!(half(1.0 + 3.0 / 2048.0), 0x3c02, "a tie to even, up");
        for v in [0.7231, 0.0022, -0.0016, 0.33, -0.999] {
            let back = f64::from(f16_to_f32(half(v)));
            assert!((back - v).abs() <= v.abs() * 2f64.powi(-11) + 1e-7, "{v} -> {back}");
        }
    }
}
