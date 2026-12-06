//! The Raspberry Pi 5's own device tree (`bcm2712-rpi-5-b.dtb`) as `bcm2712::fdt::prepare`
//! leaves it for the RP1: `pcie2`, MIP0 and the RP1's modelled blocks on, everything else in the
//! RP1 off, and the addresses, interrupts and windows the tree gives are the ones the models use.
//! Needs the stock tree in `CACHE/pi5` (default `cache/`; `scripts/pi5-kernel.txt` says how to
//! take it from Raspberry Pi OS's boot partition); skipped without it.
use bcm2712::fdt::{self, enabled, find, BootInfo};
use bcm2712::{pcie, rp1};
use emu_core::fdt::Node;

fn stock() -> Option<Vec<u8>> {
    let dir = std::env::var("CACHE").unwrap_or(concat!(env!("CARGO_MANIFEST_DIR"), "/../cache").into()) + "/pi5";
    let path = format!("{dir}/bcm2712-rpi-5-b.dtb");
    let dtb = std::fs::read(&path).ok();
    if dtb.is_none() { eprintln!("no {path}: skipped"); }
    dtb
}

fn prepared(stock: &[u8]) -> (Node, Vec<&'static str>) {
    let b = BootInfo { model: bcm2712::MODEL, revision: 0xb0_4170, serial: 1, ram: 2 << 30, cmdline: "", initrd: None, cpus: 4 };
    let (blob, missing) = fdt::prepare(stock, &b).unwrap();
    (Node::parse(&blob).unwrap(), missing)
}

fn cells(n: &Node, prop: &str) -> Vec<u32> {
    n.prop(prop).unwrap_or_else(|| panic!("{}: no {prop}", n.name)).chunks(4).map(|c| u32::from_be_bytes(c.try_into().unwrap())).collect()
}

fn phandle(t: &Node, path: &str) -> u32 { cells(find(t, path).unwrap(), "phandle")[0] }

/// Every node the machine disables is in this tree, `pcie2` and MIP0 are on, `pcie2` has no
/// reset controllers, and in the RP1 exactly the modelled blocks are on.
#[test]
fn pcie2_mip0_and_the_modelled_rp1_blocks_are_on() {
    let Some(stock) = stock() else { return };
    let (t, missing) = prepared(&stock);
    assert!(missing.is_empty(), "the stock tree lacks {missing:?}");
    let pcie2 = find(&t, fdt::PCIE2).unwrap();
    assert!(enabled(pcie2));
    assert!(pcie2.prop("resets").is_none() && pcie2.prop("reset-names").is_none());
    let mip0 = find(&t, "/axi/msi-controller@1000130000").unwrap();
    assert!(enabled(mip0));
    assert_eq!(cells(pcie2, "msi-parent"), [phandle(&t, "/axi/msi-controller@1000130000")]);
    assert!(!enabled(find(&t, "/axi/pcie@1000110000").unwrap()) && !enabled(find(&t, "/axi/msi-controller@1000131000").unwrap()));
    let rp1n = find(&t, fdt::RP1).unwrap();
    for name in fdt::RP1_MODELLED { assert!(rp1n.children.iter().any(|c| c.name == *name), "the stock RP1 has no {name}"); }
    let on: Vec<&str> = rp1n.children.iter().filter(|c| enabled(c)).map(|c| c.name.as_str()).collect();
    let mut want: Vec<&str> = fdt::RP1_MODELLED.to_vec();
    want.sort_unstable();
    let mut got = on.clone();
    got.sort_unstable();
    assert_eq!(got, want, "the RP1's blocks that are on");
    // the stock tree has more blocks than that (I2C, SPI, UARTs, PWM, DMA, ...), all off now
    for off in ["i2c@74000", "spi@50000", "serial@30000", "pwm@9c000", "dma@188000", "adc@c8000", "pio@178000", "mailbox@8000"] {
        assert!(!enabled(rp1n.children.iter().find(|c| c.name == off).unwrap_or_else(|| panic!("{off}"))), "{off}");
    }
    // the power LED is on RP1 GPIO 44 (RP1_STAT_LED): on again
    let led = find(&t, "/leds/led-pwr").unwrap();
    assert!(enabled(led));
    assert_eq!(cells(led, "gpios")[..2], [phandle(&t, &format!("{}/gpio@d0000", fdt::RP1)), 44]);
}

/// The addresses, windows and interrupts of the stock tree are the models': `pcie2`'s
/// registers, its outbound window to the RP1's BARs and the RP1's view of RAM and MIP0, MIP0's
/// SPIs, the RP1 blocks' BAR1 offsets and RP1 interrupt numbers; the Ethernet port's MAC and PHY.
#[test]
fn the_tree_and_the_models_agree() {
    let Some(stock) = stock() else { return };
    let (t, _) = prepared(&stock);
    let pcie2 = find(&t, fdt::PCIE2).unwrap();
    assert_eq!(cells(pcie2, "reg"), [(pcie::BASE >> 32) as u32, pcie::BASE as u32, 0, pcie::SIZE as u32]);
    // ranges: PCI memory 0 at CPU 0x1f_0000_0000 (the first entry: flags, PCI address, CPU address, size)
    let ranges = cells(pcie2, "ranges");
    assert_eq!(ranges[..6], [0x0200_0000, 0, 0, (pcie::MEM_CPU >> 32) as u32, pcie::MEM_CPU as u32, 0]);
    // dma-ranges: RAM (CPU 0) at PCI 0x10_0000_0000; MIP0's message window at PCI 0xff_ffff_f000
    let dma = cells(pcie2, "dma-ranges");
    assert_eq!(dma[7..12], [0x4300_0000, (rp1::gem::DMA_BASE >> 32) as u32, rp1::gem::DMA_BASE as u32, 0, 0]);
    assert_eq!(dma[14..19], [0x0300_0000, (pcie::MSI_PCI >> 32) as u32, pcie::MSI_PCI as u32, (pcie::mip::BASE >> 32) as u32, pcie::mip::BASE as u32]);
    let mip0 = find(&t, "/axi/msi-controller@1000130000").unwrap();
    assert_eq!(cells(mip0, "reg")[..4], [(pcie::mip::BASE >> 32) as u32, pcie::mip::BASE as u32, 0, pcie::mip::SIZE as u32]);
    assert_eq!(cells(mip0, "reg")[4..6], [(pcie::MSI_PCI >> 32) as u32, pcie::MSI_PCI as u32]);
    assert_eq!(cells(mip0, "msi-ranges")[2..], [pcie::mip::SPI_BASE as u32, 1, pcie::mip::VECTORS as u32]);
    // the RP1's bus address 0xc0_4000_0000 is PCI memory 0, where BAR1 is
    let rp1n = find(&t, fdt::RP1).unwrap();
    assert_eq!(cells(rp1n, "ranges")[..5], [0xc0, 0x4000_0000, 0x0200_0000, 0, 0]);
    let dev = |name: &str| find(&t, &format!("{}/{name}", fdt::RP1)).unwrap();
    let bar1 = |n: &Node| cells(n, "reg")[1] - 0x4000_0000;
    let eth = dev("ethernet@100000");
    assert_eq!((bar1(eth), cells(eth, "interrupts")[0] as usize), (0x10_0000, rp1::INT_ETH));
    assert_eq!(eth.prop("local-mac-address").unwrap(), fdt::MAC);
    assert_eq!(cells(eth, "phy-handle"), [cells(find(&t, &format!("{}/ethernet-phy@1", fdt::RP1_ETH)).unwrap(), "phandle")[0]]);
    assert_eq!((bar1(dev("usb@200000")), cells(dev("usb@200000"), "interrupts")[0] as usize), (0x20_0000, rp1::INT_USBHOST0));
    assert_eq!((bar1(dev("usb@300000")), cells(dev("usb@300000"), "interrupts")[0] as usize), (0x30_0000, rp1::INT_USBHOST1));
    let gpio = dev("gpio@d0000");
    assert_eq!(bar1(gpio), 0xd_0000);
    assert_eq!(cells(gpio, "interrupts"), [rp1::INT_IO_BANK0 as u32, 4, 1, 4, 2, 4]);
    let names = gpio.prop("gpio-line-names").unwrap().split(|&b| b == 0).filter(|s| !s.is_empty()).count();
    assert_eq!(names, rp1::gpio::NGPIO);
    assert_eq!(bar1(dev("sram@400000")), 0x40_0000);
    assert_eq!(cells(dev("sram@400000"), "reg")[3] as u64, rp1::BAR2_SIZE);
}
