//! What the Pi 5's firmware does before Linux, done by the emulator: read `config.txt` (its
//! `[pi5]` sections), pick the kernel (`kernel_2712.img` when the partition has it, as the
//! Pi 5's firmware does, else `kernel8.img`) and its initramfs (`auto_initramfs`), take the
//! board's device tree (`bcm2712-rpi-5-b.dtb`) and adjust it (`crate::fdt`), and start core 0
//! at the kernel entry with x0 = DTB. The boot ROM, the EEPROM bootloader and Trusted
//! Firmware-A are not executed: PSCI is answered by the emulator.
use crate::fdt::{self, BootInfo};
use crate::machine::Machine;
use bcm2711::boot::{Firmware, SdBoot};

pub const KERNEL_BASE: u64 = 0x20_0000;
pub const DTB: u64 = 0x3f0_0000;
pub const INITRD: u64 = 0x400_0000;

/// The device tree the firmware loads for this board (the C0 stepping's; the D0's is
/// `bcm2712d0-rpi-5-b.dtb`).
pub const DTB_NAME: &str = "bcm2712-rpi-5-b.dtb";

/// For a kernel given on the command line: the console on the debug UART (`serial10`,
/// ttyAMA10), early output there too.
pub const DEFAULT_CMDLINE: &str = "console=ttyAMA10,115200 earlycon=pl011,mmio32,0x107d001000 rdinit=/init loglevel=6";

/// How the Pi 5's firmware reads the boot partition: `[pi5]` sections (Raspberry Pi's
/// config.txt documentation: `[pi5]` is the Pi 5 family; board type 0x17), 64-bit by default,
/// `kernel_2712.img` first; `serial0` is the debug UART (ttyAMA10, by its `serial10` alias) as
/// the firmware points it while RP1's UARTs are not in use; nothing the KMS, composite or
/// audio options would add is modelled.
pub fn firmware() -> Firmware<'static> {
    Firmware {
        sections: &["pi5", "board-type=0x17"], arm64_default: true, serial0: "ttyAMA10", serial1: "ttyAMA1",
        kms: false, composite: false, audio: false, kernels: &["kernel_2712.img", "kernel8.img"],
    }
}

/// `config.txt`, `cmdline.txt`, the kernel and initramfs as the Pi 5's firmware picks them, and
/// the board's device tree from the boot partition.
pub fn read_sd_boot(disk: &mut dyn bcm2711::sdhci::Disk) -> Result<(SdBoot, Vec<u8>), String> {
    let boot = bcm2711::boot::read_sd_boot_for(disk, &firmware())?;
    let parts = bcm2711::fat::mbr_partitions(disk);
    let &(_, lba, _) = parts.iter().find(|p| matches!(p.0, 0x0b | 0x0c | 0x0e | 0x06 | 0x04)).ok_or("no FAT boot partition in the MBR")?;
    let mut fat = bcm2711::fat::Fat::open(disk, lba).ok_or("boot partition is not FAT16/FAT32")?;
    let dtb = fat.read_file(DTB_NAME).ok_or(format!("{DTB_NAME} not found on the boot partition"))?;
    Ok((boot, dtb))
}

/// Load the kernel (an arm64 `Image`, or gzip'd), the initramfs and the adjusted device tree,
/// and start core 0. Returns the `crate::fdt::UNMODELLED` paths this tree lacks.
pub fn boot_linux(m: &mut Machine, kernel: &[u8], stock_dtb: &[u8], initrd: Option<&[u8]>, cmdline: &str) -> Result<Vec<&'static str>, String> {
    let image = emu_core::arm64_image::kernel_image(kernel)?;
    let ram = m.soc.ram.len() as u64;
    let text_offset = u64::from_le_bytes(image[8..16].try_into().unwrap());
    let image_size = u64::from_le_bytes(image[16..24].try_into().unwrap()).max(image.len() as u64);
    let entry = KERNEL_BASE + text_offset;
    if entry + image_size > DTB { return Err("kernel too large for the load layout".into()); }
    if INITRD + (16 << 20) > ram { return Err(format!("{} MiB of RAM is too little for the boot layout; give --ram-mb 256 or more", ram >> 20)); }
    m.load(entry, &image);
    let initrd_range = match initrd {
        Some(d) => {
            if INITRD + d.len() as u64 > ram / 2 { return Err("initramfs too large for the RAM (give more --ram-mb)".into()); }
            m.load(INITRD, d);
            Some((INITRD, INITRD + d.len() as u64))
        }
        None => None,
    };
    let info = BootInfo { model: crate::MODEL, revision: m.revision, serial: bcm2711::mailbox::SERIAL, ram, cmdline, initrd: initrd_range, cpus: m.cpus.len() as u32 };
    let (dtb, missing) = fdt::prepare(stock_dtb, &info)?;
    if DTB + dtb.len() as u64 > INITRD { return Err("the device tree is larger than 1 MiB".into()); }
    m.load(DTB, &dtb);
    m.boot_linux(entry, DTB);
    Ok(missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcm2711::boot::{parse_config, resolve_serial_aliases};

    /// The stock config.txt's Pi 5 section applies, the Pi 4's and CM5's do not; serial0 is the
    /// debug UART; a 64-bit kernel without being asked.
    #[test]
    fn pi5_config_and_serial0() {
        let fw = firmware();
        let c = parse_config("arm_64bit=1\n[cm4]\nkernel=cm4.img\n[cm5]\ncmdline=cm5.txt\n[pi5]\ndtoverlay=nospi10\n[pi4]\nkernel=pi4.img\n[all]\n", &fw);
        assert_eq!((c.kernel.as_str(), c.cmdline.as_str(), c.kernel_set), ("kernel_2712.img", "cmdline.txt", false));
        assert!(c.notes.iter().any(|n| n.contains("nospi10")), "{:?}", c.notes);
        assert!(!parse_config("dtoverlay=vc4-kms-v3d\n", &fw).kms, "no KMS pipeline modelled");
        assert_eq!(resolve_serial_aliases("console=serial0,115200 console=tty1", &fw), "console=ttyAMA10,115200 console=tty1");
    }

    /// A boot partition with only `kernel8.img` boots that (the firmware's fallback); with
    /// both, `kernel_2712.img` and `initramfs_2712` are taken.
    #[test]
    fn the_firmware_prefers_kernel_2712() {
        let image = |files: &[(&str, &[u8])]| emu_core::disk::MemDisk(crate::tests_fat::fat16_image(files));
        let k = |tag: u8| { let mut v = vec![0u8; 64]; v[56..60].copy_from_slice(b"ARMd"); v[0] = tag; v };
        let (k8, k2712) = (k(8), k(0x27));
        let mut d = image(&[("config.txt", b"auto_initramfs=1\n"), ("cmdline.txt", b"console=serial0,115200 root=/dev/mmcblk0p2\n"),
                            ("kernel8.img", &k8), ("kernel_2712.img", &k2712), ("initramfs8", b"i8"), ("initramfs_2712", b"i2712"),
                            ("bcm2712-rpi-5-b.dtb", b"dtb")]);
        let (b, dtb) = read_sd_boot(&mut d).unwrap();
        assert_eq!((b.kernel[0], b.initramfs.as_deref(), dtb.as_slice()), (0x27, Some(&b"i2712"[..]), &b"dtb"[..]));
        assert_eq!(b.cmdline, "console=ttyAMA10,115200 root=/dev/mmcblk0p2");
        let mut d = image(&[("config.txt", b"auto_initramfs=1\n"), ("cmdline.txt", b"x\n"), ("kernel8.img", &k8), ("initramfs8", b"i8"), ("bcm2712-rpi-5-b.dtb", b"dtb")]);
        let (b, _) = read_sd_boot(&mut d).unwrap();
        assert_eq!((b.kernel[0], b.initramfs.as_deref()), (8, Some(&b"i8"[..])));
    }
}
