//! Raspberry Pi 5 (BCM2712) machine: four Cortex-A76 cores, RAM from physical 0, the GIC-400
//! and the SoC's own peripherals above 64 GiB. It boots Raspberry Pi OS's Pi 5 kernel
//! (`kernel_2712.img`, 16 KiB pages) with the Pi 5's own device tree, adjusted as the firmware
//! adjusts it (`fdt.rs`), to a shell on the debug UART. Blocks the BCM2712 shares with the
//! BCM2711 (GIC-400, mailbox, SD host, system timer, PM watchdog, RNG200) come from the
//! `bcm2711` crate at this SoC's addresses and interrupt numbers; the PL011 is the shared one.
//! The RP1 I/O chip sits behind the PCIe root complex `pcie2` (`pcie`, `rp1`): its Ethernet,
//! its two USB hosts and its GPIO are modelled, with its interrupts as MSI-X messages through
//! MIP0. Not modelled yet (their device-tree nodes are disabled): the RP1's I2C, SPI, UARTs,
//! PWM, DMA and the rest, the other two PCIe root complexes, Wi-Fi and Bluetooth, display,
//! video, GPU.
pub mod asimov_head;
pub mod boot;
pub mod fdt;
pub mod machine;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod mt;
pub mod pcie;
pub mod periph;
pub mod rp1;
#[cfg(test)]
mod tests_fat;

pub use machine::{CoreState, Machine, Stop};

/// The model string the Pi 5's firmware writes into the device tree (the stock tree says
/// "Raspberry Pi 5"); the C0-stepping board, revision 1.0, which `bcm2712-rpi-5-b.dtb` is for.
pub const MODEL: &str = "Raspberry Pi 5 Model B Rev 1.0";

/// The ARM cores' clock as the firmware reports it (2.4 GHz).
pub const ARM_HZ: u32 = 2_400_000_000;

/// RAM sizes of the board (MiB): 2, 4 and 8 GiB on revision 1.0.
pub const RAM_SIZES_MB: [usize; 3] = [2048, 4096, 8192];

/// The board revision code for `ram` bytes, from Raspberry Pi's table of new-style revision
/// codes (documentation/asciidoc/computers/raspberry-pi/revision-codes.adoc): Pi 5 Model B
/// rev 1.0, Sony UK: b04170 (2 GB), c04170 (4 GB), d04170 (8 GB). The memory field is bits
/// 22..20 (3 = 2 GB, 4 = 4 GB, 5 = 8 GB), the processor BCM2712 is 4 (bits 15..12), the type
/// 0x17 (bits 11..4). A test machine with less RAM reports the 2 GB board.
pub fn revision(ram: u64) -> u32 {
    let mb = ram >> 20;
    let mem = if mb <= 2048 { 3 } else if mb <= 4096 { 4 } else { 5 };
    0x80_0000 | mem << 20 | 0x4 << 12 | 0x17 << 4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_codes_follow_the_ram() {
        assert_eq!(revision(2 << 30), 0xb0_4170);
        assert_eq!(revision(4 << 30), 0xc0_4170);
        assert_eq!(revision(8 << 30), 0xd0_4170);
        assert_eq!(revision(256 << 20), 0xb0_4170);
    }
}
