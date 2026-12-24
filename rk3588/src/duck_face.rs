//! The Microduck face board V1.0's I2C3 (`rk3566-microduck-face-board-v1.dts`), as Pollen wires it:
//!
//! - an **AW21009** at 0x20, the nine indicator LEDs (status, battery gauge, network, camera), and
//!   an **AW2023** at 0x45, the RGB flashlight — `peripherals::awinic`, driven by Pollen's own
//!   kernel drivers, which make `/sys/class/leds/face:*` for `robotd` and friends;
//! - the head IMU, an **LSM6DSV16X** at 0x6a that `robotd` reads from user space
//!   (`/dev/i2c-3`, `head_imu.rs`, FIFO and SFLP): `peripherals::lsm6dsv`, fed the head's motion
//!   from duck-sim (`camera_feed`'s `DKHI`, already in the chip's axes).
//!
//! `leds()` is what the face shows, for the feed to send back to duck-sim's page.
use crate::i2c::Rk3xI2c;
use crate::camera_feed::HeadMotion;
use peripherals::awinic::{Aw2023, Aw21009, AW2023_ADDRESS, AW21009_ADDRESS};
use peripherals::lsm6dsv::{Lsm6dsv, ADDRESS as LSM6DSV_ADDRESS};

pub const I2C3: u64 = 0xfe5c_0000;
pub const I2C3_IRQ: usize = 32 + 0x31;

pub struct DuckFace {
    pub i2c3: Rk3xI2c,
    pub now: u64,
    next_publish: u64,
    /// the head motion last given the IMU
    fed: Option<HeadMotion>,
}

impl Default for DuckFace {
    fn default() -> Self {
        Self::new()
    }
}

impl DuckFace {
    pub fn new() -> Self {
        let mut i2c3 = Rk3xI2c::default();
        i2c3.attach(AW21009_ADDRESS, Box::new(Aw21009::new()));
        i2c3.attach(AW2023_ADDRESS, Box::new(Aw2023::new()));
        i2c3.attach(LSM6DSV_ADDRESS, Box::new(Lsm6dsv::default()));
        Self { i2c3, now: 0, next_publish: 0, fed: None }
    }

    pub fn contains(addr: u64) -> bool {
        (I2C3..I2C3 + 0x1000).contains(&addr)
    }

    pub fn read(&mut self, addr: u64) -> u32 {
        self.i2c3.now_ns = self.now;
        self.i2c3.read(addr - I2C3)
    }

    pub fn write(&mut self, addr: u64, v: u32) {
        self.i2c3.now_ns = self.now;
        self.i2c3.write(addr - I2C3, v);
    }

    pub fn lines(&self) -> [(usize, bool); 1] {
        [(I2C3_IRQ, self.i2c3.irq())]
    }

    /// What the face shows: the AW21009's nine channels (the DT's `led@1`..`led@9`: gr1 red, gr1
    /// green, green2, green1, gb green, gb blue, gr2 green, gr2 red, cam red) and the AW2023's
    /// three (flashlight blue, green, red), 0..=255 each, with a count of changes.
    pub fn leds(&mut self) -> (u64, [u8; 12]) {
        let mut out = [0u8; 12];
        let mut changes = 0;
        if let Some(a) = self.i2c3.device_mut::<Aw21009>(AW21009_ADDRESS) {
            out[..9].copy_from_slice(&a.levels());
            changes += a.changes;
        }
        if let Some(b) = self.i2c3.device_mut::<Aw2023>(AW2023_ADDRESS) {
            out[9..].copy_from_slice(&b.levels());
            changes += b.changes;
        }
        (changes, out)
    }
}

impl DuckFace {
    /// Give the head IMU the world's latest motion when it has changed; a sample stands until
    /// the next, so the chip's ODR ticks in between read it.
    pub fn feed(&mut self, now: u64, head: Option<HeadMotion>) {
        let Some(h) = head else { return };
        if self.fed == Some(h) {
            return;
        }
        self.fed = Some(h);
        if let Some(imu) = self.i2c3.device_mut::<Lsm6dsv>(LSM6DSV_ADDRESS) {
            imu.sample_with_orientation(now, h.gyro, h.accel, 35.0, h.quat);
        }
    }

    /// Tell `out` what the face shows, at most every 10 ms of virtual time.
    pub fn publish(&mut self, now: u64, out: &std::sync::Mutex<(u64, [u8; 12])>) {
        if now < self.next_publish {
            return;
        }
        self.next_publish = now + 10_000_000;
        let leds = self.leds();
        if let Ok(mut o) = out.lock() {
            if o.0 != leds.0 {
                *o = leds;
            }
        }
    }
}

impl emu_core::snap::Snap for DuckFace {
    fn save(&self, w: &mut emu_core::snap::W) {
        self.i2c3.save(w);
    }
    fn load(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        self.i2c3.load(r)
    }
}
