//! Linux arm64 direct boot with a reduced Raspberry Pi 5 device tree, not the firmware chain
//! (the boot ROM, the bootloader in the SPI EEPROM, `config.txt`, Trusted Firmware-A).
//!
//! The tree describes only what is modelled, with the stock `bcm2712-rpi-5-b.dtb`'s node names,
//! compatibles, addresses and interrupts (`soc@107c000000` and its `serial@7d001000`, the
//! `gic-400`, the timer's PPIs, the aliases `serial10`/`uart10`), so Linux names the devices as
//! on the board (`ttyAMA10`) and paths under /proc/device-tree are the board's. The PCIe root
//! complexes and the RP1 behind `pcie2` (Ethernet, USB, the 40-pin header) are left out.
use crate::Machine;
use emu_core::fdt::Fdt;

/// The kernel's console on the debug UART, as the firmware's `console=serial0` resolves on a
/// Pi 5 with `enable_uart=1` and the debug connector (`serial10`).
pub const DEFAULT_CMDLINE: &str = "console=ttyAMA10,115200 earlycon=pl011,mmio32,0x107d001000 rdinit=/init loglevel=7";
/// Where the kernel goes: 2 MiB into RAM (the Image header asks for 2 MiB alignment).
pub const KERNEL: u64 = 0x20_0000;
pub const DTB: u64 = 0x0400_0000;
pub const INITRD: u64 = 0x0420_0000;

/// The device tree's phandles.
const PH_GIC: u32 = 1;
const PH_CLK_UART: u32 = 2;
const PH_CLK_VPU: u32 = 3;
const PH_CPU: u32 = 0x10;
const PH_L2: u32 = 0x20;
const PH_L3: u32 = 0x30;

/// The `model` string (the firmware puts the board's revision there; the emulator says what it is).
pub const MODEL: &str = "Raspberry Pi 5 Model B (sbc-emu reduced DT)";
/// The node paths of the debug UART, as in the stock DT.
pub const UART10_PATH: &str = "/soc@107c000000/serial@7d001000";

/// The reduced device tree: `ram` bytes of RAM at 0, the first `cpus` cores, the command line
/// and the initramfs at [start, end).
pub fn device_tree(ram: u64, cpus: usize, cmdline: &str, initrd: Option<(u64, u64)>) -> Vec<u8> {
    let mut f = Fdt::default();
    f.begin("");
    f.strs("compatible", &["raspberrypi,5-model-b", "brcm,bcm2712"]);
    f.str("model", MODEL);
    f.cells("#address-cells", &[2]);
    f.cells("#size-cells", &[2]);
    f.cells("interrupt-parent", &[PH_GIC]);

    f.begin("aliases");
    for name in ["serial10", "uart10", "console"] { f.str(name, UART10_PATH); }
    f.end();

    f.begin("chosen");
    f.str("bootargs", cmdline);
    f.str("stdout-path", "serial10:115200n8");
    if let Some((a, b)) = initrd {
        f.cells("linux,initrd-start", &[(a >> 32) as u32, a as u32]);
        f.cells("linux,initrd-end", &[(b >> 32) as u32, b as u32]);
    }
    f.end();

    f.begin("memory@0");
    f.str("device_type", "memory");
    f.cells("reg", &[0, 0, (ram >> 32) as u32, ram as u32]);
    f.end();

    // the fixed clocks the firmware leaves running (the stock DT's `clocks` node)
    f.begin("clocks");
    f.str("compatible", "simple-bus");
    f.cells("#address-cells", &[1]);
    f.cells("#size-cells", &[0]);
    for (node, name, hz, ph) in [("clk-uart", "uart-clock", 9_216_000u32, PH_CLK_UART), ("clk-vpu", "vpu-clock", 750_000_000, PH_CLK_VPU)] {
        f.begin(node);
        f.str("compatible", "fixed-clock");
        f.cells("#clock-cells", &[0]);
        f.cells("clock-frequency", &[hz]);
        f.str("clock-output-names", name);
        f.cells("phandle", &[ph]);
        f.end();
    }
    f.end();

    f.begin("cpus");
    f.cells("#address-cells", &[1]);
    f.cells("#size-cells", &[0]);
    // the caches as the stock DT has them (64 KiB L1 I and D, 512 KiB L2 per core, 2 MiB L3)
    for k in 0..cpus {
        let reg = (k as u32) << 8;
        f.begin(&format!("cpu@{k}"));
        f.str("device_type", "cpu");
        f.str("compatible", "arm,cortex-a76");
        f.cells("reg", &[reg]);
        f.str("enable-method", "psci");
        for c in ["d", "i"] {
            f.cells(&format!("{c}-cache-size"), &[0x10000]);
            f.cells(&format!("{c}-cache-line-size"), &[64]);
            f.cells(&format!("{c}-cache-sets"), &[256]);
        }
        f.cells("next-level-cache", &[PH_L2 + k as u32]);
        f.cells("phandle", &[PH_CPU + k as u32]);
        f.begin("l2-cache");
        f.str("compatible", "cache");
        f.cells("cache-size", &[0x80000]);
        f.cells("cache-line-size", &[64]);
        f.cells("cache-sets", &[1024]);
        f.cells("cache-level", &[2]);
        f.empty("cache-unified");
        f.cells("next-level-cache", &[PH_L3]);
        f.cells("phandle", &[PH_L2 + k as u32]);
        f.end();
        f.end();
    }
    f.begin("l3-cache");
    f.str("compatible", "cache");
    f.cells("cache-size", &[0x20_0000]);
    f.cells("cache-line-size", &[64]);
    f.cells("cache-sets", &[2048]);
    f.cells("cache-level", &[3]);
    f.empty("cache-unified");
    f.cells("phandle", &[PH_L3]);
    f.end();
    f.end();

    f.begin("psci");
    f.str("method", "smc");
    f.strs("compatible", &["arm,psci-1.0", "arm,psci-0.2"]);
    f.end();

    // secure, non-secure, virtual and hypervisor timers: PPIs 13, 14, 11, 10 on all four cores,
    // level low (as the stock DT)
    f.begin("timer");
    f.str("compatible", "arm,armv8-timer");
    f.cells("interrupts", &[1, 13, 0xf08, 1, 14, 0xf08, 1, 11, 0xf08, 1, 10, 0xf08]);
    f.end();

    f.begin("soc@107c000000");
    f.str("compatible", "simple-bus");
    f.cells("ranges", &[0, (crate::SOC >> 32) as u32, 0, 0x8000_0000]);
    f.cells("#address-cells", &[1]);
    f.cells("#size-cells", &[1]);

    f.begin("serial@7d001000");
    f.strs("compatible", &["arm,pl011-axi", "arm,pl011", "arm,primecell"]);
    f.cells("reg", &[(crate::UART10 - crate::SOC) as u32, 0x200]);
    f.cells("interrupts", &[0, (crate::UART10_IRQ - 32) as u32, 4]);
    f.cells("clocks", &[PH_CLK_UART, PH_CLK_VPU]);
    f.strs("clock-names", &["uartclk", "apb_pclk"]);
    f.cells("arm,primecell-periphid", &[0x0034_1011]);
    f.str("status", "okay");
    f.end();

    f.begin("rng@7d208000");
    f.str("compatible", "brcm,bcm2711-rng200");
    f.cells("reg", &[(crate::RNG - crate::SOC) as u32, crate::RNG_SIZE as u32]);
    f.end();

    // the distributor and the CPU interface (the stock DT also has the hypervisor's GICH and
    // GICV, for KVM; the kernel starts at EL1 here)
    f.begin("interrupt-controller@7fff9000");
    f.str("compatible", "arm,gic-400");
    f.cells("reg", &[(crate::GICD - crate::SOC) as u32, 0x1000, (crate::GICC - crate::SOC) as u32, 0x2000]);
    f.empty("interrupt-controller");
    f.cells("#address-cells", &[0]);
    f.cells("#interrupt-cells", &[3]);
    f.cells("phandle", &[PH_GIC]);
    f.end();

    f.end(); // soc
    f.end(); // root
    f.finish()
}

/// Load an uncompressed arm64 `Image` (gunzip `kernel_2712.img`), the initramfs and the device
/// tree, and start core 0 at the kernel in EL1 with x0 = the device tree.
pub fn boot_linux(m: &mut Machine, kernel: &[u8], initrd: Option<&[u8]>, cmdline: &str) -> Result<(), String> {
    if kernel.len() < 64 || &kernel[56..60] != b"ARMd" {
        return Err("not an uncompressed arm64 Linux Image (gunzip kernel_2712.img first)".into());
    }
    let offset = u64::from_le_bytes(kernel[8..16].try_into().unwrap());
    let size = u64::from_le_bytes(kernel[16..24].try_into().unwrap()).max(kernel.len() as u64);
    let entry = KERNEL.checked_add(offset).ok_or("kernel offset overflow")?;
    if entry.checked_add(size).is_none_or(|end| end > DTB) { return Err("the kernel does not fit below the device tree".into()); }
    let ram = m.soc.ram.len() as u64;
    m.soc.ram[entry as usize..entry as usize + kernel.len()].copy_from_slice(kernel);
    let range = match initrd {
        Some(data) => {
            let end = INITRD.checked_add(data.len() as u64).ok_or("initrd size overflow")?;
            if end > ram / 2 { return Err(format!("the initramfs ({} MiB) does not fit; give more --ram-mb", data.len() >> 20)); }
            m.soc.ram[INITRD as usize..end as usize].copy_from_slice(data);
            Some((INITRD, end))
        }
        None => None,
    };
    let dt = device_tree(ram, m.cpus.len(), cmdline, range);
    if DTB + dt.len() as u64 > INITRD { return Err("the device tree does not fit".into()); }
    m.soc.ram[DTB as usize..DTB as usize + dt.len()].copy_from_slice(&dt);
    m.dtb = dt;
    let c = m.cpu_mut();
    c.el = 1;
    c.spsel = true;
    c.daif = 0xf << 6;
    c.pc = entry;
    c.x = [0; 31];
    c.x[0] = DTB;
    // the firmware leaves FP/SIMD accessible
    c.sys.cpacr_el1 = 3 << 20;
    Ok(())
}
