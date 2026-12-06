use bcm2711::gic::Gic;

/// Linux's GICv2 bring-up, then a level SPI and an SGI between two CPUs.
#[test]
fn spi_and_sgi() {
    let mut g = Gic::with_cpus(2);
    let mask = g.dist_read(0, 0x800) & 0xff;
    assert_eq!(mask, 1);
    for i in (32..256).step_by(4) { g.dist_write(0, 0x800 + i as u64, 0x0101_0101); g.dist_write(0, 0x400 + i as u64, 0xa0a0_a0a0); }
    g.dist_write(0, 0x000, 1);
    for c in 0..2 { g.cpu_write(c, 0x04, 0xf0); g.cpu_write(c, 0x00, 1); g.dist_write(c, 0x100, 0xffff); }
    g.dist_write(0, 0x104, 1 << 1); // enable SPI 33 (the mailbox)
    g.set_level(33, true);
    assert!(g.irq_out(0));
    assert!(!g.irq_out(1));
    assert_eq!(g.cpu_read(0, 0x0c), 33);
    g.set_level(33, false);
    g.cpu_write(0, 0x10, 33);
    assert!(!g.irq_out(0));
    // CPU 0 sends SGI 1 to CPU 1
    g.dist_write(0, 0xf00, (2 << 16) | 1);
    assert!(!g.irq_out(0));
    assert!(g.irq_out(1));
    assert_eq!(g.cpu_read(1, 0x0c), 1);
    g.cpu_write(1, 0x10, 1);
    assert!(!g.irq_out(1));
}

/// The BCM2712's GIC-400 has more interrupt IDs than the BCM2711's: its SD card is SPI 0x111
/// (ID 305). GICD_TYPER says how many there are; the Pi 4's 256 and its snapshot layout stay.
#[test]
fn more_lines_for_the_bcm2712() {
    let pi4 = Gic::with_cpus(4);
    assert_eq!(pi4.dist_read(0, 0x004) & 0x1f, 7, "256 IDs");
    let mut g = Gic::with_lines(4, 32 + 0x114 + 1);
    assert_eq!(g.lines(), 320);
    assert_eq!(g.dist_read(0, 0x004), 9 | (3 << 5), "320 IDs, four CPU interfaces");
    let id = 32 + 0x111;
    g.dist_write(0, (0x800 + id as u64) & !3, 1 << (8 * (id % 4)));
    g.dist_write(0, (0x400 + id as u64) & !3, 0xa0 << (8 * (id % 4)));
    g.dist_write(0, 0x000, 1);
    g.cpu_write(0, 0x04, 0xf0);
    g.cpu_write(0, 0x00, 1);
    g.dist_write(0, 0x100 + (id / 32 * 4) as u64, 1 << (id % 32));
    assert_eq!(g.dist_read(0, 0x100 + (id / 32 * 4) as u64), 1 << (id % 32), "enable bit reads back");
    g.set_level(id, true);
    assert!(g.irq_out(0));
    assert_eq!(g.cpu_read(0, 0x0c), id as u32);
    g.cpu_write(0, 0x10, id as u32);
    g.set_level(id, false);
    assert!(!g.irq_out(0));
    // past the last ID: nothing is stored
    g.dist_write(0, 0x100 + (320 / 32 * 4), u32::MAX);
    assert_eq!(g.dist_read(0, 0x100 + (320 / 32 * 4)), 0);
    // a snapshot holds the distributor's own IDs and restores into one of the same size
    let mut w = emu_core::snap::W::default();
    g.save_state(&mut w);
    let mut h = Gic::with_lines(4, 320);
    h.load_state(&mut emu_core::snap::R::new(&w.0)).unwrap();
    assert_eq!(h.dist_read(0, 0x100 + (id / 32 * 4) as u64), 1 << (id % 32));
    let mut w4 = emu_core::snap::W::default();
    pi4.save_state(&mut w4);
    assert!(w4.0.len() < w.0.len());
}
