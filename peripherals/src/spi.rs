//! The SPI device side shared by controller models: a device sees its chip select go active
//! and inactive, and exchanges one byte for each byte the host clocks out (full duplex). The
//! controller decides which chip select is active, from its own registers or a GPIO.

/// A device on an SPI bus.
pub trait SpiDevice {
    /// Its chip select became active (`true`) or inactive. A command ends when it goes inactive.
    fn select(&mut self, active: bool) {
        let _ = active;
    }
    /// One byte out of the host (MOSI); the answer is the byte the device shifts back (MISO).
    fn transfer(&mut self, mosi: u8) -> u8;
    /// Virtual time in nanoseconds, given before an access (for time bases).
    fn clock(&mut self, now_ns: u64) {
        let _ = now_ns;
    }
    /// Its interrupt output is active (an MCP2518FD's INT pin driven low).
    fn irq(&self) -> bool {
        false
    }
    /// The concrete device, for a board that reaches into it (a CAN controller's frames).
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }
}

/// MOSI wired to MISO: every byte comes back as it was sent. A bench check of a controller (and
/// of Linux's spidev) with no chip on the bus.
#[derive(Default)]
pub struct Loopback;

impl SpiDevice for Loopback {
    fn transfer(&mut self, mosi: u8) -> u8 {
        mosi
    }
}

impl emu_core::snap::Snap for Loopback {
    fn save(&self, _: &mut emu_core::snap::W) {}
    fn load(&mut self, _: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        Ok(())
    }
}
