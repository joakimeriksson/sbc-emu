//! Linux arm64 direct boot with a reduced Raspberry Pi 5 device tree, not the firmware chain
//! (the boot ROM, the bootloader in the SPI EEPROM, `config.txt`, Trusted Firmware-A).
//!
//! The tree describes only what is modelled, with the stock `bcm2712-rpi-5-b.dtb`'s node names,
//! compatibles, addresses and interrupts (`soc@107c000000` and its `serial@7d001000`, the
//! `gic-400`, the timer's PPIs, the aliases `serial10`/`uart10`), so Linux names the devices as
//! on the board (`ttyAMA10`) and paths under /proc/device-tree are the board's. Of the PCIe root
//! complexes only `pcie2` is there, with MIP0 and the RP1's subtree (`rp1_nodes`): its clocks,
//! GPIO, Ethernet and USB hosts.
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
const PH_XOSC: u32 = 4;
const PH_MIP0: u32 = 5;
const PH_RP1: u32 = 6;
const PH_RP1_CLOCKS: u32 = 7;
const PH_RP1_GPIO: u32 = 8;
const PH_PHY1: u32 = 9;
const PH_USB_VBUS_PINS: u32 = 10;
const PH_CPU: u32 = 0x10;
const PH_L2: u32 = 0x20;
const PH_L3: u32 = 0x30;

/// The `model` string (the firmware puts the board's revision there; the emulator says what it is).
pub const MODEL: &str = "Raspberry Pi 5 Model B (sbc-emu reduced DT)";
/// The node paths of the debug UART, as in the stock DT.
pub const UART10_PATH: &str = "/soc@107c000000/serial@7d001000";
/// `pcie2`, the RP1's subtree and its devices, as in the stock DT.
pub const PCIE2_PATH: &str = "/axi/pcie@1000120000";
pub const RP1_PATH: &str = "/axi/pcie@1000120000/rp1";
pub const ETH_PATH: &str = "/axi/pcie@1000120000/rp1/ethernet@100000";
pub const RP1_GPIO_PATH: &str = "/axi/pcie@1000120000/rp1/gpio@d0000";
/// The Ethernet port's MAC address (on the board the firmware writes the board's own; this one
/// has Raspberry Pi's OUI, 2c:cf:67).
pub const MAC: [u8; 6] = [0x2c, 0xcf, 0x67, 0x00, 0x00, 0x05];

/// The RP1 GPIO lines' names, as in the stock DT (the 40-pin header's are GPIO0..27).
const GPIO_NAMES: [&str; 54] = [
    "ID_SDA", "ID_SCL", "GPIO2", "GPIO3", "GPIO4", "GPIO5", "GPIO6", "GPIO7", "GPIO8", "GPIO9", "GPIO10", "GPIO11", "GPIO12", "GPIO13",
    "GPIO14", "GPIO15", "GPIO16", "GPIO17", "GPIO18", "GPIO19", "GPIO20", "GPIO21", "GPIO22", "GPIO23", "GPIO24", "GPIO25", "GPIO26",
    "GPIO27", "PCIE_RP1_WAKE", "FAN_TACH", "HOST_SDA", "HOST_SCL", "ETH_RST_N", "-", "CD0_IO0_MICCLK", "CD0_IO0_MICDAT0",
    "RP1_PCIE_CLKREQ_N", "-", "CD0_SDA", "CD0_SCL", "CD1_SDA", "CD1_SCL", "USB_VBUS_EN", "USB_OC_N", "RP1_STAT_LED", "FAN_PWM",
    "CD1_IO0_MICCLK", "2712_WAKE", "CD1_IO1_MICDAT1", "EN_MAX_USB_CUR", "-", "-", "-", "-",
];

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
    f.str("ethernet0", ETH_PATH);
    f.str("gpio0", RP1_GPIO_PATH);
    f.str("gpiochip0", RP1_GPIO_PATH);
    f.str("usb0", "/axi/pcie@1000120000/rp1/usb@200000");
    f.str("usb1", "/axi/pcie@1000120000/rp1/usb@300000");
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
    for (node, name, hz, ph) in [("clk-uart", "uart-clock", 9_216_000u32, PH_CLK_UART), ("clk-vpu", "vpu-clock", 750_000_000, PH_CLK_VPU), ("clk_xosc", "xosc", 50_000_000, PH_XOSC)] {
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

    axi_nodes(&mut f);

    f.end(); // root
    f.finish()
}

/// `/axi`: `pcie2` with the RP1 behind it, and MIP0, the MSI controller of the RP1's interrupts.
/// The properties are the stock DT's, without the reset controllers (`bcm_reset`, `pcie_rescal`:
/// the emulated bridge comes out of reset through its own register).
fn axi_nodes(f: &mut Fdt) {
    f.begin("axi");
    f.str("compatible", "simple-bus");
    f.cells("#address-cells", &[2]);
    f.cells("#size-cells", &[2]);
    let ranges = [0, 0, 0, 0, 0x10, 0, 0x10, 0, 0x10, 0, 1, 0, 0x14, 0, 0x14, 0, 4, 0, 0x18, 0, 0x18, 0, 4, 0, 0x1c, 0, 0x1c, 0, 4, 0];
    f.cells("ranges", &ranges);
    f.cells("dma-ranges", &ranges);

    f.begin("pcie@1000120000");
    f.str("compatible", "brcm,bcm2712-pcie");
    f.cells("reg", &[0x10, 0x12_0000, 0, crate::pcie::SIZE as u32]);
    f.str("device_type", "pci");
    f.cells("linux,pci-domain", &[2]);
    f.cells("max-link-speed", &[2]);
    f.cells("num-lanes", &[4]);
    f.cells("#address-cells", &[3]);
    f.cells("#interrupt-cells", &[1]);
    f.cells("#size-cells", &[2]);
    f.cells("interrupt-parent", &[PH_GIC]);
    f.cells("interrupts", &[0, 233, 4, 0, 234, 4]);
    f.strs("interrupt-names", &["pcie", "msi"]);
    f.cells("interrupt-map-mask", &[0, 0, 0, 7]);
    f.cells("interrupt-map", &[0, 0, 0, 1, PH_GIC, 0, 229, 4, 0, 0, 0, 2, PH_GIC, 0, 230, 4, 0, 0, 0, 3, PH_GIC, 0, 231, 4, 0, 0, 0, 4, PH_GIC, 0, 232, 4]);
    f.empty("msi-controller");
    f.cells("msi-parent", &[PH_MIP0]);
    // PCI memory 0 at CPU 0x1f_0000_0000; 64-bit prefetchable at 0x1c_0000_0000
    f.cells("ranges", &[0x0200_0000, 0, 0, 0x1f, 0, 0, 0xffff_fffc, 0x4300_0000, 4, 0, 0x1c, 0, 3, 0]);
    // the RP1 reaches its own BARs, RAM at PCI 0x10_0000_0000 and MIP0's message window
    f.cells("dma-ranges", &[0x0200_0000, 0, 0, 0x1f, 0, 0, 0x40_0000, 0x4300_0000, 0x10, 0, 0, 0, 0x10, 0, 0x0300_0000, 0xff, 0xffff_f000, 0x10, 0x13_0000, 0, 0x1000]);
    f.str("status", "okay");
    f.cells("brcm,vdm-qos-map", &[0x0808_0809, 0x0a0a_0b0b]);
    f.empty("aspm-no-l0s");
    rp1_nodes(f);
    f.end();

    f.begin("msi-controller@1000130000");
    f.str("compatible", "brcm,bcm2712-mip");
    f.cells("reg", &[0x10, 0x13_0000, 0, crate::pcie::mip::SIZE as u32, 0xff, 0xffff_f000, 0, 0x1000]);
    f.empty("msi-controller");
    f.cells("msi-ranges", &[PH_GIC, 0, crate::pcie::mip::SPI_BASE as u32, 1, crate::pcie::mip::VECTORS as u32]);
    f.cells("brcm,msi-offset", &[0]);
    f.cells("phandle", &[PH_MIP0]);
    f.end();

    f.end();
}

/// The RP1's subtree (`rp1.dtsi` in Raspberry Pi's kernel tree): an interrupt controller of its
/// own (the `rp1` driver's domain over the MSI-X vectors) and the modelled devices.
fn rp1_nodes(f: &mut Fdt) {
    f.begin("rp1");
    f.str("compatible", "simple-bus");
    f.cells("#address-cells", &[2]);
    f.cells("#size-cells", &[2]);
    f.cells("#interrupt-cells", &[2]);
    f.empty("interrupt-controller");
    f.cells("interrupt-parent", &[PH_RP1]);
    // RP1 bus 0xc0_4000_0000 is PCI memory 0 (BAR1, BAR2)
    f.cells("ranges", &[0xc0, 0x4000_0000, 0x0200_0000, 0, 0, 0, 0x41_0000]);
    f.cells("dma-ranges", &[0x10, 0, 0x4300_0000, 0x10, 0, 0x10, 0, 0xc0, 0x4000_0000, 0x0200_0000, 0, 0, 0, 0x41_0000, 0, 0, 0x0200_0000, 0x10, 0, 0x10, 0]);
    f.cells("phandle", &[PH_RP1]);
    let reg = |o: u32, size: u32| [0xc0, 0x4000_0000 + o, 0, size];

    f.begin("clocks@18000");
    f.str("compatible", "raspberrypi,rp1-clocks");
    f.cells("#clock-cells", &[1]);
    f.cells("reg", &reg(0x1_8000, 0x1_0038));
    f.cells("clocks", &[PH_XOSC]);
    // the rates the firmware's device tree asks for: PLL_SYS 1 GHz, CLK_SYS 200 MHz, ...
    let ids = [0, 1, 3, 9, 0x10, 4, 0x0a, 0x0c, 6, 0x0d, 0x1f, 0x20, 0x1d];
    let rates = [1_000_000_000u32, 1_536_000_000, 200_000_000, 125_000_000, 125_000_000, 61_440_000, 153_600_000, 200_000_000, 100_000_000, 50_000_000, 1_000_000, 200_000_000, 50_000_000];
    f.cells("assigned-clocks", &ids.iter().flat_map(|&i| [PH_RP1_CLOCKS, i]).collect::<Vec<_>>());
    f.cells("assigned-clock-rates", &rates);
    f.cells("phandle", &[PH_RP1_CLOCKS]);
    f.end();

    f.begin("gpio@d0000");
    f.cells("reg", &[reg(0xd_0000, 0xc000), reg(0xe_0000, 0xc000), reg(0xf_0000, 0xc000)].concat());
    f.str("compatible", "raspberrypi,rp1-gpio");
    f.cells("interrupts", &[0, 4, 1, 4, 2, 4]);
    f.empty("gpio-controller");
    f.cells("#gpio-cells", &[2]);
    f.empty("interrupt-controller");
    f.cells("#interrupt-cells", &[2]);
    f.cells("gpio-ranges", &[PH_RP1_GPIO, 0, 0, 54]);
    f.str("status", "okay");
    f.strs("gpio-line-names", &GPIO_NAMES);
    f.cells("phandle", &[PH_RP1_GPIO]);
    f.begin("usb_vbus_pins");
    f.str("function", "vbus1");
    f.strs("pins", &["gpio42", "gpio43"]);
    f.cells("phandle", &[PH_USB_VBUS_PINS]);
    f.end();
    f.end();

    f.begin("ethernet@100000");
    f.cells("reg", &reg(0x10_0000, 0x4000));
    f.strs("compatible", &["raspberrypi,rp1-gem", "cdns,macb"]);
    f.cells("#address-cells", &[1]);
    f.cells("#size-cells", &[0]);
    f.cells("interrupts", &[crate::rp1::INT_ETH as u32, 4]);
    f.cells("clocks", &[PH_RP1_CLOCKS, 0x0c, PH_RP1_CLOCKS, 0x0c, PH_RP1_CLOCKS, 0x1d, PH_RP1_CLOCKS, 0x10]);
    f.strs("clock-names", &["pclk", "hclk", "tsu_clk", "tx_clk"]);
    f.str("phy-mode", "rgmii-id");
    f.prop("cdns,aw2w-max-pipe", &[8]);
    f.prop("cdns,ar2r-max-pipe", &[8]);
    f.empty("cdns,use-aw2b-fill");
    f.prop("local-mac-address", &MAC);
    f.str("status", "okay");
    f.cells("phy-handle", &[PH_PHY1]);
    f.cells("phy-reset-gpios", &[PH_RP1_GPIO, 32, 1]);
    f.cells("phy-reset-duration", &[5]);
    f.begin("ethernet-phy@1");
    f.cells("reg", &[1]);
    f.empty("brcm,powerdown-enable");
    f.cells("phandle", &[PH_PHY1]);
    f.end();
    f.end();

    for (k, (o, irq)) in [(0x20_0000u32, crate::rp1::INT_USBHOST0), (0x30_0000, crate::rp1::INT_USBHOST1)].into_iter().enumerate() {
        f.begin(&format!("usb@{o:x}"));
        f.cells("reg", &reg(o, 0x10_0000));
        f.str("compatible", "snps,dwc3");
        f.str("dr_mode", "host");
        f.empty("usb3-lpm-capable");
        f.prop("snps,axi-pipe-limit", &[8]);
        f.empty("snps,dis_rxdet_inp3_quirk");
        f.empty("snps,enhanced-nak-fs-quirk");
        f.empty("snps,parkmode-disable-ss-quirk");
        f.empty("snps,parkmode-disable-fsls-quirk");
        f.prop("snps,tx-max-burst", &[8]);
        f.prop("snps,tx-thr-num-pkt", &[2]);
        f.cells("interrupts", &[irq as u32, 1]);
        f.str("status", "okay");
        if k == 0 {
            f.cells("pinctrl-0", &[PH_USB_VBUS_PINS]);
            f.str("pinctrl-names", "default");
        }
        f.end();
    }

    f.end();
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
