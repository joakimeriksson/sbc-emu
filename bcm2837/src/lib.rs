//! Raspberry Pi 3 (BCM2837) machine: four Cortex-A53 cores, RAM below the VideoCore's share of
//! 1 GiB, the BCM2836-style per-core interrupt controller with the BCM2835 ARM-side controller
//! chained into it, and the peripherals at 0x3f00_0000. Blocks the BCM2837 shares with the
//! BCM2711 (mailbox, Arasan SD host, GPIO, mini UART, PL011, watchdog, USB host, the CYW43455's
//! Wi-Fi and Bluetooth) come from the `bcm2711` crate with this SoC's addresses and interrupt
//! numbers; the SD card's `sdhost` is here. Only what the reduced device tree (`fdt.rs`)
//! describes is modelled, the rest of the peripheral window reads as zero and is logged once.
//! The VideoCore firmware's services reached through VCHIQ (`vchiq.rs`: MMAL media components,
//! shared memory, audio) are modelled on the host side of that queue.
pub mod boot;
pub mod fdt;
#[cfg(feature = "h264")]
pub mod h264;
pub mod intc;
pub mod machine;
pub mod mmal;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod mt;
pub mod periph;
pub mod sdhost;
pub mod vcaudio;
pub mod vchiq;
pub mod video;
#[cfg(test)]
mod snapshot_tests;
#[cfg(test)]
mod v3d_tests;

/// Test builds: host memory allocated per thread, for the tests that bound what a guest can
/// make the host allocate (each test runs on a thread of its own).
#[cfg(test)]
pub(crate) mod alloc_probe {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static NOW: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    fn add(n: isize) {
        let _ = NOW.try_with(|c| {
            let v = c.get() + n;
            c.set(v);
            let _ = PEAK.try_with(|p| if v > p.get() { p.set(v) });
        });
    }

    struct Probe;

    unsafe impl GlobalAlloc for Probe {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 { add(l.size() as isize); unsafe { System.alloc(l) } }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 { add(l.size() as isize); unsafe { System.alloc_zeroed(l) } }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) { add(-(l.size() as isize)); unsafe { System.dealloc(p, l) } }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 { add(n as isize - l.size() as isize); unsafe { System.realloc(p, l, n) } }
    }

    #[global_allocator]
    static PROBE: Probe = Probe;

    /// What `f` returns, and the most bytes this thread had allocated at once while it ran,
    /// above what it had before.
    pub fn peak<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let base = NOW.with(|c| c.get());
        PEAK.with(|p| p.set(base));
        let r = f();
        (r, (PEAK.with(|p| p.get()) - base).max(0) as usize)
    }
}

pub use machine::{CoreState, Machine, Stop};

/// The members of the family (`--model`): what the firmware reports and the device tree says,
/// the RAM, the USB tree, the wireless chip. The 3 Model B+ is the one tested.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Model {
    #[default]
    B3Plus,
    B3,
    A3Plus,
    Zero2W,
}

impl Model {
    pub const ALL: [Model; 4] = [Model::B3Plus, Model::B3, Model::A3Plus, Model::Zero2W];

    pub fn parse(s: &str) -> Result<Model, String> {
        Model::ALL.into_iter().find(|m| m.id() == s).ok_or_else(|| format!("--model {s}: one of 3b+, 3b, 3a+, zero2w"))
    }
    pub fn id(self) -> &'static str {
        match self { Model::B3Plus => "3b+", Model::B3 => "3b", Model::A3Plus => "3a+", Model::Zero2W => "zero2w" }
    }
    /// The model string the vendor device tree carries.
    pub fn name(self) -> &'static str {
        match self {
            Model::B3Plus => "Raspberry Pi 3 Model B Plus Rev 1.3",
            Model::B3 => "Raspberry Pi 3 Model B Rev 1.2",
            Model::A3Plus => "Raspberry Pi 3 Model A Plus Rev 1.0",
            Model::Zero2W => "Raspberry Pi Zero 2 W Rev 1.0",
        }
    }
    pub fn compatible(self) -> &'static str {
        match self {
            Model::B3Plus => "raspberrypi,3-model-b-plus",
            Model::B3 => "raspberrypi,3-model-b",
            Model::A3Plus => "raspberrypi,3-model-a-plus",
            Model::Zero2W => "raspberrypi,model-zero-2-w",
        }
    }
    /// The revision code (new style: memory size, Sony UK, BCM2837, board type, revision).
    pub fn revision(self) -> u32 {
        match self { Model::B3Plus => 0xa0_20d3, Model::B3 => 0xa0_2082, Model::A3Plus => 0x90_20e0, Model::Zero2W => 0x90_2120 }
    }
    pub fn ram_mb(self) -> usize {
        match self { Model::B3Plus | Model::B3 => 1024, Model::A3Plus | Model::Zero2W => 512 }
    }
    /// The VideoCore's share of RAM, as the firmware's default `gpu_mem` gives it.
    pub fn gpu_mb(self) -> usize { if self.ram_mb() >= 1024 { 76 } else { 64 } }
    /// The board carries the CYW43455 (Wi-Fi on SDIO, Bluetooth on UART0). The 3B's BCM43438
    /// and the Zero 2 W's CYW43436 (a Cortex-M3 chip with another firmware layout) are not
    /// modelled: those boards come up without wireless.
    pub fn wireless(self) -> bool { matches!(self, Model::B3Plus | Model::A3Plus) }
    /// The firmware's model filters in `config.txt` for this board.
    pub fn config_sections(self) -> &'static [&'static str] {
        match self {
            Model::B3Plus => &["pi3", "pi3+", "board-type=0xd"],
            Model::B3 => &["pi3", "board-type=0x8"],
            Model::A3Plus => &["pi3", "pi3+", "board-type=0xe"],
            // [pi02] also sees what [pi0] and [pi0w] say (Raspberry Pi's config.txt documentation)
            Model::Zero2W => &["pi0", "pi0w", "pi02", "board-type=0x12"],
        }
    }
    /// The ARM cores' clock (MHz) as the firmware reports it.
    pub fn arm_mhz(self) -> u32 { match self { Model::B3Plus | Model::A3Plus => 1400, Model::B3 => 1200, Model::Zero2W => 1000 } }
    /// HDMI's hot-plug line is on the firmware's GPIO expander (line 4) rather than GPIO 28.
    pub fn hpd_on_expander(self) -> bool { self == Model::B3 }
    /// How this board's firmware reads `config.txt` and `cmdline.txt`: serial0 is the mini
    /// UART (the PL011 is wired to Bluetooth on every member), serial1 the PL011, which Linux
    /// numbers `ttyAMA1` by that alias; 32-bit kernels by default.
    pub fn firmware(self) -> bcm2711::boot::Firmware<'static> {
        bcm2711::boot::Firmware { sections: self.config_sections(), arm64_default: false, serial0: "ttyS0", serial1: "ttyAMA1", kms: true, composite: true, audio: true, kernels: &["kernel8.img"] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcm2711::boot::{parse_config, resolve_serial_aliases};

    /// The board's own firmware description: its `config.txt` sections and the devices the
    /// `serialN` aliases name in this device tree (the PL011 is `ttyAMA1` by its `serial1` alias).
    #[test]
    fn b3plus_firmware_sections_and_serial_aliases() {
        let fw = Model::B3Plus.firmware();
        let c = parse_config("[pi4]\nkernel=pi4.img\n[pi3+]\nkernel=plus.img\n[pi02]\ncmdline=zero.txt\n[all]\n", &fw);
        assert_eq!((c.kernel.as_str(), c.cmdline.as_str()), ("plus.img", "cmdline.txt"));
        assert_eq!(resolve_serial_aliases("console=serial0,115200 console=serial1", &fw), "console=ttyS0,115200 console=ttyAMA1");
    }
}
