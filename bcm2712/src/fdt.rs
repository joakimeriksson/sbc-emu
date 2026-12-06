//! The Raspberry Pi 5's own device tree (`bcm2712-rpi-5-b.dtb` from the boot partition, or the
//! one `--dtb` names), adjusted as the Pi 5's firmware adjusts it before Linux starts: the
//! board's model string, `/memory` (the emulated RAM), `/chosen` (the firmware's base boot
//! arguments followed by `cmdline.txt`, the initramfs), `/system` (revision code and serial
//! number). Every device this machine does not model is marked `status = "disabled"`
//! (`UNMODELLED`), so Linux does not probe hardware that is not there; each entry says which
//! step of the board's plan brings it back.
use emu_core::fdt::Node;

/// What the firmware puts into the tree.
pub struct BootInfo<'a> {
    pub model: &'a str,
    pub revision: u32,
    pub serial: u64,
    /// RAM from physical 0
    pub ram: u64,
    /// `cmdline.txt` (or `--append`), after the tree's own base arguments
    pub cmdline: &'a str,
    pub initrd: Option<(u64, u64)>,
    /// cores to keep (`--smp`); the tree's other `cpu@` nodes are removed
    pub cpus: u32,
}

/// The stock tree's nodes this machine does not model (path, why it is off). They are disabled
/// as nodes, not deleted: phandles to them stay valid. Children of a disabled node are not
/// probed either (the `/axi/pcie@1000120000` node carries RP1 and everything on it).
pub const UNMODELLED: &[(&str, &str)] = &[
    // the PCIe root complexes, their MSI controllers and resets: step b (PCIe and RP1: Ethernet,
    // USB, the 40-pin GPIO, I2C, SPI, the other UARTs)
    ("/axi/pcie@1000100000", "PCIe 1 (the external connector): step b"),
    ("/axi/pcie@1000110000", "PCIe 2: step b"),
    ("/axi/pcie@1000120000", "PCIe to RP1 (Ethernet, USB, GPIO, I2C, SPI, UARTs): step b"),
    ("/axi/msi-controller@1000130000", "PCIe MSI: step b"),
    ("/axi/msi-controller@1000131000", "PCIe MSI: step b"),
    ("/soc@107c000000/reset-controller@119500", "PCIe rescal reset: step b"),
    ("/soc@107c000000/reset-controller@1504318", "brcmstb reset controller (PCIe, USB): step b"),
    ("/rp1_firmware", "RP1's firmware mailbox: step b"),
    ("/leds/led-pwr", "the power LED is on RP1's GPIO: step b"),
    ("/cam0_reg", "camera regulators on RP1's GPIO: not planned"),
    ("/cam1_reg", "camera regulators on RP1's GPIO: not planned"),
    ("/soc@107c000000/nvmem", "OTP through the firmware (the Ethernet MAC address): step b"),
    // the SoC's GPIO bank (power button, Wi-Fi and Bluetooth enables) and its interrupt parent
    ("/soc@107c000000/gpio@7d508500", "the SoC's GPIO bank (WL_ON, BT_ON, the power button): step b"),
    ("/soc@107c000000/interrupt-controller@7d508400", "the GPIO bank's interrupt controller: step b"),
    ("/pwr_button", "power button on the SoC's GPIO: step b"),
    // Wi-Fi and Bluetooth
    ("/axi/mmc@1100000", "SDIO to the CYW43455 Wi-Fi: step c"),
    ("/wl-on-reg", "Wi-Fi power: step c"),
    ("/soc@107c000000/serial@7d50c000", "UART to the Bluetooth controller: step c"),
    // the boot EEPROM's SPI: the stock config.txt turns it off too ([pi5] dtoverlay=nospi10)
    ("/soc@107c000000/spi@7d004000", "SPI to the boot EEPROM (config.txt's nospi10 overlay)"),
    ("/axi/dma@10000", "the 32-bit DMA controller (its users are off)"),
    ("/axi/dma@10600", "the 40-bit DMA controller (its users are off)"),
    // display, video, camera, GPU: not in the plan (the robot's head computer is headless)
    ("/soc@107c000000/pixelvalve@7c410000", "display: not planned"),
    ("/soc@107c000000/pixelvalve@7c411000", "display: not planned"),
    ("/soc@107c000000/mop@7c500000", "display: not planned"),
    ("/soc@107c000000/moplet@7c501000", "display: not planned"),
    ("/soc@107c000000/interrupt-controller@7c502000", "display: not planned"),
    ("/soc@107c000000/clock@7c700000", "HDMI clocks: not planned"),
    ("/soc@107c000000/i2c@7d508200", "HDMI DDC: not planned"),
    ("/soc@107c000000/i2c@7d508280", "HDMI DDC: not planned"),
    ("/soc@107c000000/interrupt-controller@7d508380", "HDMI DDC interrupts: not planned"),
    ("/soc@107c000000/hdmi@7c701400", "HDMI: not planned"),
    ("/soc@107c000000/hdmi@7c706400", "HDMI: not planned"),
    ("/soc@107c000000/intc@7d503000", "the firmware display's interrupt controller: not planned"),
    ("/soc@107c000000/fb", "the firmware framebuffer: not planned"),
    ("/axi/iommu@5100", "display and camera IOMMUs: not planned"),
    ("/axi/iommu@5200", "display and camera IOMMUs: not planned"),
    ("/axi/iommu@5280", "display and camera IOMMUs: not planned"),
    ("/axi/iommuc@5b00", "display and camera IOMMUs: not planned"),
    ("/axi/syscon@400018", "the display arbiter: not planned"),
    ("/axi/usb@480000", "the USB-C port's DWC2 OTG controller: not planned"),
    ("/axi/codec@800000", "HEVC decoder: not planned"),
    ("/axi/pisp_be@880000", "camera ISP: not planned"),
    ("/axi/v3d@2000000", "V3D 7.1 GPU: not planned"),
    // the real-time clock is the firmware's (through the mailbox): a later step
    ("/soc@107c000000/rpi_rtc", "the firmware's real-time clock: a later step"),
    // the cores' performance monitors: the CPU model has none
    ("/arm-pmu", "the CPU model has no PMU"),
];

/// The node at `path` (`/a@1/b`: exact node names from the root).
pub fn find_mut<'a>(root: &'a mut Node, path: &str) -> Option<&'a mut Node> {
    let mut n = root;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        n = n.children.iter_mut().find(|c| c.name == part)?;
    }
    Some(n)
}

pub fn find<'a>(root: &'a Node, path: &str) -> Option<&'a Node> {
    let mut n = root;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        n = n.children.iter().find(|c| c.name == part)?;
    }
    Some(n)
}

/// A property as a string (the first one of a string list).
pub fn prop_str(n: &Node, name: &str) -> Option<String> {
    let v = n.prop(name)?;
    Some(String::from_utf8_lossy(v.split(|&b| b == 0).next().unwrap_or_default()).into_owned())
}

/// Whether a node is enabled (no `status`, or `okay`/`ok`).
pub fn enabled(n: &Node) -> bool { prop_str(n, "status").is_none_or(|s| s == "okay" || s == "ok") }

/// Patch the stock tree as the firmware does (see the module documentation). Returns the
/// blob and the paths of `UNMODELLED` nodes this tree does not have (a later tree may have
/// renamed one: the caller reports them).
pub fn prepare(stock: &[u8], b: &BootInfo) -> Result<(Vec<u8>, Vec<&'static str>), String> {
    let mut root = Node::parse(stock)?;
    let compatible = root.prop("compatible").unwrap_or_default();
    if !compatible.split(|&c| c == 0).any(|c| c == b"brcm,bcm2712") {
        return Err("the device tree is not for a BCM2712 board (bcm2712-rpi-5-b.dtb is the Raspberry Pi 5's)".into());
    }
    root.set_str("model", b.model);
    // two address and two size cells at the root
    let memory = root.child_mut("memory");
    memory.set_str("device_type", "memory");
    memory.set_cells("reg", &[0, 0, (b.ram >> 32) as u32, b.ram as u32]);
    let chosen = root.child_mut("chosen");
    // the firmware keeps the tree's own arguments in front of cmdline.txt's
    let base = prop_str(chosen, "bootargs").unwrap_or_default();
    let args = if base.is_empty() { b.cmdline.to_string() } else if b.cmdline.is_empty() { base } else { format!("{base} {}", b.cmdline) };
    chosen.set_str("bootargs", &args);
    if let Some((start, end)) = b.initrd {
        chosen.set_cells("linux,initrd-start", &[(start >> 32) as u32, start as u32]);
        chosen.set_cells("linux,initrd-end", &[(end >> 32) as u32, end as u32]);
    }
    let system = root.child_mut("system");
    system.set_cells("linux,revision", &[b.revision]);
    system.set_cells("linux,serial", &[(b.serial >> 32) as u32, b.serial as u32]);
    let mut missing = Vec::new();
    for &(path, _) in UNMODELLED {
        match find_mut(&mut root, path) {
            Some(n) => n.set_str("status", "disabled"),
            None => missing.push(path),
        }
    }
    // --smp: the cores past the count are not there
    if let Some(cpus) = find_mut(&mut root, "/cpus") {
        cpus.children.retain(|c| {
            let Some(k) = c.name.strip_prefix("cpu@").and_then(|r| u32::from_str_radix(r, 16).ok()) else { return true };
            k < b.cpus
        });
    }
    Ok((root.to_blob(), missing))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use emu_core::fdt::Fdt;

    /// A small tree shaped like the stock one: the root's compatible, `/chosen` with its base
    /// arguments, four cores, the SoC bus with the console and a few of the nodes that go off.
    pub(crate) fn stock_like() -> Vec<u8> {
        let mut f = Fdt::default();
        f.begin("");
        f.strs("compatible", &["raspberrypi,5-model-b", "brcm,bcm2712"]);
        f.cells("#address-cells", &[2]);
        f.cells("#size-cells", &[2]);
        f.str("model", "Raspberry Pi 5");
        f.begin("cpus");
        for k in 0..4 { f.begin(&format!("cpu@{k}")); f.str("device_type", "cpu"); f.cells("reg", &[k << 8]); f.end(); }
        f.begin("l3-cache"); f.end();
        f.end();
        f.begin("soc@107c000000");
        f.begin("serial@7d001000"); f.str("status", "okay"); f.end();
        f.begin("serial@7d50c000"); f.str("status", "okay"); f.begin("bluetooth"); f.end(); f.end();
        f.begin("gpio@7d508500"); f.end();
        f.end();
        f.begin("axi");
        f.begin("pcie@1000120000"); f.begin("rp1"); f.begin("serial@30000"); f.end(); f.end(); f.end();
        f.end();
        f.begin("memory@0"); f.str("device_type", "memory"); f.cells("reg", &[0, 0, 0, 0x2800_0000]); f.end();
        f.begin("chosen"); f.str("bootargs", "reboot=w coherent_pool=1M 8250.nr_uarts=1"); f.str("stdout-path", "serial10:115200n8"); f.end();
        f.end();
        f.finish()
    }

    #[test]
    fn the_firmware_adjustments() {
        let b = BootInfo { model: "Raspberry Pi 5 Model B Rev 1.0", revision: 0xc0_4170, serial: 0x1122_3344_5566_7788, ram: 4 << 30,
                           cmdline: "console=ttyAMA10,115200 root=/dev/mmcblk0p2", initrd: Some((0x400_0000, 0x500_0000)), cpus: 2 };
        let (blob, missing) = prepare(&stock_like(), &b).unwrap();
        let t = Node::parse(&blob).unwrap();
        assert_eq!(prop_str(&t, "model").as_deref(), Some("Raspberry Pi 5 Model B Rev 1.0"));
        assert_eq!(find(&t, "/memory@0").unwrap().prop("reg").unwrap(), &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0][..]);
        let chosen = find(&t, "/chosen").unwrap();
        assert_eq!(prop_str(chosen, "bootargs").as_deref(), Some("reboot=w coherent_pool=1M 8250.nr_uarts=1 console=ttyAMA10,115200 root=/dev/mmcblk0p2"));
        assert_eq!(chosen.prop("linux,initrd-end").unwrap(), &[0, 0, 0, 0, 0x05, 0, 0, 0][..]);
        assert_eq!(prop_str(chosen, "stdout-path").as_deref(), Some("serial10:115200n8"));
        assert_eq!(find(&t, "/system").unwrap().prop("linux,revision").unwrap(), &[0, 0xc0, 0x41, 0x70][..]);
        // the console stays, what is not modelled goes off (with what hangs below it)
        assert!(enabled(find(&t, "/soc@107c000000/serial@7d001000").unwrap()));
        for p in ["/soc@107c000000/serial@7d50c000", "/soc@107c000000/gpio@7d508500", "/axi/pcie@1000120000"] {
            assert!(!enabled(find(&t, p).unwrap()), "{p}");
        }
        assert!(missing.contains(&"/axi/v3d@2000000") && !missing.contains(&"/axi/pcie@1000120000"));
        // --smp 2: two cores left, the cache node stays
        let names: Vec<&str> = find(&t, "/cpus").unwrap().children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["cpu@0", "cpu@1", "l3-cache"]);
    }

    #[test]
    fn another_soc_is_refused() {
        let mut f = Fdt::default();
        f.begin("");
        f.strs("compatible", &["raspberrypi,4-model-b", "brcm,bcm2711"]);
        f.end();
        let b = BootInfo { model: "", revision: 0, serial: 0, ram: 1 << 30, cmdline: "", initrd: None, cpus: 4 };
        assert!(prepare(&f.finish(), &b).unwrap_err().contains("BCM2712"));
    }
}
