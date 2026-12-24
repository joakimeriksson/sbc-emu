//! The RK3566's camera ISP (`rkisp`, ISP v2.1, `rockchip,rk3568-rkisp`) as the BSP's driver uses
//! it for one sensor on the CSI-2 D-PHY: its main path, which scales the picture and writes it to
//! memory through the ISP's IOMMU (`rkisp_mmu`, the 256 bytes at +0x1a00 inside the ISP's window).
//!
//! A register file that reads back what was written (the driver, with one virtual ISP, does every
//! set and clear of bits as a hardware read-modify-write), with the hardware's own behaviour where
//! the driver depends on it:
//!
//! - the three interrupt blocks (ISP, ISP3A, MI): MIS = RIS & IMSC, ICR clears, ISR sets;
//! - the MI's double buffering: MI_WR_INIT's soft update and every frame end copy the `*_INIT`
//!   addresses, sizes and offsets into the `*_SHD` registers, and MI_CTRL into MI_CTRL_SHD; the
//!   frame is written at the shadow addresses (the buffer the driver completes at that frame end);
//! - the frames: while the ISP is enabled, the main path's output is on and the sensor streams, a
//!   frame starts every sensor frame period (V_START), and ends (the picture written, FRAME, the MI
//!   latch, MP_FRAME) before the next one starts, so the driver numbers and stamps each buffer as
//!   the hardware's would be. The CSI receiver's error registers read 0 (its interrupt never
//!   rises).
//!
//! The sensor: what the camera feed holds (duck-sim's render of the head camera) is the scene, in
//! sRGB. The sensor sees it in linear light, scaled by its exposure and gain (`brightness`, 1.0 at
//! the nominal exposure), with the GC2093's own colour response under daylight: its raw red and
//! blue are the scene's divided by the D65 white-balance gains its IQ file calibrates
//! (`gc2093_SIDB205300385-VA_default.json`, `wb_v21` light source D65: R 1.5723, B 1.697).
//!
//! The 3A statistics, measured on that raw signal at each frame end, for the blocks rkaiq enables
//! (each block's CTRL bit 0), and written where the driver reads them in DDR mode: the buffer at
//! MI_SWS_3A_WR_BASE (through the ISP's IOMMU) while CTRL_SWS_CFG's SW_3A_DDR_WRITE_EN is set,
//! with the blocks' ISP3A_RIS bits and their CTRL's MEAS_DONE (bit 31, written back to clear):
//!
//! - RAWAE big 1-3 and lite: block means on the programmed grid (1, 5 or 15 a side; offset and
//!   block size from the block's registers), G in 12 bits and R, B in 10, packed as the driver
//!   unpacks them;
//! - RAWHIST big 1-3 and lite: a 256-bin histogram of the raw luma, one count per sampled pixel;
//! - RAWAWB: the 15x15 block means (`ramdata`) and the luma histogram, with no white points
//!   claimed for any light source, so rkaiq's AWB keeps its gains (the picture below does not use
//!   them anyway).
//!
//! The picture, from an idealised ISP: white balance, colour correction and gamma undo the
//! sensor's response exactly, so the output is the scene, brightened or darkened in linear light by
//! the exposure (sRGB gamma), then converted to YCbCr by the colour-space matrix rkaiq programs
//! (ISP_CC_COEFF_0..8 and ISP_CTRL's full-range bits; BT.601 when unprogrammed), scaled to the main
//! path's output size (from the resizer factors and the crop or ISP output window), in the format
//! MI_CTRL names (UYVY, semi-planar NV12/NV16, or planar). With no feed, a test pattern.
use crate::camera_feed::{Feed, Picture as Rgb};
use crate::rk_iommu::RkIommu;
use std::sync::Arc;

pub const BASE: u64 = 0xfdff_0000;
pub const SIZE: u64 = 0x1_0000;
pub const MMU: u64 = BASE + 0x1a00;
pub const MMU_SIZE: u64 = 0x100;
pub const MIPI_IRQ: usize = 32 + 57;
pub const MI_IRQ: usize = 32 + 58;
pub const MMU_IRQ: usize = 32 + 59;
pub const ISP_IRQ: usize = 32 + 60;
/// The largest picture the model draws (the main path's output, and the crop and ISP sizes it
/// scales from): 4096 x 3072, past anything the RK3566's 8-megapixel ISP puts out. The sizes come
/// from the guest's registers, so they are bounded before anything is allocated from them.
const MAX_W: usize = 4096;
const MAX_H: usize = 3072;

const ISP_CTRL: u64 = 0x400;
const ISP_OUT_H_SIZE: u64 = 0x59c;
const ISP_OUT_V_SIZE: u64 = 0x5a0;
const ISP_IMSC: u64 = 0x5bc;
const ISP_RIS: u64 = 0x5c0;
const ISP_MIS: u64 = 0x5c4;
const ISP_ICR: u64 = 0x5c8;
const ISP_ISR: u64 = 0x5cc;
const ISP3A_IMSC: u64 = 0x5d0;
const ISP3A_RIS: u64 = 0x5d4;
const ISP3A_MIS: u64 = 0x5d8;
const ISP3A_ICR: u64 = 0x5dc;
const ISP_DEBUG2: u64 = 0x64c;
const MRSZ_CTRL: u64 = 0xc00;
const MRSZ_SCALE_HY: u64 = 0xc04;
const MRSZ_SCALE_VY: u64 = 0xc10;
const DUAL_CROP_CTRL: u64 = 0x880;
const DUAL_CROP_M_H_OFFS: u64 = 0x884;
const DUAL_CROP_M_V_OFFS: u64 = 0x888;
const DUAL_CROP_M_H_SIZE: u64 = 0x88c;
const DUAL_CROP_M_V_SIZE: u64 = 0x890;
const MI_CTRL: u64 = 0x1400;
const MI_WR_INIT: u64 = 0x1404;
const MI_MP_Y_BASE_AD_INIT: u64 = 0x1408;
const MI_MP_Y_SIZE_INIT: u64 = 0x140c;
const MI_MP_Y_OFFS_CNT_INIT: u64 = 0x1410;
const MI_MP_CB_BASE_AD_INIT: u64 = 0x141c;
const MI_MP_CB_SIZE_INIT: u64 = 0x1420;
const MI_MP_CB_OFFS_CNT_INIT: u64 = 0x1424;
const MI_MP_CR_BASE_AD_INIT: u64 = 0x142c;
const MI_MP_CR_SIZE_INIT: u64 = 0x1430;
const MI_MP_CR_OFFS_CNT_INIT: u64 = 0x1434;
const MI_CTRL_SHD: u64 = 0x1474;
const MI_MP_Y_BASE_AD_SHD: u64 = 0x1478;
const MI_MP_Y_SIZE_SHD: u64 = 0x147c;
const MI_MP_Y_OFFS_CNT_SHD: u64 = 0x1480;
const MI_MP_CB_BASE_AD_SHD: u64 = 0x1488;
const MI_MP_CB_SIZE_SHD: u64 = 0x148c;
const MI_MP_CB_OFFS_CNT_SHD: u64 = 0x1490;
const MI_MP_CR_BASE_AD_SHD: u64 = 0x1494;
const MI_MP_CR_SIZE_SHD: u64 = 0x1498;
const MI_MP_CR_OFFS_CNT_SHD: u64 = 0x149c;
const MI_IMSC: u64 = 0x14f8;
const MI_RIS: u64 = 0x14fc;
const MI_MIS: u64 = 0x1500;
const MI_ICR: u64 = 0x1504;
const MI_ISR: u64 = 0x1508;
const MI_XTD_FORMAT_CTRL: u64 = 0x1548;
const CSI2RX_ERR_FIRST: u64 = 0x1c20;
const CTRL_SWS_CFG: u64 = 0x1c;
const SW_3A_DDR_WRITE_EN: u32 = 1 << 24;
const ISP_CC_COEFF_0: u64 = 0x570;
const CSM_Y_FULL: u32 = 1 << 13;
const CSM_C_FULL: u32 = 1 << 14;
const CGC_YUV_LIMIT: u32 = 1 << 28;
const MI_SWS_3A_WR_BASE: u64 = 0x197c;
/// the 3A blocks: (CTRL register, ISP3A_RIS bit, offset of its result in the DDR buffer)
const RAWAE_BIG: [(u64, u32, u32); 3] = [(0x4400, 1 << 0, 0x0000), (0x4600, 1 << 2, 0x0390), (0x4700, 1 << 3, 0x0720)];
const RAWAE_LITE: (u64, u32, u32) = (0x4500, 1 << 1, 0x0ab0);
const RAWHIST_BIG: [(u64, u32, u32); 3] = [(0x4800, 1 << 4, 0x0c00), (0x4a00, 1 << 6, 0x1400), (0x4b00, 1 << 7, 0x1800)];
const RAWHIST_LITE: (u64, u32, u32) = (0x4900, 1 << 5, 0x1000);
const RAWAWB: (u64, u32, u32) = (0x5000, 1 << 11, 0x2000);
const MEAS_DONE: u32 = 1 << 31;
/// the GC2093's raw response to a white surface under D65, relative to green (its IQ file's D65
/// white-balance gains, inverted)
const SENSOR_RESPONSE: [f32; 3] = [1.0 / 1.5723, 1.0, 1.0 / 1.697];
const CSI2RX_ERR_LAST: u64 = 0x1c2c;

const ISP_FRAME: u32 = 1 << 1;
const ISP_V_START: u32 = 1 << 6;
const MI_MP_FRAME: u32 = 1 << 0;
const MP_ENABLE: u32 = 1 << 0;
const RAW_ENABLE: u32 = 1 << 3;
const SP_ENABLE: u32 = 1 << 1;

/// What the sensor tells the ISP: whether it streams, and its frame period and exposure.
#[derive(Clone, Copy, Debug)]
pub struct SensorState {
    pub streaming: bool,
    pub period_ns: u64,
    /// exposure x gain relative to the nominal (1.0: the feed as rendered)
    pub brightness: f32,
}

#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub frames: u64,
    pub dropped: u64,
    pub last: String,
    pub measured: u64,
    pub ddr_writes: u64,
    pub ae_ctrl: [u32; 4],
}

/// A colour-space matrix: coefficients in 1/128, the offsets added to the hardware's (Y from 0,
/// chroma from 128), and whether the output is clipped to the limited range.
struct Csm {
    coeff: [i32; 9],
    y_off: i32,
    c_off: i32,
    limit: bool,
}

impl Csm {
    /// The reference `ToneCsm` is checked against.
    #[cfg(test)]
    fn apply(&self, r: i32, g: i32, b: i32) -> (u8, u8, u8) {
        let k = &self.coeff;
        let (lo_y, hi_y, lo_c, hi_c) = if self.limit { (16, 235, 16, 240) } else { (0, 255, 0, 255) };
        let y = ((k[0] * r + k[1] * g + k[2] * b + 64) >> 7) + self.y_off;
        let cb = ((k[3] * r + k[4] * g + k[5] * b + 64) >> 7) + 128 + self.c_off;
        let cr = ((k[6] * r + k[7] * g + k[8] * b + 64) >> 7) + 128 + self.c_off;
        (y.clamp(lo_y, hi_y) as u8, cb.clamp(lo_c, hi_c) as u8, cr.clamp(lo_c, hi_c) as u8)
    }
}

/// The tone curve and the colour-space matrix folded into one table per (output, input channel):
/// the same numbers as `Csm::apply` on the toned values, in nine lookups and no multiplies.
struct ToneCsm {
    t: [[i32; 256]; 9],
    y_off: i32,
    c_off: i32,
    range: (i32, i32, i32, i32),
}

impl ToneCsm {
    fn new(tone: &[i32; 256], csm: &Csm) -> Self {
        let t = std::array::from_fn(|j| std::array::from_fn(|v| csm.coeff[j] * tone[v]));
        let range = if csm.limit { (16, 235, 16, 240) } else { (0, 255, 0, 255) };
        Self { t, y_off: csm.y_off, c_off: 128 + csm.c_off, range }
    }
    #[inline]
    fn apply(&self, r: u8, g: u8, b: u8) -> (u8, u8, u8) {
        let (r, g, b, t) = (r as usize, g as usize, b as usize, &self.t);
        let (lo_y, hi_y, lo_c, hi_c) = self.range;
        let y = ((t[0][r] + t[1][g] + t[2][b] + 64) >> 7) + self.y_off;
        let cb = ((t[3][r] + t[4][g] + t[5][b] + 64) >> 7) + self.c_off;
        let cr = ((t[6][r] + t[7][g] + t[8][b] + 64) >> 7) + self.c_off;
        (y.clamp(lo_y, hi_y) as u8, cb.clamp(lo_c, hi_c) as u8, cr.clamp(lo_c, hi_c) as u8)
    }
}

fn srgb_to_linear(v: f32) -> f32 {
    if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
}

fn linear_to_srgb(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

pub struct Rkisp {
    regs: Vec<u32>,
    pub mmu: RkIommu,
    /// when the frame in flight ends, and when the next one may start
    frame_end: Option<u64>,
    next_start: u64,
    feed: Option<Feed>,
    pub stats: Stats,
    pattern_seq: u32,
}

impl Rkisp {
    pub fn new(feed: Option<Feed>) -> Self {
        Self { regs: vec![0; (SIZE / 4) as usize], mmu: RkIommu::new(1), frame_end: None, next_start: 0, feed, stats: Stats::default(), pattern_seq: 0 }
    }

    pub fn contains(addr: u64) -> bool {
        (BASE..BASE + SIZE).contains(&addr)
    }

    pub fn set_feed(&mut self, feed: Feed) {
        self.feed = Some(feed);
    }

    fn r(&self, off: u64) -> u32 {
        self.regs[(off / 4) as usize]
    }
    fn set(&mut self, off: u64, v: u32) {
        self.regs[(off / 4) as usize] = v;
    }

    pub fn read(&mut self, addr: u64) -> u32 {
        let off = (addr - BASE) & !3;
        match off {
            o if (0x1a00..0x1b00).contains(&o) => self.mmu.read(0, o - 0x1a00),
            ISP_MIS => self.r(ISP_RIS) & self.r(ISP_IMSC),
            ISP3A_MIS => self.r(ISP3A_RIS) & self.r(ISP3A_IMSC),
            MI_MIS => self.r(MI_RIS) & self.r(MI_IMSC),
            MI_WR_INIT | ISP_ICR | ISP3A_ICR | MI_ICR => 0,
            ISP_DEBUG2 => 0,
            o if (CSI2RX_ERR_FIRST..=CSI2RX_ERR_LAST).contains(&o) => 0,
            o => self.r(o),
        }
    }

    pub fn write(&mut self, addr: u64, v: u32) {
        let off = (addr - BASE) & !3;
        match off {
            o if (0x1a00..0x1b00).contains(&o) => self.mmu.write(0, o - 0x1a00, v),
            0x14 => {
                // VI_IRCL: the soft reset strobe, which the driver follows with a full
                // reprogramming; the interrupt state is what must not survive it
                if v & 0xffff == 0xffff {
                    for o in [ISP_RIS, ISP3A_RIS, MI_RIS] {
                        self.set(o, 0);
                    }
                    self.frame_end = None;
                }
            }
            ISP_RIS | ISP3A_RIS | MI_RIS | ISP_MIS | ISP3A_MIS | MI_MIS | MI_CTRL_SHD => {}
            o if (MI_MP_Y_BASE_AD_SHD..=MI_MP_CR_OFFS_CNT_SHD).contains(&o) => {}
            ISP_ICR => self.set(ISP_RIS, self.r(ISP_RIS) & !v),
            ISP3A_ICR => self.set(ISP3A_RIS, self.r(ISP3A_RIS) & !v),
            MI_ICR => self.set(MI_RIS, self.r(MI_RIS) & !v),
            ISP_ISR => self.set(ISP_RIS, self.r(ISP_RIS) | v),
            MI_ISR => self.set(MI_RIS, self.r(MI_RIS) | v),
            MI_WR_INIT => {
                if v & (1 << 4) != 0 {
                    self.latch();
                }
            }
            // a 3A block's CTRL: MEAS_DONE written back clears it (bit 31 is also the write-protect
            // release the driver clears on every configuration write)
            o if Self::meas_ctrl(o) => self.set(o, (v & !MEAS_DONE) | (self.r(o) & MEAS_DONE & !v)),
            o => self.set(o, v),
        }
    }

    /// The MI's `*_INIT` registers into its shadows.
    fn latch(&mut self) {
        for (init, shd) in [
            (MI_MP_Y_BASE_AD_INIT, MI_MP_Y_BASE_AD_SHD), (MI_MP_Y_SIZE_INIT, MI_MP_Y_SIZE_SHD), (MI_MP_Y_OFFS_CNT_INIT, MI_MP_Y_OFFS_CNT_SHD),
            (MI_MP_CB_BASE_AD_INIT, MI_MP_CB_BASE_AD_SHD), (MI_MP_CB_SIZE_INIT, MI_MP_CB_SIZE_SHD), (MI_MP_CB_OFFS_CNT_INIT, MI_MP_CB_OFFS_CNT_SHD),
            (MI_MP_CR_BASE_AD_INIT, MI_MP_CR_BASE_AD_SHD), (MI_MP_CR_SIZE_INIT, MI_MP_CR_SIZE_SHD), (MI_MP_CR_OFFS_CNT_INIT, MI_MP_CR_OFFS_CNT_SHD),
        ] {
            self.set(shd, self.r(init));
        }
        let c = self.r(MI_CTRL);
        let mut shd = 0;
        if c & MP_ENABLE != 0 {
            shd |= 1 | 1 << 16;
        }
        if c & SP_ENABLE != 0 {
            shd |= 1 << 1 | 1 << 17;
        }
        if c & RAW_ENABLE != 0 {
            shd |= 1 << 3 | 1 << 19;
        }
        self.set(MI_CTRL_SHD, shd);
    }

    fn meas_ctrl(off: u64) -> bool {
        RAWAE_BIG.iter().chain(RAWHIST_BIG.iter()).chain([RAWAE_LITE, RAWHIST_LITE, RAWAWB].iter()).any(|b| b.0 == off)
    }

    fn isp_on(&self) -> bool {
        self.r(ISP_CTRL) & 1 != 0
    }
    fn mp_out(&self) -> bool {
        self.r(MI_CTRL_SHD) & (1 << 16) != 0
    }

    pub fn lines(&self) -> [(usize, bool); 4] {
        let isp = self.r(ISP_RIS) & self.r(ISP_IMSC) != 0 || self.r(ISP3A_RIS) & self.r(ISP3A_IMSC) != 0;
        let mi = self.r(MI_RIS) & self.r(MI_IMSC) != 0;
        [(ISP_IRQ, isp), (MI_IRQ, mi), (MIPI_IRQ, false), (MMU_IRQ, self.mmu.irq())]
    }

    /// When the frame generator next has something to do.
    pub fn next_event(&self, sensor: SensorState) -> Option<u64> {
        if let Some(t) = self.frame_end {
            return Some(t);
        }
        (sensor.streaming && self.isp_on() && self.mp_out()).then_some(self.next_start)
    }

    pub fn service(&mut self, now: u64, sensor: SensorState, ram: &mut [u8]) {
        if let Some(end) = self.frame_end {
            if now < end {
                return;
            }
            self.frame_end = None;
            // the picture goes out only while every switch is still on: the driver frees the
            // buffers right after clearing any of them
            let writing = self.isp_on() && self.r(MI_CTRL) & MP_ENABLE != 0 && self.r(MI_IMSC) != 0 && self.mp_out();
            if writing {
                self.write_frame(ram, sensor.brightness);
            } else {
                self.stats.dropped += 1;
            }
            if self.isp_on() {
                self.measure_3a(ram, sensor.brightness);
            }
            self.set(ISP_RIS, self.r(ISP_RIS) | ISP_FRAME);
            if self.r(MI_CTRL) & (1 << 13) != 0 || !writing {
                self.latch();
            }
            self.set(MI_RIS, self.r(MI_RIS) | MI_MP_FRAME);
            return;
        }
        if sensor.streaming && self.isp_on() && self.mp_out() && now >= self.next_start {
            let period = sensor.period_ns.clamp(5_000_000, 1_000_000_000);
            // active video: the frame ends a vertical blank short of the period
            self.frame_end = Some(now + period * 1080 / 1125);
            self.next_start = now.max(self.next_start) + period;
            if self.next_start < now {
                self.next_start = now + period;
            }
            self.set(ISP_RIS, self.r(ISP_RIS) | ISP_V_START);
        }
    }

    /// The main path's output: (width, height, format, Cb/Cr swapped).
    fn geometry(&self) -> (usize, usize, u32, bool) {
        let (in_w, in_h) = if self.r(DUAL_CROP_CTRL) & 3 == 1 {
            (self.r(DUAL_CROP_M_H_SIZE), self.r(DUAL_CROP_M_V_SIZE))
        } else {
            (self.r(ISP_OUT_H_SIZE), self.r(ISP_OUT_V_SIZE))
        };
        let (in_w, in_h) = (in_w.max(1), in_h.max(1));
        let ctrl = self.r(MRSZ_CTRL);
        // in u64 and at least 1: a guest's scale and size can make the result pass 32 bits
        let size = |input: u32, scale: u32, down: bool, up: bool| -> u64 {
            if down && scale > 1 {
                (u64::from(scale - 1) * u64::from(input - 1)).div_ceil(65536) + 1
            } else if up && scale > 0 {
                u64::from(input - 1) * 65536 / u64::from(scale) + 1
            } else {
                u64::from(input)
            }
        };
        let w = size(in_w, self.r(MRSZ_SCALE_HY), ctrl & 1 != 0, ctrl & (1 << 4) != 0);
        let h = size(in_h, self.r(MRSZ_SCALE_VY), ctrl & (1 << 2) != 0, ctrl & (1 << 6) != 0);
        let fmt = (self.r(MI_CTRL) >> 22) & 3;
        // the guest's registers set the size: bounded before narrowing, so a bad value can't ask
        // for gigabytes or wrap to 0
        (w.min(MAX_W as u64) as usize, h.min(MAX_H as u64) as usize, fmt, self.r(MI_XTD_FORMAT_CTRL) & 1 != 0)
    }

    fn source(&mut self) -> Arc<Rgb> {
        if let Some(p) = self.feed.as_ref().and_then(|f| f.lock().ok().and_then(|g| g.clone())) {
            return p;
        }
        // a test pattern: colour bars with a moving band
        let (w, h) = (320usize, 180usize);
        self.pattern_seq = self.pattern_seq.wrapping_add(1);
        let bars: [[u8; 3]; 7] = [[192, 192, 192], [192, 192, 0], [0, 192, 192], [0, 192, 0], [192, 0, 192], [192, 0, 0], [0, 0, 192]];
        let mut rgb = vec![0u8; w * h * 3];
        let band = (self.pattern_seq as usize * 2) % h;
        for y in 0..h {
            for x in 0..w {
                let c = if y.abs_diff(band) < 6 { [235, 235, 235] } else { bars[x * 7 / w] };
                rgb[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&c);
            }
        }
        Arc::new(Rgb { w, h, rgb, seq: self.pattern_seq })
    }

    fn write_frame(&mut self, ram: &mut [u8], brightness: f32) {
        let (w, h, fmt, swap) = self.geometry();
        let src = self.source();
        // the window of the ISP's output the main path takes (all of it without a crop)
        // (bounded like the output, so the column and row sums below stay within 32 bits)
        let bw = |v: u32| (v as usize).clamp(1, MAX_W);
        let bh = |v: u32| (v as usize).clamp(1, MAX_H);
        let (full_w, full_h) = (bw(self.r(ISP_OUT_H_SIZE)), bh(self.r(ISP_OUT_V_SIZE)));
        let (cx, cy, cw, ch) = if self.r(DUAL_CROP_CTRL) & 3 == 1 {
            ((self.r(DUAL_CROP_M_H_OFFS) as usize).min(MAX_W), (self.r(DUAL_CROP_M_V_OFFS) as usize).min(MAX_H), bw(self.r(DUAL_CROP_M_H_SIZE)), bh(self.r(DUAL_CROP_M_V_SIZE)))
        } else {
            (0, 0, full_w, full_h)
        };
        if w == 0 || h == 0 || src.w == 0 || src.h == 0 {
            return;
        }
        let y_size = self.r(MI_MP_Y_SIZE_SHD) as usize;
        let cb_size = self.r(MI_MP_CB_SIZE_SHD) as usize;
        let tc = ToneCsm::new(&Self::tone_curve(brightness), &self.csm());
        // the source scaled to w x h (nearest), as Y, Cb, Cr at full resolution; the column each
        // output pixel takes is worked out once a frame, not per pixel
        let cols: Vec<usize> = (0..w).map(|x| ((cx + x * cw / w) * src.w / full_w).min(src.w - 1) * 3).collect();
        let mut yp = vec![0u8; w * h];
        let mut up = vec![0u8; w * h];
        let mut vp = vec![0u8; w * h];
        for y in 0..h {
            let sy = ((cy + y * ch / h) * src.h / full_h).min(src.h - 1);
            let row = &src.rgb[sy * src.w * 3..(sy + 1) * src.w * 3];
            let (yr, ur, vr) = (&mut yp[y * w..(y + 1) * w], &mut up[y * w..(y + 1) * w], &mut vp[y * w..(y + 1) * w]);
            for (x, &i) in cols.iter().enumerate() {
                let (yy, cb, cr) = tc.apply(row[i], row[i + 1], row[i + 2]);
                yr[x] = yy;
                ur[x] = cb;
                vr[x] = cr;
            }
        }
        let (u, v) = if swap { (&vp, &up) } else { (&up, &vp) };
        let ybase = self.r(MI_MP_Y_BASE_AD_SHD).wrapping_add(self.r(MI_MP_Y_OFFS_CNT_SHD));
        match fmt {
            2 => {
                // UYVY
                // the guest's Y size sets the stride, which only spaces the lines: the line is
                // 2w bytes, plus room for the last pair's four when the width is odd (not written out)
                let stride = if y_size >= h { (y_size / h).max(2 * w) } else { 2 * w };
                let mut line = vec![0u8; 2 * w.next_multiple_of(2)];
                for y in 0..h {
                    for x in (0..w).step_by(2) {
                        let o = 2 * x;
                        let x1 = (x + 1).min(w - 1);
                        line[o] = ((u16::from(u[y * w + x]) + u16::from(u[y * w + x1]) + 1) / 2) as u8;
                        line[o + 1] = yp[y * w + x];
                        line[o + 2] = ((u16::from(v[y * w + x]) + u16::from(v[y * w + x1]) + 1) / 2) as u8;
                        line[o + 3] = yp[y * w + x1];
                    }
                    self.mmu.write_bytes(ram, ybase.wrapping_add((y * stride) as u32), &line[..2 * w]);
                }
            }
            1 => {
                // semi-planar: Y, then CbCr interleaved, 4:2:0 or 4:2:2 by the CbCr plane's size
                let stride = if y_size >= h { (y_size / h).max(w) } else { w };
                for y in 0..h {
                    self.mmu.write_bytes(ram, ybase.wrapping_add((y * stride) as u32), &yp[y * w..(y + 1) * w]);
                }
                let c_rows = if cb_size >= stride * h { h } else { h / 2 };
                let vsub = h / c_rows.max(1);
                let cbase = self.r(MI_MP_CB_BASE_AD_SHD).wrapping_add(self.r(MI_MP_CB_OFFS_CNT_SHD));
                let mut line = vec![0u8; w];
                for cy in 0..c_rows {
                    let y = (cy * vsub).min(h - 1);
                    for x in (0..w).step_by(2) {
                        line[x] = u[y * w + x];
                        if x + 1 < w {
                            line[x + 1] = v[y * w + x];
                        }
                    }
                    self.mmu.write_bytes(ram, cbase.wrapping_add((cy * stride) as u32), &line);
                }
            }
            _ => {
                // planar: Y, Cb, Cr (4:2:0 or 4:2:2 by the Cb plane's size)
                let stride = if y_size >= h { (y_size / h).max(w) } else { w };
                for y in 0..h {
                    self.mmu.write_bytes(ram, ybase.wrapping_add((y * stride) as u32), &yp[y * w..(y + 1) * w]);
                }
                let cw = w / 2;
                let cstride = stride / 2;
                let c_rows = if cb_size >= cstride * h { h } else { h / 2 };
                let vsub = h / c_rows.max(1);
                for (plane, base, off) in [(u, MI_MP_CB_BASE_AD_SHD, MI_MP_CB_OFFS_CNT_SHD), (v, MI_MP_CR_BASE_AD_SHD, MI_MP_CR_OFFS_CNT_SHD)] {
                    let b = self.r(base).wrapping_add(self.r(off));
                    if self.r(base) == 0 {
                        continue;
                    }
                    let mut line = vec![0u8; cw];
                    for cy in 0..c_rows {
                        let y = (cy * vsub).min(h - 1);
                        for x in 0..cw {
                            line[x] = plane[y * w + 2 * x];
                        }
                        self.mmu.write_bytes(ram, b.wrapping_add((cy * cstride) as u32), &line);
                    }
                }
            }
        }
        self.stats.frames += 1;
        self.stats.last = format!("{w}x{h} {} from a {}x{} picture (seq {})", ["planar", "NV12/NV16", "UYVY", "?"][fmt as usize], src.w, src.h, src.seq);
    }

    /// sRGB in, sRGB out: the scene brightened or darkened by `k` in linear light.
    fn tone_curve(k: f32) -> [i32; 256] {
        let k = k.clamp(0.0, 64.0);
        std::array::from_fn(|v| (linear_to_srgb(srgb_to_linear(v as f32 / 255.0) * k) * 255.0 + 0.5) as i32)
    }

    /// The colour-space matrix rkaiq programmed, or BT.601 in the range ISP_CTRL selects.
    fn csm(&self) -> Csm {
        let ctrl = self.r(ISP_CTRL);
        let c0 = self.r(ISP_CC_COEFF_0);
        if c0 & 0x1ff != 0 {
            let coeff: [i32; 9] = std::array::from_fn(|i| {
                let v = (self.r(ISP_CC_COEFF_0 + 4 * i as u64) & 0x1ff) as i32;
                if v & 0x100 != 0 { v - 0x200 } else { v }
            });
            let limit = ctrl & CGC_YUV_LIMIT != 0;
            // the offsets are on top of the hardware's own: chroma is centred on 128 (rkaiq's
            // full-range BT.601 writes y_offset 0, c_offset 0)
            return Csm { coeff, y_off: ((c0 >> 24) & 0x3f) as i32, c_off: i32::from(((c0 >> 16) & 0xff) as u8 as i8), limit };
        }
        if ctrl & (CSM_Y_FULL | CSM_C_FULL) == CSM_Y_FULL | CSM_C_FULL {
            Csm { coeff: [38, 75, 15, -22, -42, 64, 64, -54, -10], y_off: 0, c_off: 0, limit: false }
        } else {
            Csm { coeff: [33, 64, 13, -19, -37, 56, 56, -47, -9], y_off: 16, c_off: 0, limit: true }
        }
    }

    /// The 3A blocks' measurements of this frame, as rkaiq reads them (see the module docs).
    fn measure_3a(&mut self, ram: &mut [u8], brightness: f32) {
        let src = self.source();
        let (isp_w, isp_h) = (self.r(ISP_OUT_H_SIZE).max(1) as usize, self.r(ISP_OUT_V_SIZE).max(1) as usize);
        if src.w == 0 || src.h == 0 {
            return;
        }
        // raw, 12 bits, black level removed, per channel and sRGB code
        let k = brightness.clamp(0.0, 64.0);
        let raw: [[u32; 256]; 3] = std::array::from_fn(|c| std::array::from_fn(|v| (srgb_to_linear(v as f32 / 255.0) * k * SENSOR_RESPONSE[c]).clamp(0.0, 1.0).mul_add(4095.0, 0.5) as u32));
        let sample = |x: usize, y: usize| -> [u32; 3] {
            let sx = (x * src.w / isp_w).min(src.w - 1);
            let sy = (y * src.h / isp_h).min(src.h - 1);
            let i = (sy * src.w + sx) * 3;
            [raw[0][src.rgb[i] as usize], raw[1][src.rgb[i + 1] as usize], raw[2][src.rgb[i + 2] as usize]]
        };
        // the mean of a block of the ISP's frame, from a 4x4 grid of samples
        let mean = |x0: usize, y0: usize, bw: usize, bh: usize| -> [u32; 3] {
            let mut sum = [0u32; 3];
            for j in 0..4 {
                for i in 0..4 {
                    let p = sample((x0 + (2 * i + 1) * bw / 8).min(isp_w - 1), (y0 + (2 * j + 1) * bh / 8).min(isp_h - 1));
                    for c in 0..3 {
                        sum[c] += p[c];
                    }
                }
            }
            sum.map(|s| s / 16)
        };
        let grid = |ctrl: u64, n: usize| -> Vec<[u32; 3]> {
            let offs = self.r(ctrl + 8);
            let size = self.r(ctrl + 4);
            let (mut ox, mut oy) = ((offs & 0x1fff) as usize, ((offs >> 16) & 0x1fff) as usize);
            let (mut bw, mut bh) = ((size & 0x1fff) as usize, ((size >> 16) & 0x1fff) as usize);
            if bw == 0 || bh == 0 || ox + bw * n > isp_w || oy + bh * n > isp_h {
                (ox, oy, bw, bh) = (0, 0, isp_w / n, isp_h / n);
            }
            (0..n * n).map(|b| mean(ox + (b % n) * bw, oy + (b / n) * bh, bw.max(1), bh.max(1))).collect()
        };
        let pack = |m: &[u32; 3]| ((m[0] >> 2) & 0x3ff) << 22 | ((m[2] >> 2) & 0x3ff) << 12 | (m[1] & 0xfff);
        let luma = |p: [u32; 3]| ((p[0] * 77 + p[1] * 150 + p[2] * 29) >> 12).min(255) as usize;
        let ddr = self.r(CTRL_SWS_CFG) & SW_3A_DDR_WRITE_EN != 0;
        let base = self.r(MI_SWS_3A_WR_BASE);
        let mut ris = 0;
        let mut out: Vec<(u32, Vec<u32>)> = Vec::new();
        let mut done: Vec<u64> = Vec::new();
        for &(ctrl, bit, at) in &RAWAE_BIG {
            let c = self.r(ctrl);
            if c & 1 != 0 {
                let n = [1, 5, 15, 15][((c >> 1) & 3) as usize];
                let mut words: Vec<u32> = grid(ctrl, n).iter().map(pack).collect();
                words.resize(225, 0);
                out.push((at, words));
                ris |= bit;
                done.push(ctrl);
            }
        }
        {
            let (ctrl, bit, at) = RAWAE_LITE;
            let c = self.r(ctrl);
            if c & 1 != 0 {
                let n = if c & 2 != 0 { 5 } else { 1 };
                let mut words: Vec<u32> = grid(ctrl, n).iter().map(pack).collect();
                words.resize(25, 0);
                out.push((at, words));
                ris |= bit;
                done.push(ctrl);
            }
        }
        let hist_ctrls: Vec<(u64, u32, u32)> = RAWHIST_BIG.iter().copied().chain([RAWHIST_LITE]).filter(|b| self.r(b.0) & 1 != 0).collect();
        if !hist_ctrls.is_empty() {
            let mut hist = vec![0u32; 256];
            let (step_x, step_y) = (isp_w.div_ceil(160).max(1), isp_h.div_ceil(90).max(1));
            for y in (step_y / 2..isp_h).step_by(step_y) {
                for x in (step_x / 2..isp_w).step_by(step_x) {
                    hist[luma(sample(x, y))] += 1;
                }
            }
            for (ctrl, bit, at) in hist_ctrls {
                out.push((at, hist.clone()));
                ris |= bit;
                done.push(ctrl);
            }
        }
        {
            let (ctrl, bit, at) = RAWAWB;
            let c = self.r(ctrl);
            if c & 1 != 0 {
                // ramdata: per block b (18 bits), g (18), r (18), white-point count (10); then the
                // per-light sums (7 x 0x20 bytes, no white points) and the luma histogram (8 bins)
                let mut words = Vec::with_capacity(0x7f0 / 4 + 4);
                for m in grid(ctrl, 15) {
                    let (r, g, b) = (m[0] & 0x3ffff, m[1] & 0x3ffff, m[2] & 0x3ffff);
                    words.push(b | (g & 0x3fff) << 18);
                    words.push(g >> 14 | r << 4);
                }
                words.resize(0x710 / 4, 0);
                words.resize(0x7f0 / 4, 0);
                let mut yhist = [0u32; 8];
                for m in grid(ctrl, 15) {
                    yhist[luma(m) / 32] += 1;
                }
                for pair in yhist.chunks(2) {
                    words.push(pair[0].min(0xffff) | pair[1].min(0xffff) << 16);
                }
                out.push((at, words));
                ris |= bit;
                done.push(ctrl);
            }
        }
        for ctrl in done {
            self.set(ctrl, self.r(ctrl) | MEAS_DONE);
        }
        if ddr {
            for (at, words) in &out {
                let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                self.mmu.write_bytes(ram, base.wrapping_add(*at), &bytes);
            }
            self.set(CTRL_SWS_CFG, self.r(CTRL_SWS_CFG) & !SW_3A_DDR_WRITE_EN);
            self.stats.ddr_writes += 1;
        }
        let meas_bits = 0xff | 1 << 11;
        self.set(ISP3A_RIS, (self.r(ISP3A_RIS) & !meas_bits) | ris);
        if ris != 0 {
            self.stats.measured += 1;
        }
        self.stats.ae_ctrl = [self.r(RAWAE_BIG[0].0), self.r(RAWAE_LITE.0), self.r(RAWHIST_BIG[0].0), self.r(RAWAWB.0)];
    }

    pub fn report(&self) -> String {
        format!(
            "rkisp: {} frames, {} dropped, {} IOMMU misses, 3A measured {} times ({} into DDR, ctrls {:08x?}); last: {}",
            self.stats.frames, self.stats.dropped, self.mmu.misses, self.stats.measured, self.stats.ddr_writes, self.stats.ae_ctrl, self.stats.last
        )
    }
}

impl emu_core::snap::Snap for Rkisp {
    fn save(&self, w: &mut emu_core::snap::W) {
        for &r in &self.regs {
            w.u32(r);
        }
        w.opt_u64(self.frame_end);
        w.u64(self.next_start);
        self.mmu.save(w);
    }
    fn load(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        for x in &mut self.regs {
            *x = r.u32()?;
        }
        self.frame_end = r.opt_u64()?;
        self.next_start = r.u64()?;
        self.mmu.load(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guest's registers set the picture: an odd UYVY width (the last pair's second pixel
    /// repeats the first, and only `2 * w` bytes a line go out), and sizes no ISP puts out (bounded,
    /// not allocated), draw without a panic.
    #[test]
    fn odd_and_absurd_sizes_draw_without_a_panic() {
        let mut isp = Rkisp::new(None);
        let mut ram = vec![0u8; 4 << 20];
        isp.set(MI_CTRL, 2 << 22); // UYVY
        isp.set(MI_MP_Y_BASE_AD_SHD, 0x1000);
        for (w, h, y_size) in [(7, 4, 0), (7, 4, 15 * 4), (5, 3, 10 * 3)] {
            isp.set(ISP_OUT_H_SIZE, w);
            isp.set(ISP_OUT_V_SIZE, h);
            isp.set(MI_MP_Y_SIZE_SHD, y_size);
            ram.fill(0);
            isp.write_frame(&mut ram, 1.0);
            let stride = if y_size as usize >= h as usize { (y_size / h).max(2 * w) } else { 2 * w } as usize;
            assert!(ram[0x1000..0x1000 + 2 * w as usize].iter().any(|&b| b != 0), "{w}x{h}: the first line");
            assert!(ram[0x1000 + 2 * w as usize..0x1000 + stride].iter().all(|&b| b == 0), "{w}x{h}: only 2w bytes a line");
        }
        isp.set(ISP_OUT_H_SIZE, u32::MAX);
        isp.set(ISP_OUT_V_SIZE, u32::MAX);
        isp.set(MI_MP_Y_SIZE_SHD, 0);
        assert_eq!((isp.geometry().0, isp.geometry().1), (MAX_W, MAX_H));
        isp.write_frame(&mut ram, 1.0);
    }

    /// A guest's downscale that works out at 2^32 - 1 rows (input 0x10002, scale 0xffff0001) is
    /// clamped, not narrowed to 0xffffffff and then 0: no overflow, no division by zero, and with a
    /// one-row picture and a Y size near 4 GB, one 2w-byte line written rather than 4 GB allocated.
    #[test]
    fn a_guest_scale_past_32_bits_is_clamped() {
        let mut isp = Rkisp::new(None);
        isp.set(MRSZ_CTRL, 0b101); // horizontal and vertical downscale
        isp.set(ISP_OUT_H_SIZE, 0x10002);
        isp.set(ISP_OUT_V_SIZE, 0x10002);
        isp.set(MRSZ_SCALE_HY, 0xffff_0001);
        isp.set(MRSZ_SCALE_VY, 0xffff_0001);
        assert_eq!((isp.geometry().0, isp.geometry().1), (MAX_W, MAX_H));

        let mut ram = vec![0u8; 1 << 20];
        isp.set(MRSZ_CTRL, 0);
        isp.set(MI_CTRL, 2 << 22); // UYVY
        isp.set(MI_MP_Y_BASE_AD_SHD, 0x1000);
        isp.set(ISP_OUT_H_SIZE, 8);
        isp.set(ISP_OUT_V_SIZE, 1);
        isp.set(MI_MP_Y_SIZE_SHD, 0xffff_fff0);
        isp.write_frame(&mut ram, 1.0);
        assert!(ram[0x1000..0x1000 + 16].iter().any(|&b| b != 0), "the line");
        assert!(ram[0x1000 + 16..].iter().all(|&b| b == 0), "and nothing past it");
    }

    /// The driver's stream-on for NV12 1280x720 from 1920x1080 (the spec's register values), two
    /// frames through an identity-mapped IOMMU: V_START, then the frame written at the shadow
    /// address and FRAME/MP_FRAME, with the next buffer latched.
    #[test]
    fn two_frames_into_the_shadow_buffers() {
        let mut isp = Rkisp::new(None);
        let mut ram = vec![0u8; 8 << 20];
        let w = |isp: &mut Rkisp, off: u64, v: u32| isp.write(BASE + off, v);
        w(&mut isp, ISP_OUT_H_SIZE, 1920);
        w(&mut isp, ISP_OUT_V_SIZE, 1080);
        w(&mut isp, MRSZ_CTRL, 0x10f);
        w(&mut isp, MRSZ_SCALE_HY, 0xaaa0);
        w(&mut isp, MRSZ_SCALE_VY, 0xaa97);
        w(&mut isp, MI_MP_Y_SIZE_INIT, 0xe1000);
        w(&mut isp, MI_MP_CB_SIZE_INIT, 0x70800);
        w(&mut isp, MI_MP_Y_BASE_AD_INIT, 0x10_0000);
        w(&mut isp, MI_MP_CB_BASE_AD_INIT, 0x10_0000 + 0xe1000);
        w(&mut isp, MI_CTRL, 0x007a_2001);
        w(&mut isp, MI_IMSC, 1);
        w(&mut isp, ISP_IMSC, 0x1004a);
        w(&mut isp, ISP_CTRL, 0x317);
        w(&mut isp, MI_WR_INIT, 0x10);
        // buffer B goes into INIT
        w(&mut isp, MI_MP_Y_BASE_AD_INIT, 0x30_0000);
        w(&mut isp, MI_MP_CB_BASE_AD_INIT, 0x30_0000 + 0xe1000);
        assert_eq!(isp.geometry(), (1280, 720, 1, false));
        let sensor = SensorState { streaming: true, period_ns: 33_333_333, brightness: 1.0 };
        let mut t = 0;
        isp.service(t, sensor, &mut ram);
        assert_ne!(isp.read(BASE + ISP_MIS) & ISP_V_START, 0);
        w(&mut isp, ISP_ICR, ISP_V_START);
        t = isp.next_event(sensor).unwrap();
        isp.service(t, sensor, &mut ram);
        assert_ne!(isp.read(BASE + MI_MIS) & MI_MP_FRAME, 0);
        assert_ne!(isp.read(BASE + ISP_MIS) & ISP_FRAME, 0);
        assert!(ram[0x10_0000..0x10_0000 + 1280].iter().any(|&b| b != 0), "frame 0 is in buffer A");
        assert!(ram[0x30_0000..0x30_0000 + 1280].iter().all(|&b| b == 0), "and not yet in B");
        assert_eq!(isp.read(BASE + MI_MP_Y_BASE_AD_SHD), 0x30_0000, "B latched at frame end");
        w(&mut isp, MI_ICR, 1);
        w(&mut isp, ISP_ICR, ISP_FRAME);
        assert!(isp.lines().iter().all(|&(_, l)| !l));
        t = isp.next_event(sensor).unwrap();
        assert_eq!(t, 33_333_333);
        isp.service(t, sensor, &mut ram);
        t = isp.next_event(sensor).unwrap();
        isp.service(t, sensor, &mut ram);
        assert!(ram[0x30_0000..0x30_0000 + 1280].iter().any(|&b| b != 0), "frame 1 is in buffer B");
        assert_eq!(isp.stats.frames, 2);
        // stopping: MP_ENABLE off, the next frame end latches MP_OUT off
        w(&mut isp, MI_CTRL, 0x007a_2000);
        isp.service(isp.next_event(sensor).unwrap(), sensor, &mut ram);
        isp.service(isp.next_event(sensor).unwrap(), sensor, &mut ram);
        assert_eq!(isp.read(BASE + MI_CTRL_SHD) & (1 << 16), 0);
        assert_eq!(isp.stats.frames, 2);
        assert_eq!(isp.next_event(sensor), None);
    }

    /// A flat grey scene at a known exposure: the 3A blocks rkaiq enables report its raw signal in
    /// the DDR buffer, flag ISP3A_RIS and MEAS_DONE (cleared by writing it back), and the picture
    /// follows the exposure in linear light through the full-range matrix.
    #[test]
    fn three_a_statistics_follow_the_exposure() {
        let grey = Arc::new(Rgb { w: 64, h: 36, rgb: vec![128; 64 * 36 * 3], seq: 1 });
        let feed: Feed = Arc::new(std::sync::Mutex::new(Some(grey)));
        let mut isp = Rkisp::new(Some(feed));
        let mut ram = vec![0u8; 8 << 20];
        let w = |isp: &mut Rkisp, off: u64, v: u32| isp.write(BASE + off, v);
        w(&mut isp, ISP_OUT_H_SIZE, 1920);
        w(&mut isp, ISP_OUT_V_SIZE, 1080);
        w(&mut isp, MI_MP_Y_SIZE_INIT, 1920 * 1080);
        w(&mut isp, MI_MP_Y_BASE_AD_INIT, 0x10_0000);
        w(&mut isp, MI_MP_CB_SIZE_INIT, 1920 * 540);
        w(&mut isp, MI_MP_CB_BASE_AD_INIT, 0x30_0000);
        w(&mut isp, MI_CTRL, 0x0040_2001);
        w(&mut isp, MI_IMSC, 1);
        w(&mut isp, ISP_CTRL, 1 | CSM_Y_FULL | CSM_C_FULL);
        w(&mut isp, MI_WR_INIT, 0x10);
        // rkaiq's blocks: AE big 1 at 15x15 over the frame, AE lite 5x5, histogram big 1, AWB
        w(&mut isp, RAWAE_BIG[0].0 + 8, 0);
        w(&mut isp, RAWAE_BIG[0].0 + 4, 72 << 16 | 128);
        w(&mut isp, RAWAE_BIG[0].0, 2 << 1 | 1);
        w(&mut isp, RAWAE_LITE.0, 2 | 1);
        w(&mut isp, RAWHIST_BIG[0].0, 1);
        w(&mut isp, RAWAWB.0, 1);
        w(&mut isp, MI_SWS_3A_WR_BASE, 0x60_0000);
        w(&mut isp, CTRL_SWS_CFG, SW_3A_DDR_WRITE_EN);
        let sensor = SensorState { streaming: true, period_ns: 33_333_333, brightness: 0.5 };
        isp.service(0, sensor, &mut ram);
        isp.service(isp.next_event(sensor).unwrap(), sensor, &mut ram);
        let word = |at: usize| u32::from_le_bytes(ram[0x60_0000 + at..0x60_0000 + at + 4].try_into().unwrap());
        // sRGB 128 is 21.6% linear; at half exposure 10.8%; the sensor's green 12-bit: ~442
        let ae = word(0);
        let (g, b, r) = (ae & 0xfff, (ae >> 12) & 0x3ff, ae >> 22);
        assert!((435..=450).contains(&g), "AE big green mean {g}");
        assert!((r as f32 - g as f32 / 4.0 / 1.5723).abs() < 2.0, "red follows the D65 response: {r}");
        assert!((b as f32 - g as f32 / 4.0 / 1.697).abs() < 2.0, "blue too: {b}");
        assert_eq!(word(224 * 4), ae, "all 225 blocks of a flat scene agree");
        assert_eq!(word(0x0ab0) & 0xfff, g, "AE lite measured the same");
        let hist: Vec<u32> = (0..256).map(|i| word(0x0c00 + 4 * i)).collect();
        let peak = hist.iter().enumerate().max_by_key(|e| e.1).unwrap().0;
        assert!(hist.iter().sum::<u32>() > 10_000 && (20..=26).contains(&peak), "histogram peak at bin {peak}");
        let ris = isp.read(BASE + ISP3A_RIS);
        assert_eq!(ris, RAWAE_BIG[0].1 | RAWAE_LITE.1 | RAWHIST_BIG[0].1 | RAWAWB.1);
        assert_eq!(isp.read(BASE + CTRL_SWS_CFG) & SW_3A_DDR_WRITE_EN, 0, "one write per arming");
        let c = isp.read(BASE + RAWAE_BIG[0].0);
        assert_ne!(c & MEAS_DONE, 0);
        w(&mut isp, RAWAE_BIG[0].0, c);
        assert_eq!(isp.read(BASE + RAWAE_BIG[0].0), c & !MEAS_DONE, "written back, MEAS_DONE clears and the rest stays");
        // the picture: grey 128 at half exposure is sRGB ~95, full-range BT.601 Y ~95, neutral chroma
        let y = ram[0x10_0000 + 1920 * 500 + 900];
        assert!((92..=98).contains(&y), "Y {y}");
        assert!(ram[0x30_0000..0x30_0000 + 64].iter().all(|&c| c.abs_diff(128) <= 1), "neutral chroma");
    }

    /// rkaiq's colour-space matrix from the GC2093's IQ file (full-range BT.601, y_offset 0,
    /// c_offset 0) gives neutral chroma for grey and the right hue for red.
    #[test]
    fn rkaiq_csm_is_centred() {
        let mut isp = Rkisp::new(None);
        let coeff = [0.299f32, 0.587, 0.114, -0.169, -0.331, 0.5, 0.5, -0.419, -0.081];
        for (i, c) in coeff.iter().enumerate() {
            let v = ((c * 128.0).round() as i32 & 0x1ff) as u32;
            isp.write(BASE + ISP_CC_COEFF_0 + 4 * i as u64, v);
        }
        isp.write(BASE + ISP_CTRL, CSM_Y_FULL | CSM_C_FULL);
        let csm = isp.csm();
        assert_eq!(csm.apply(128, 128, 128), (128, 128, 128));
        let (y, cb, cr) = csm.apply(255, 0, 0);
        assert!((75..=78).contains(&y) && cb < 90 && cr == 255, "red: {y} {cb} {cr}");
    }

    /// The folded tone-and-matrix table gives exactly what the matrix gives on toned values.
    #[test]
    fn folded_table_matches_the_matrix() {
        for csm in [Csm { coeff: [38, 75, 15, -22, -42, 64, 64, -54, -10], y_off: 0, c_off: 0, limit: false },
                    Csm { coeff: [33, 64, 13, -19, -37, 56, 56, -47, -9], y_off: 16, c_off: 0, limit: true }] {
            for k in [0.3f32, 1.0, 2.5] {
                let tone = Rkisp::tone_curve(k);
                let tc = ToneCsm::new(&tone, &csm);
                for (r, g, b) in [(0u8, 0u8, 0u8), (255, 255, 255), (200, 30, 90), (17, 140, 250), (128, 128, 128)] {
                    assert_eq!(tc.apply(r, g, b), csm.apply(tone[r as usize], tone[g as usize], tone[b as usize]));
                }
            }
        }
    }
}
