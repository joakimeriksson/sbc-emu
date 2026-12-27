//! The Raspberry Pi 5's own device tree (`bcm2712-rpi-5-b.dtb` from the boot partition, or the
//! one `--dtb` names), adjusted as the Pi 5's firmware adjusts it before Linux starts: the
//! board's model string, `/memory` (the emulated RAM), `/chosen` (the firmware's base boot
//! arguments followed by `cmdline.txt`, the initramfs), `/system` (revision code and serial
//! number), the Ethernet port's and the Wi-Fi's MAC addresses. Every device this machine does not model is marked
//! `status = "disabled"` (`UNMODELLED`, and in the RP1 every block but `RP1_MODELLED`), so
//! Linux does not probe hardware that is not there; each entry says which step of the board's
//! plan brings it back. `pcie2` loses its reset controllers (`PCIE2`).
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
/// probed either.
pub const UNMODELLED: &[(&str, &str)] = &[
    // the other two PCIe root complexes (`pcie2`, with the RP1, is modelled) and their MSI
    // controller; the reset controllers `pcie2` names are taken out of its node (`PCIE2`)
    ("/axi/pcie@1000100000", "PCIe 0 (nothing on it on the Pi 5): not planned"),
    ("/axi/pcie@1000110000", "PCIe 1 (the external FPC connector, an M.2 HAT): later"),
    ("/axi/msi-controller@1000131000", "MIP1, the MSI controller of PCIe 1: later"),
    ("/soc@107c000000/reset-controller@119500", "PCIe rescal reset: pcie2's bridge resets through its own register"),
    ("/soc@107c000000/reset-controller@1504318", "brcmstb reset controller: pcie2's bridge resets through its own register"),
    ("/rp1_firmware", "the RP1's firmware mailbox (its PIO's driver uses it): later"),
    ("/cam0_reg", "camera regulators on RP1's GPIO: not planned"),
    ("/cam1_reg", "camera regulators on RP1's GPIO: not planned"),
    ("/soc@107c000000/nvmem", "OTP through the firmware (the MAC address is written into the tree instead): later"),
    // the SoC's GPIO bank is modelled (WL_ON powers the Wi-Fi), the button on it is not
    ("/pwr_button", "power button on the SoC's GPIO (nothing presses it): step c"),
    // the CYW43455's Wi-Fi is on (`sdio2`, `wl-on-reg`); its Bluetooth is not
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

/// `pcie2`, the root complex the RP1 is on, and the RP1's subtree.
pub const PCIE2: &str = "/axi/pcie@1000120000";
pub const RP1: &str = "/axi/pcie@1000120000/rp1";
pub const RP1_ETH: &str = "/axi/pcie@1000120000/rp1/ethernet@100000";

/// The RP1's blocks this machine models (`crate::rp1`); every other child of the `rp1` node is
/// disabled: its UARTs, SPI and I2C controllers, PWM, I2S and audio, the ADC, PIO, its DMA
/// controller (`dw-axi-dmac`, only the disabled blocks use it), the firmware mailbox, SDIO,
/// camera and display blocks. `sram@400000` is BAR2's SRAM, `gpiomem@d0000` maps the GPIO's
/// registers for user space (`/dev/gpiomem0`).
pub const RP1_MODELLED: &[&str] = &["clocks@18000", "gpio@d0000", "gpiomem@d0000", "ethernet@100000", "usb@200000", "usb@300000", "sram@400000"];

/// The Ethernet port's MAC address. On the board the firmware writes the one in the OTP into
/// `local-mac-address` (the stock tree has zeros); this one has Raspberry Pi Ltd's OUI,
/// 2c:cf:67.
pub const MAC: [u8; 6] = [0x2c, 0xcf, 0x67, 0x00, 0x00, 0x05];

/// The CYW43455's Wi-Fi under `sdio2`, and its MAC address: the firmware writes the board's
/// second address into `local-mac-address` (zeros in the stock tree), the Ethernet port's plus
/// one, as brcmfmac then uses it in place of the chip's own.
pub const WIFI: &str = "/axi/mmc@1100000/wifi@1";
pub const WIFI_MAC: [u8; 6] = [0x2c, 0xcf, 0x67, 0x00, 0x00, 0x06];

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
    // pcie2: its resets (`rescal`, `bridge`) are the two reset controllers that are off, which
    // the driver would wait for for ever; without the property it takes the bridge out of reset
    // through RGR1_SW_INIT_1 (`pcie-brcmstb`: the reset controls are optional)
    match find_mut(&mut root, PCIE2) {
        Some(n) => n.props.retain(|(k, _)| k != "resets" && k != "reset-names"),
        None => missing.push(PCIE2),
    }
    match find_mut(&mut root, RP1) {
        Some(rp1) => {
            for c in rp1.children.iter_mut().filter(|c| !RP1_MODELLED.contains(&c.name.as_str())) { c.set_str("status", "disabled"); }
        }
        None => missing.push(RP1),
    }
    match find_mut(&mut root, RP1_ETH) {
        Some(eth) => eth.set("local-mac-address", MAC.to_vec()),
        None => missing.push(RP1_ETH),
    }
    match find_mut(&mut root, WIFI) {
        Some(wifi) => wifi.set("local-mac-address", WIFI_MAC.to_vec()),
        None => missing.push(WIFI),
    }
    // the CMA pool's size: the stock tree gives it in one cell under a node of two size cells
    // (Linux: "invalid reg property size in 'linux,cma' - firmware out-of-date?"); the firmware
    // writes it in two
    if let Some(cma) = find_mut(&mut root, CMA) {
        let one = cma.prop("size").and_then(|v| <[u8; 4]>::try_from(v).ok()).map(u32::from_be_bytes);
        if let Some(size) = one {
            cma.set_cells("size", &[0, size]);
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

/// The CMA pool (`reserved-memory`, two address and two size cells).
const CMA: &str = "/reserved-memory/linux,cma";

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
        f.begin("mmc@1100000"); f.str("status", "okay"); f.begin("wifi@1"); f.prop("local-mac-address", &[0; 6]); f.end(); f.end();
        f.begin("pcie@1000120000");
        f.cells("resets", &[0x23, 0x24, 0x2c]);
        f.strs("reset-names", &["rescal", "bridge"]);
        f.str("status", "okay");
        f.begin("rp1");
        f.begin("serial@30000"); f.str("status", "disabled"); f.end();
        f.begin("dma@188000"); f.str("status", "okay"); f.end();
        f.begin("ethernet@100000"); f.prop("local-mac-address", &[0; 6]); f.str("status", "okay"); f.begin("ethernet-phy@1"); f.end(); f.end();
        f.begin("usb@200000"); f.str("status", "okay"); f.end();
        f.end();
        f.end();
        f.begin("pcie@1000110000"); f.end();
        f.end();
        f.begin("memory@0"); f.str("device_type", "memory"); f.cells("reg", &[0, 0, 0, 0x2800_0000]); f.end();
        f.begin("chosen"); f.str("bootargs", "reboot=w coherent_pool=1M 8250.nr_uarts=1"); f.str("stdout-path", "serial10:115200n8"); f.end();
        f.begin("reserved-memory"); f.cells("#address-cells", &[2]); f.cells("#size-cells", &[2]);
        f.begin("linux,cma"); f.str("compatible", "shared-dma-pool"); f.cells("size", &[0x400_0000]); f.end();
        f.end();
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
        assert_eq!(find(&t, "/reserved-memory/linux,cma").unwrap().prop("size").unwrap(), &[0, 0, 0, 0, 0x04, 0, 0, 0][..], "the CMA size in two cells");
        assert_eq!(find(&t, "/system").unwrap().prop("linux,revision").unwrap(), &[0, 0xc0, 0x41, 0x70][..]);
        // the console stays, what is not modelled goes off (with what hangs below it)
        assert!(enabled(find(&t, "/soc@107c000000/serial@7d001000").unwrap()));
        for p in ["/soc@107c000000/serial@7d50c000", "/axi/pcie@1000110000"] {
            assert!(!enabled(find(&t, p).unwrap()), "{p}");
        }
        // the Wi-Fi: its host, the SoC's GPIO bank (WL_ON) on, the chip with the board's second MAC
        for p in ["/axi/mmc@1100000", "/soc@107c000000/gpio@7d508500"] { assert!(enabled(find(&t, p).unwrap()), "{p}"); }
        assert_eq!(find(&t, WIFI).unwrap().prop("local-mac-address").unwrap(), WIFI_MAC);
        assert!(missing.contains(&"/axi/v3d@2000000") && !missing.contains(&PCIE2) && !missing.contains(&RP1_ETH));
        // pcie2 and the RP1's modelled blocks stay on; pcie2 without its resets; the RP1's other
        // blocks go off; the MAC address is the board's
        let pcie2 = find(&t, PCIE2).unwrap();
        assert!(enabled(pcie2) && pcie2.prop("resets").is_none() && pcie2.prop("reset-names").is_none());
        for p in ["ethernet@100000", "usb@200000"] { assert!(enabled(find(&t, &format!("{RP1}/{p}")).unwrap()), "{p}"); }
        for p in ["serial@30000", "dma@188000"] { assert!(!enabled(find(&t, &format!("{RP1}/{p}")).unwrap()), "{p}"); }
        assert_eq!(find(&t, RP1_ETH).unwrap().prop("local-mac-address").unwrap(), MAC);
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
