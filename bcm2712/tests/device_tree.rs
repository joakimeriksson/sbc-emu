//! The generated device tree is the stock one, reduced: every device node it has is at the same
//! path in Raspberry Pi's `bcm2712-rpi-5-b.dtb` with the same compatible, address and
//! interrupts, so Linux binds the same drivers and names the devices as on the board.
use bcm2712::boot;
use emu_core::fdt::Node;

fn generated() -> Node {
    Node::parse(&boot::device_tree(2 << 30, 4, boot::DEFAULT_CMDLINE, Some((boot::INITRD, boot::INITRD + 0x1000)))).unwrap()
}

fn at<'a>(root: &'a Node, path: &str) -> Option<&'a Node> {
    path.split('/').filter(|s| !s.is_empty()).try_fold(root, |n, name| n.children.iter().find(|c| c.name == name))
}

fn cells(n: &Node, prop: &str) -> Vec<u32> {
    n.prop(prop).unwrap_or_else(|| panic!("{}: no {prop}", n.name)).chunks(4).map(|c| u32::from_be_bytes(c.try_into().unwrap())).collect()
}

fn string(n: &Node, prop: &str) -> String { String::from_utf8_lossy(n.prop(prop).unwrap()).trim_end_matches('\0').to_string() }

#[test]
fn the_reduced_tree_has_the_modelled_devices_and_no_pcie() {
    let t = generated();
    assert_eq!(t.prop("compatible").unwrap(), b"raspberrypi,5-model-b\0brcm,bcm2712\0");
    assert!(string(&t, "model").starts_with("Raspberry Pi 5 Model B"));
    let uart = at(&t, boot::UART10_PATH).expect("uart10");
    assert_eq!(cells(uart, "reg"), [0x7d00_1000, 0x200]);
    assert_eq!(cells(uart, "interrupts"), [0, 121, 4]);
    assert_eq!(string(at(&t, "/aliases").unwrap(), "serial10"), boot::UART10_PATH);
    assert_eq!(string(at(&t, "/chosen").unwrap(), "stdout-path"), "serial10:115200n8");
    let gic = at(&t, "/soc@107c000000/interrupt-controller@7fff9000").unwrap();
    assert_eq!(string(gic, "compatible"), "arm,gic-400");
    let cpus = at(&t, "/cpus").unwrap();
    let regs: Vec<u32> = cpus.children.iter().filter(|c| c.name.starts_with("cpu@")).map(|c| cells(c, "reg")[0]).collect();
    assert_eq!(regs, [0, 0x100, 0x200, 0x300]);
    // no PCIe, no RP1 (phase 8b)
    assert!(at(&t, "/axi").is_none());
    assert_eq!(cells(at(&t, "/memory@0").unwrap(), "reg"), [0, 0, 0, 0x8000_0000]);
}

/// Needs the stock DTB of `scripts/pi5-fixture.sh` (`CACHE`, default `cache/`); skipped without it.
#[test]
fn every_generated_device_matches_the_stock_dtb() {
    let dir = std::env::var("CACHE").unwrap_or(concat!(env!("CARGO_MANIFEST_DIR"), "/../cache").into()) + "/pi5";
    let Ok(blob) = std::fs::read(format!("{dir}/bcm2712-rpi-5-b.dtb")) else {
        eprintln!("no stock device tree in {dir}: skipped");
        return;
    };
    let stock = Node::parse(&blob).unwrap();
    let ours = generated();
    assert_eq!(ours.prop("compatible"), stock.prop("compatible"));
    for path in ["/soc@107c000000", "/timer", "/psci"] {
        let (a, b) = (at(&ours, path).unwrap(), at(&stock, path).unwrap_or_else(|| panic!("{path} not in the stock DT")));
        for prop in ["compatible", "ranges", "interrupts", "method"] {
            assert_eq!(a.prop(prop), b.prop(prop), "{path}: {prop}");
        }
    }
    let soc = at(&ours, "/soc@107c000000").unwrap();
    for dev in &soc.children {
        let path = format!("/soc@107c000000/{}", dev.name);
        let s = at(&stock, &path).unwrap_or_else(|| panic!("{path} not in the stock DT"));
        assert_eq!(dev.prop("compatible"), s.prop("compatible"), "{path}: compatible");
        // the GIC: the distributor and CPU interface (the stock tree adds GICH and GICV)
        let (ours_reg, stock_reg) = (cells(dev, "reg"), cells(s, "reg"));
        assert_eq!(ours_reg[..], stock_reg[..ours_reg.len()], "{path}: reg");
        assert_eq!(dev.prop("interrupts").is_some(), s.prop("interrupts").is_some() && dev.prop("interrupt-controller").is_none(), "{path}: interrupts");
        if let Some(i) = dev.prop("interrupts") { assert_eq!(Some(i), s.prop("interrupts"), "{path}: interrupts"); }
        if let Some(p) = dev.prop("arm,primecell-periphid") { assert_eq!(Some(p), s.prop("arm,primecell-periphid")); }
    }
    for alias in ["serial10", "uart10", "console"] {
        assert_eq!(at(&ours, "/aliases").unwrap().prop(alias), at(&stock, "/aliases").unwrap().prop(alias), "alias {alias}");
    }
    // the cores: names, MPIDRs, caches
    for k in 0..4 {
        let path = format!("/cpus/cpu@{k}");
        let (a, b) = (at(&ours, &path).unwrap(), at(&stock, &path).unwrap());
        for prop in ["compatible", "reg", "enable-method", "d-cache-size", "d-cache-sets", "i-cache-size", "i-cache-sets"] {
            assert_eq!(a.prop(prop), b.prop(prop), "{path}: {prop}");
        }
        let (a, b) = (at(a, "l2-cache").unwrap(), at(b, "l2-cache").unwrap());
        assert_eq!((a.prop("cache-size"), a.prop("cache-sets")), (b.prop("cache-size"), b.prop("cache-sets")), "{path}: L2");
    }
    // the UART clock's rate
    let clk = |t: &Node| cells(at(t, "/clocks/clk-uart").unwrap(), "clock-frequency");
    assert_eq!(clk(&ours), clk(&stock));
}
