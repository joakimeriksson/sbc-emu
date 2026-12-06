//! The Asimov 1 humanoid's motion control board (MCB): a Radxa CM5 on a carrier with six
//! MCP2518FD CAN FD controllers (40 MHz oscillator, classic-CAN transceivers), two on each of
//! SPI0, SPI1 and SPI4, every chip select a GPIO and every interrupt a GPIO (falling edge), as
//! the board's `mcb-io.dts` overlay and its PCB have them (asimov-1, electrical/rpu/motion_control).
//! Its LSM6DSV IMU is on I2C7 (address 0x6A); the board enables I2C7 without a device node, and
//! the robot's software reads the chip through /dev/i2c-7.
//!
//! The buses carry the names the robot's OS gives them by SPI path (udev rules on spiN.CS):
//! the torso (waist and neck motors), each leg, each arm, and the battery's protection board.

use crate::spi::{BusDevice, OfNode};
use peripherals::lsm6dsv::{self, Lsm6dsv};
pub use peripherals::mcp2518fd::{CanFrame, Mcp2518fd};

/// One CAN bus: its controller on SPI and the GPIOs (bank, pin) of its select and interrupt.
#[derive(Clone, Copy, Debug)]
pub struct Bus {
    /// the robot's name for it
    pub name: &'static str,
    /// the SoC's SPI controller (index in `Soc::spi`: SPI0, SPI1, SPI4) and chip select
    pub spi: usize,
    pub cs: usize,
    pub cs_gpio: (usize, u32),
    pub int_gpio: (usize, u32),
    /// the robot's bit rate (bit/s), sample point 87.5 %
    pub bitrate: u32,
}

pub const BUSES: [Bus; 6] = [
    Bus { name: "can_waist_neck", spi: 0, cs: 0, cs_gpio: (3, 21), int_gpio: (4, 2), bitrate: 1_000_000 },
    Bus { name: "can_left_leg", spi: 0, cs: 1, cs_gpio: (4, 0), int_gpio: (4, 1), bitrate: 1_000_000 },
    Bus { name: "can_bms", spi: 1, cs: 0, cs_gpio: (4, 4), int_gpio: (4, 5), bitrate: 500_000 },
    Bus { name: "can_right_leg", spi: 1, cs: 1, cs_gpio: (0, 27), int_gpio: (0, 28), bitrate: 1_000_000 },
    Bus { name: "can_left_arm", spi: 2, cs: 0, cs_gpio: (4, 7), int_gpio: (4, 13), bitrate: 1_000_000 },
    Bus { name: "can_right_arm", spi: 2, cs: 1, cs_gpio: (0, 18), int_gpio: (4, 6), bitrate: 1_000_000 },
];

/// The buses' names, in `BUSES` order.
pub const BUS_NAMES: [&str; 6] = ["can_waist_neck", "can_left_leg", "can_bms", "can_right_leg", "can_left_arm", "can_right_arm"];

/// The CAN controllers' oscillator.
pub const CAN_CLOCK_HZ: u32 = 40_000_000;

/// The MCP2518FD as the DT describes it (the bus's GPIO interrupt comes from the board wiring).
impl BusDevice for Mcp2518fd {
    fn of_node(&self) -> OfNode {
        OfNode { name: "can", compatible: "microchip,mcp2518fd", max_hz: 20_000_000, clock_hz: Some(CAN_CLOCK_HZ) }
    }
}

/// A bus by the robot's name, by its SPI device (`spi4.1`), or by index.
pub fn bus(name: &str) -> Option<usize> {
    BUSES.iter().position(|b| b.name == name || format!("{}.{}", crate::spi::NAMES[b.spi], b.cs) == name)
        .or_else(|| name.parse().ok().filter(|&i: &usize| i < BUSES.len()))
}

impl crate::Soc {
    /// Put the carrier's six CAN controllers on the buses, with their selects and interrupts.
    pub fn wire_asimov_mcb(&mut self) {
        for b in BUSES {
            self.spi[b.spi].devices[b.cs] = Some(Box::new(Mcp2518fd::default()));
            self.spi_cs_gpio[b.spi][b.cs] = Some(b.cs_gpio);
            self.spi_irq_gpio[b.spi][b.cs] = Some(b.int_gpio);
        }
        self.i2c7.attach(lsm6dsv::ADDRESS, Box::new(Lsm6dsv::default()));
    }

    fn can_chip(&mut self, bus: usize) -> Option<&mut Mcp2518fd> {
        let b = BUSES.get(bus)?;
        self.spi[b.spi].devices[b.cs].as_mut()?.as_any_mut()?.downcast_mut()
    }

    /// A frame from the bus (another node) to bus `bus`'s controller. False: it did not take it.
    pub fn can_receive(&mut self, bus: usize, frame: &CanFrame) -> bool {
        let now = self.now;
        let Some(c) = self.can_chip(bus) else { return false };
        c.clock(now);
        let taken = c.receive(frame);
        self.dirty = true;
        taken
    }

    /// The frames the controllers put on their buses since the last call: (bus, when (ns),
    /// frame), in time order.
    pub fn take_can_sent(&mut self) -> Vec<(usize, u64, CanFrame)> {
        let mut out = Vec::new();
        for bus in 0..BUSES.len() {
            if let Some(c) = self.can_chip(bus) {
                let at: Vec<u64> = c.sent_at.drain(..).collect();
                out.extend(c.sent.drain(..).zip(at).map(|(f, t)| (bus, t, f)));
            }
        }
        out.sort_by_key(|&(bus, t, _)| (t, bus));
        out
    }

    /// Frames sent and received per bus, and SPI CRC errors: for the run's report.
    pub fn can_counts(&mut self) -> Vec<(&'static str, u64, u64, u64)> {
        (0..BUSES.len()).filter_map(|b| self.can_chip(b).map(|c| (c.tx_count, c.rx_count, c.crc_errors)).map(|(t, r, e)| (BUSES[b].name, t, r, e))).collect()
    }
}

impl crate::Soc {
    /// The IMU on I2C7.
    pub fn imu(&mut self) -> Option<&mut Lsm6dsv> {
        self.i2c7.device_mut::<Lsm6dsv>(lsm6dsv::ADDRESS)
    }

    /// A sample from the physics for the IMU at virtual time `t_ns`, in the chip's axes:
    /// angular rate (rad/s), specific force (m/s²), temperature (°C). False without an IMU.
    pub fn imu_sample(&mut self, t_ns: u64, gyro: [f64; 3], accel: [f64; 3], temp: f64) -> bool {
        self.imu().map(|d| d.sample(t_ns, gyro, accel, temp)).is_some()
    }
}
