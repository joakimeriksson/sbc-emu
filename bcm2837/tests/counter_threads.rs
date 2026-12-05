//! The switch from one-thread turns to a thread per core (`--threads multi`, as when a debugger
//! detaches) must not take the counter back. In turns, a core that finished its turn is up to a
//! turn ahead of the machine's time and may have read the counter there; the threaded run used
//! to start its clock at the machine's time, so the cores' next reads came out behind it.
//!
//! In a file of its own: it sets `SBC_QUANTUM` (read once per process) to 2 ms, so a core is up
//! to 2 ms ahead and the threads surely read the counter before the wall clock covers that.
use bcm2837::{Machine, Model, Stop};

/// Each core: this core's slot at 0x20000 + 8 × (MPIDR & 1), the other's next to it; each pass
/// loads the other core's last counter read, reads CNTVCT_EL0, counts a read below that at
/// 0x20010, and stores its own read in its slot.
const COUNTER_LOOP: [u32; 15] = [
    0xd2a0_0042, // movz x2, #0x2, lsl #16
    0xd538_00a5, // mrs x5, mpidr_el1
    0x9240_00a5, // and x5, x5, #1
    0x8b05_0c46, // add x6, x2, x5, lsl #3: this core's slot
    0xd240_00a7, // eor x7, x5, #1
    0x8b07_0c47, // add x7, x2, x7, lsl #3: the other's
    0xf940_00e3, // loop: ldr x3, [x7]
    0xd53b_e041, // mrs x1, cntvct_el0
    0xeb03_003f, // cmp x1, x3
    0x5400_0082, // b.hs ok
    0xf940_0844, // ldr x4, [x2, #16]
    0x9100_0484, // add x4, x4, #1
    0xf900_0844, // str x4, [x2, #16]
    0xf900_00c1, // ok: str x1, [x6]
    0x17ff_fff8, // b loop
];

fn word(m: &Machine, a: usize) -> u64 { u64::from_le_bytes(m.soc.ram[a..a + 8].try_into().unwrap()) }

#[test]
fn going_onto_threads_does_not_take_the_counter_back() {
    std::env::set_var("SBC_QUANTUM", "2000000");
    let mut m = Machine::new(Model::B3Plus, 64 << 20, 2);
    m.load(0x10000, &COUNTER_LOOP.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>());
    m.boot_linux(0x10000, 0);
    m.cpu_on(0, 1, 0x10000, 0);
    // one thread: core 0 runs its 2 ms turn, core 1 half of its turn, and the run stops there
    assert!(matches!(m.run(3_000_000), Stop::Budget));
    assert!(m.cpus[0].now_ns() > m.now + 500_000, "core 0 is ahead of the machine's time ({} vs {})", m.cpus[0].now_ns(), m.now);
    assert_eq!(word(&m, 0x20010), 0, "reads behind another core's in turns");
    let before = word(&m, 0x20000).max(word(&m, 0x20008));
    // a thread per core
    m.multi = true;
    let insns = m.cpus.iter().map(|c| c.instret).collect::<Vec<_>>();
    m.run(1);
    assert!(m.cpus.iter().zip(&insns).all(|(c, &i)| c.instret > i), "both cores ran on their threads");
    assert!(word(&m, 0x20000).min(word(&m, 0x20008)) > before, "both cores read the counter on their threads");
    assert_eq!(word(&m, 0x20010), 0, "reads of the counter behind a read made before the switch");
}
