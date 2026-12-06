//! A restored machine is the machine that was saved: both go on to the same state, byte for
//! byte (cores, devices, RAM).
use bcm2712::Machine;
use emu_core::Stop;

/// Run as a host would: idle time is skipped.
fn run(m: &mut Machine, insns: u64) {
    let end = m.instret() + insns;
    while m.instret() < end {
        match m.run((end - m.instret()).min(1_000_000)) {
            Stop::Budget => {}
            Stop::Idle(t) => m.idle_until(t),
            other => panic!("{other:?}"),
        }
    }
}

fn first_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    if a == b { return None; }
    Some(a.iter().zip(b).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len())))
}

/// Save `m`, let it go on for `insns`, and have `fresh` do the same from the snapshot.
fn check(m: &mut Machine, mut fresh: Machine, insns: u64, what: &str) {
    let file = m.save().unwrap();
    let saved = m.state();
    fresh.restore(&file).unwrap();
    assert_eq!(first_difference(&saved, &fresh.state()), None, "{what}: restored state");
    run(m, insns);
    run(&mut fresh, insns);
    assert_eq!(first_difference(&m.state(), &fresh.state()), None, "{what}: state {insns} instructions later");
    assert_eq!(m.instret(), fresh.instret());
}

/// Core 0 counts in x0 and writes each count to RAM and to the UART.
fn counting() -> Machine {
    let mut m = Machine::new(256 << 20, 2).unwrap();
    #[rustfmt::skip]
    let code: [u32; 4] = [
        0x9100_0400, // add x0, x0, #1
        0xb900_0040, // str w0, [x2]
        0xb900_0020, // str w0, [x1]
        0x17ff_fffd, // b .-12
    ];
    for (k, w) in code.iter().enumerate() { m.soc.ram[0x8_0000 + 4 * k..][..4].copy_from_slice(&w.to_le_bytes()); }
    let c = m.cpu_mut();
    (c.el, c.pc, c.x[1], c.x[2]) = (1, 0x8_0000, bcm2712::UART10, 0x10_0000);
    m
}

#[test]
fn a_snapshot_goes_on_as_the_machine() {
    let mut m = counting();
    run(&mut m, 10_001);
    check(&mut m, Machine::new(256 << 20, 2).unwrap(), 20_000, "counting");
    assert!(m.serial_output().len() > 7_000);
}

#[test]
fn a_snapshot_needs_the_same_cores_and_board() {
    let file = counting().save().unwrap();
    let err = Machine::new(256 << 20, 4).unwrap().restore(&file).unwrap_err();
    assert!(err.contains("--smp 2"), "{err}");
    let other = emu_core::snap::pack("pi4b", 1, &counting().state());
    assert!(Machine::new(256 << 20, 2).unwrap().restore(&other).is_err());
}

/// Linux, saved at points all through its boot (the RP1's drivers probe, USB devices and the
/// USB stick enumerate)
/// and at the shell, interpreted (compiled code
/// is not in a snapshot, and the JIT's blocks end interrupt checks elsewhere). Needs the guest of
/// `scripts/pi5-fixture.sh` (`CACHE`, default `cache/`); skipped without it.
#[test]
fn linux_boot() {
    let dir = std::env::var("CACHE").unwrap_or(concat!(env!("CARGO_MANIFEST_DIR"), "/../cache").into()) + "/pi5";
    let (Ok(kernel), Ok(initrd)) = (std::fs::read(format!("{dir}/Image")), std::fs::read(format!("{dir}/initramfs.cpio.gz"))) else {
        eprintln!("no guest in {dir}: skipped");
        return;
    };
    // with the Ethernet port on the (local) virtual network, as `--net local`, and a USB stick
    // (`--usb-drive`: usb-storage reads its partition table as it enumerates)
    let make = || {
        let mut m = Machine::new(512 << 20, 4).unwrap();
        m.connect_network(false, false);
        m.attach_usb_drive(Box::new(emu_core::disk::MemDisk::new(2048)));
        m
    };
    let mut m = make();
    bcm2712::boot::boot_linux(&mut m, &kernel, Some(&initrd), bcm2712::boot::DEFAULT_CMDLINE).unwrap();
    // every 100 M instructions, through the boot (about 1.6 G) and some time at the shell
    for point in 0..18u64 {
        run(&mut m, 100_000_000 + 1237 * point);
        check(&mut m, make(), 5_000_000, &format!("point {point}"));
    }
    let console = String::from_utf8_lossy(m.serial_output()).into_owned();
    assert!(console.contains("pi5#"), "{}", &console[console.len().saturating_sub(300)..]);
}
