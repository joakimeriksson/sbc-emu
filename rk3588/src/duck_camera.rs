//! The Microduck's head camera and video encoder, as Pollen's face-board DT wires them:
//!
//! - the **GC2093** image sensor on I2C2 at 0x37 (`galaxycore,gc2093`, the module
//!   `SIDB205300385-VA`), 1920x1080 RAW10 over two CSI-2 lanes;
//! - the **CSI-2 D-PHY** (`rockchip,rk3568-csi2-dphy-hw` at 0xfe870000, with its lane settings in
//!   SYS_GRF): registers that keep what is written, as the driver polls nothing;
//! - the **ISP** (`rkisp`: the picture into memory, scaled, through its IOMMU), whose frames the
//!   sensor clocks: one per frame period (VTS x HTS / 74.25 MHz) while it streams;
//! - the **video encoder** (`rkvenc`, for Rockchip's MPP: Pollen's mediad encodes the camera to
//!   H.264 on it for WebRTC).
//!
//! What the camera sees is the camera feed: duck-sim's render of the head camera, scaled by the
//! sensor's exposure and gain relative to its defaults.
use crate::camera_feed::Feed;
use crate::i2c::Rk3xI2c;
use crate::rkisp::{Rkisp, SensorState};
use crate::rkvenc::Rkvenc;
use peripherals::i2c::I2cDevice;
use std::sync::{Arc, Mutex};

pub const I2C2: u64 = 0xfe5b_0000;
pub const I2C2_IRQ: usize = 32 + 0x30;
pub const GC2093_ADDRESS: u8 = 0x37;
pub const DPHY: u64 = 0xfe87_0000;
pub const DPHY_SIZE: u64 = 0x1000;
/// The sensor's pixel clock and line length (HTS), which with VTS make the frame period
const PCLK_HZ: u64 = 74_250_000;
const HTS: u64 = 2200;
/// The exposure (lines) and gain the rendered picture stands for
const NOMINAL_EXPOSURE: f32 = 1120.0;

/// The GC2093's analogue gain steps (the driver's `gain_reg_configs`: gain x 64, the value of
/// registers 0xb4:0xb3)
const GAIN_STEPS: [(u16, u16); 25] = [
    (64, 0x0000), (75, 0x0010), (90, 0x0020), (105, 0x0030), (122, 0x0040), (142, 0x0050), (167, 0x0060), (193, 0x0070),
    (223, 0x0080), (257, 0x0090), (299, 0x00a0), (346, 0x00b0), (397, 0x00c0), (444, 0x005a), (523, 0x0083), (607, 0x0093),
    (700, 0x0084), (817, 0x0094), (1131, 0x005d), (1142, 0x009b), (1334, 0x008c), (1568, 0x009c), (2195, 0x00b6), (2637, 0x00ad),
    (3121, 0x00bd),
];

/// The sensor's registers (16-bit addresses, 8-bit values), shared with the board so the ISP
/// knows whether it streams.
pub type SensorRegs = Arc<Mutex<Vec<u8>>>;

pub struct Gc2093 {
    regs: SensorRegs,
    ptr: u16,
    addr_bytes: u8,
}

impl Gc2093 {
    pub fn new(regs: SensorRegs) -> Self {
        {
            let mut r = regs.lock().unwrap();
            r[0x03f0] = 0x20;
            r[0x03f1] = 0x93;
            // the driver's defaults: VTS 1125, exposure 0x460, standby
            r[0x0041] = 0x04;
            r[0x0042] = 0x65;
            r[0x0003] = 0x04;
            r[0x0004] = 0x60;
            r[0x003e] = 0x11;
        }
        Self { regs, ptr: 0, addr_bytes: 0 }
    }

    /// Streaming, frame period and brightness, from the registers.
    pub fn state(regs: &SensorRegs) -> SensorState {
        let r = regs.lock().unwrap();
        let vts = (u64::from(r[0x41] & 0x3f) << 8 | u64::from(r[0x42])).max(1084);
        let exposure = f32::from(u16::from(r[0x03] & 0x3f) << 8 | u16::from(r[0x04])).max(1.0);
        let analogue = u16::from(r[0xb4]) << 8 | u16::from(r[0xb3]);
        let step = GAIN_STEPS.iter().find(|s| s.1 == analogue).map_or(64, |s| s.0);
        let pre = (u16::from(r[0xb1]) << 6 | u16::from(r[0xb2]) >> 2).max(1);
        let pre = if r[0xb1] == 0 && r[0xb2] == 0 { 64 } else { pre };
        let gain = f32::from(step) / 64.0 * f32::from(pre) / 64.0;
        SensorState { streaming: r[0x3e] & 0x80 != 0, period_ns: vts * HTS * 1_000_000_000 / PCLK_HZ, brightness: exposure / NOMINAL_EXPOSURE * gain }
    }
}

impl I2cDevice for Gc2093 {
    fn start(&mut self, read: bool) -> bool {
        if !read {
            self.addr_bytes = 0;
        }
        true
    }
    fn write(&mut self, byte: u8) -> bool {
        match self.addr_bytes {
            0 => self.ptr = u16::from(byte) << 8,
            1 => self.ptr |= u16::from(byte),
            _ => {
                let mut r = self.regs.lock().unwrap();
                let a = self.ptr as usize % r.len();
                // the chip id is fixed; 0x03fe is the soft reset (the mode table's first writes)
                if a != 0x03f0 && a != 0x03f1 {
                    r[a] = byte;
                }
                self.ptr = self.ptr.wrapping_add(1);
            }
        }
        self.addr_bytes = self.addr_bytes.saturating_add(1);
        true
    }
    fn read(&mut self) -> u8 {
        let r = self.regs.lock().unwrap();
        let b = r[self.ptr as usize % r.len()];
        self.ptr = self.ptr.wrapping_add(1);
        b
    }
}

impl emu_core::snap::Snap for Gc2093 {
    fn save(&self, w: &mut emu_core::snap::W) {
        w.bytes(&self.regs.lock().unwrap());
        w.u16(self.ptr);
        w.u8(self.addr_bytes);
    }
    fn load(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        let b = r.bytes()?.to_vec();
        *self.regs.lock().unwrap() = b;
        self.ptr = r.u16()?;
        self.addr_bytes = r.u8()?;
        Ok(())
    }
}

pub struct DuckCamera {
    pub i2c2: Rk3xI2c,
    sensor: SensorRegs,
    dphy: Vec<u32>,
    pub isp: Rkisp,
    pub venc: Rkvenc,
    pub now: u64,
}

impl DuckCamera {
    pub fn new(feed: Option<Feed>) -> Self {
        let sensor: SensorRegs = Arc::new(Mutex::new(vec![0; 0x500]));
        let mut i2c2 = Rk3xI2c::default();
        i2c2.attach(GC2093_ADDRESS, Box::new(Gc2093::new(sensor.clone())));
        Self { i2c2, sensor, dphy: vec![0; (DPHY_SIZE / 4) as usize], isp: Rkisp::new(feed), venc: Rkvenc::default(), now: 0 }
    }

    pub fn contains(addr: u64) -> bool {
        (I2C2..I2C2 + 0x1000).contains(&addr) || (DPHY..DPHY + DPHY_SIZE).contains(&addr) || Rkisp::contains(addr) || Rkvenc::contains(addr)
    }

    pub fn read(&mut self, addr: u64) -> u32 {
        if Rkisp::contains(addr) {
            self.isp.read(addr)
        } else if Rkvenc::contains(addr) {
            self.venc.read(addr)
        } else if (DPHY..DPHY + DPHY_SIZE).contains(&addr) {
            self.dphy[((addr - DPHY) / 4) as usize]
        } else {
            self.i2c2.now_ns = self.now;
            self.i2c2.read(addr - I2C2)
        }
    }

    pub fn write(&mut self, addr: u64, v: u32) {
        if Rkisp::contains(addr) {
            self.isp.write(addr, v)
        } else if Rkvenc::contains(addr) {
            self.venc.write(addr, v, self.now)
        } else if (DPHY..DPHY + DPHY_SIZE).contains(&addr) {
            self.dphy[((addr - DPHY) / 4) as usize] = v
        } else {
            self.i2c2.now_ns = self.now;
            self.i2c2.write(addr - I2C2, v)
        }
    }

    pub fn lines(&self) -> Vec<(usize, bool)> {
        let mut l = vec![(I2C2_IRQ, self.i2c2.irq())];
        l.extend(self.isp.lines());
        l.extend(self.venc.lines());
        l
    }

    pub fn next_event(&self) -> Option<u64> {
        let s = Gc2093::state(&self.sensor);
        [self.isp.next_event(s), self.venc.next_event()].into_iter().flatten().min()
    }

    pub fn service(&mut self, now: u64, ram: &mut [u8]) {
        self.now = self.now.max(now);
        let s = Gc2093::state(&self.sensor);
        self.isp.service(now, s, ram);
        self.venc.service(now, ram);
    }

    pub fn report(&self) -> String {
        let s = Gc2093::state(&self.sensor);
        format!("gc2093: {} ({:.1} fps, brightness {:.2}); {}; {}", if s.streaming { "streaming" } else { "standby" },
            1e9 / s.period_ns as f64, s.brightness, self.isp.report(), self.venc.report())
    }
}

impl emu_core::snap::Snap for DuckCamera {
    fn save(&self, w: &mut emu_core::snap::W) {
        self.i2c2.save(w);
        for &d in &self.dphy {
            w.u32(d);
        }
        self.isp.save(w);
        self.venc.save(w);
        w.u64(self.now);
    }
    fn load(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        self.i2c2.load(r)?;
        for d in &mut self.dphy {
            *d = r.u32()?;
        }
        self.isp.load(r)?;
        self.venc.load(r)?;
        self.now = r.u64()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensor_id_streaming_and_timing() {
        let regs: SensorRegs = Arc::new(Mutex::new(vec![0; 0x500]));
        let mut s = Gc2093::new(regs.clone());
        // the driver's id read: address, then a repeated-start read
        s.start(false);
        s.write(0x03);
        s.write(0xf0);
        s.start(true);
        assert_eq!((s.read(), s.read()), (0x20, 0x93));
        let st = Gc2093::state(&regs);
        assert!(!st.streaming);
        assert_eq!(st.period_ns, 33_333_333);
        assert!((st.brightness - 1.0).abs() < 0.01);
        s.start(false);
        for b in [0x00, 0x3e, 0x91] {
            s.write(b);
        }
        assert!(Gc2093::state(&regs).streaming);
        // gain 2x: table step 122 (0x40) with pre-gain 64*128/122 = 67
        for (a, v) in [(0xb4u16, 0x00u8), (0xb3, 0x40), (0xb1, 67 >> 6), (0xb2, (67 & 0x3f) << 2)] {
            s.start(false);
            s.write((a >> 8) as u8);
            s.write(a as u8);
            s.write(v);
        }
        assert!((Gc2093::state(&regs).brightness - 2.0).abs() < 0.05);
    }
}
