//! TTBR writes against the micro-TLBs, in the interpreter and the JIT (whose generated code
//! probes the same tables inline): Linux's software PAN (parking the reserved ASID 0 and empty
//! user tables on every kernel entry and user access, then the task's again) and context
//! switches between two address spaces that map one user page to different memory. Most of
//! those writes find nothing to drop and skip the micro-TLB scan; the ones that skip must not
//! leave a translation behind: an access while parked faults, and each space sees its own page.
mod common;
use arm_a64::{jit, Cpu};
use common::{assemble, LOAD};
use emu_core::{Core, FlatRam, Trap};

const RAM: usize = 16 << 20;
/// the user page (EL0 read/write, non-global) and where each space maps it
const USER: u64 = 0x1f_0000;
const P1: usize = 0x50_0000;
const P2: usize = 0x51_0000;
const V1: u64 = 0x1111;
const V2: u64 = 0x2222;
const ROUNDS: u64 = 300;

fn w64(ram: &mut FlatRam, pa: usize, v: u64) { ram.mem[pa..pa + 8].copy_from_slice(&v.to_le_bytes()); }
fn r64(ram: &FlatRam, pa: usize) -> u64 { u64::from_le_bytes(ram.mem[pa..pa + 8].try_into().unwrap()) }

/// L1 `base` -> L2 -> L3: VA 0..2M identity (global, EL1 only), except `USER` -> `user`
/// (non-global, EL0 read/write; not mapped at all for None).
fn tables(ram: &mut FlatRam, base: usize, user: Option<usize>) {
    let (l1, l2, l3) = (base, base + 0x1000, base + 0x2000);
    w64(ram, l1, l2 as u64 | 3);
    w64(ram, l2, l3 as u64 | 3);
    for i in 0..512u64 {
        let d = if i << 12 == USER { user.map_or(0, |pa| pa as u64 | 0xf43) } else { i << 12 | 0x703 };
        w64(ram, l3 + 8 * i as usize, d);
    }
}

/// Turn the MMU on (TTBR0 = space 1, TTBR1 = the same identity map, as the upper-half alias
/// 0xffffff80_0000_0000 + VA), jump to the alias, so code fetches cache upper-half pages only,
/// and set the vectors: a data abort counts in x19 and skips the instruction.
fn prologue(a1: bool) -> String {
    let tcr = 0x8019_0019u64 | if a1 { 1 << 22 } else { 0 };
    format!("
        ldr x0, =0xff
        msr mair_el1, x0
        ldr x0, =0x100000 | (1 << 48)
        msr ttbr0_el1, x0
        ldr x0, =0x100000 | (1 << 48)
        msr ttbr1_el1, x0
        ldr x0, ={tcr:#x}
        msr tcr_el1, x0
        isb
        mrs x0, sctlr_el1
        orr x0, x0, #1
        msr sctlr_el1, x0
        isb
        ldr x9, =0xffffff8000000000
        adr x0, vectors
        add x0, x0, x9
        msr vbar_el1, x0
        adr x0, high
        add x0, x0, x9
        br x0
        .ltorg
        .balign 0x800
    vectors:
        add x19, x19, #1
        mrs x0, elr_el1
        add x0, x0, #4
        msr elr_el1, x0
        eret
        .balign 0x200
        add x19, x19, #1
        mrs x0, elr_el1
        add x0, x0, #4
        msr elr_el1, x0
        eret
        .balign 0x800
    high:")
}

/// Switch to space `n` (1: T1 at 0x100000, 2: T2 at 0x110000) or park (0: no user page) as
/// Linux does: with TCR.A1 the ASID goes into TTBR1 first, then TTBR0 gets the tables.
fn switch(a1: bool, n: u64) -> String {
    let t = [0x120000u64, 0x100000, 0x110000][n as usize];
    if a1 {
        format!("
        mrs x0, ttbr1_el1
        and x0, x0, #0xffffffffffff
        {}
        msr ttbr1_el1, x0
        isb
        ldr x0, ={t:#x}
        msr ttbr0_el1, x0
        isb", if n == 0 { String::new() } else { format!("orr x0, x0, #({n} << 48)") })
    } else {
        format!("
        ldr x0, ={t:#x} | ({n} << 48)
        msr ttbr0_el1, x0
        isb")
    }
}

fn program(a1: bool) -> String {
    let s = |n| switch(a1, n);
    format!("{}
        mov x19, #0
        mov x20, #{ROUNDS}
        mov x21, #{USER:#x}
        mov x22, #0
        mov x3, #0
        mov x4, #0
    1:  {}
        ldr x1, [x21]
        ldtr x2, [x21]
        add x22, x22, x1
        add x22, x22, x2
        sttr x20, [x21, #8]
        {}
        ldr x3, [x21]
        ldtr x4, [x21]
        str x20, [x21, #16]
        sttr x20, [x21, #16]
        {}
        ldr x1, [x21, #8]
        add x22, x22, x1
        {}
        ldr x1, [x21]
        ldtr x2, [x21]
        add x22, x22, x1
        add x22, x22, x2
        sttr x20, [x21, #24]
        {}
        ldtr x4, [x21]
        ldr x3, [x21, #24]
        {}
        ldtr x2, [x21, #24]
        add x22, x22, x2
        subs x20, x20, #1
        b.ne 1b
        brk #0
        .ltorg", prologue(a1), s(1), s(0), s(1), s(2), s(0), s(2))
}

fn run(a1: bool, use_jit: bool) -> (Cpu, FlatRam) {
    let mut ram = FlatRam::new(0, RAM);
    ram.load(LOAD, &assemble(&program(a1))).unwrap();
    tables(&mut ram, 0x100000, Some(P1));
    tables(&mut ram, 0x110000, Some(P2));
    tables(&mut ram, 0x120000, None);
    w64(&mut ram, P1, V1);
    w64(&mut ram, P2, V2);
    let mut cpu = Cpu::new();
    cpu.brk_to_host = true;
    cpu.ram = ram.mem.as_mut_ptr();
    cpu.ram_len = RAM as u64;
    cpu.el = 1;
    cpu.pc = LOAD;
    cpu.sp = [0x7f_0000; 4];
    if use_jit {
        cpu.jit = jit::Jit::with(4 << 20, 1);
        if cpu.jit.is_none() { eprintln!("no JIT on this host"); }
        cpu.chain_until = arm_a64::UNBOUNDED;
    }
    for _ in 0..10_000_000 {
        match cpu.step(&mut ram) {
            // the data aborts while parked (counted by the vector)
            Ok(()) | Err(Trap::Exception(0x25, 1)) => {}
            Err(Trap::Brk(0)) => return (cpu, ram),
            Err(t) => panic!("{t:?} at pc {:#x}", cpu.pc),
        }
    }
    panic!("no brk, pc {:#x}", cpu.pc)
}

fn check(a1: bool, use_jit: bool) {
    let what = format!("TCR.A1 {a1}, JIT {use_jit}");
    let (cpu, ram) = run(a1, use_jit);
    // every access while parked faulted: two loads and two stores, then one load and one LDTR
    assert_eq!(cpu.x[19], 6 * ROUNDS, "{what}: faults while parked");
    assert_eq!((cpu.x[3], cpu.x[4]), (0, 0), "{what}: a load while parked read something");
    // each space read its own page, also through the EL0 entries kept across parking
    let sum: u64 = (1..=ROUNDS).map(|i| 2 * V1 + 2 * V2 + 2 * i).sum();
    assert_eq!(cpu.x[22], sum, "{what}: checksum");
    assert_eq!((r64(&ram, P1 + 8), r64(&ram, P1 + 16), r64(&ram, P1 + 24)), (1, 0, 0), "{what}: space 1's page");
    assert_eq!((r64(&ram, P2 + 8), r64(&ram, P2 + 16), r64(&ram, P2 + 24)), (0, 0, 1), "{what}: space 2's page");
    // the writes that only re-enable the space just parked have nothing to drop
    let (writes, scans) = cpu.utlb_ttbr_stats();
    if let Some(j) = cpu.jit.as_ref() {
        // the loop ran as compiled blocks (their loads and stores probe the micro-TLBs inline)
        assert!(j.compiled > 0 && j.exec_insns > 20 * ROUNDS, "{what}: {} blocks, {} instructions in blocks", j.compiled, j.exec_insns);
    }
    let per_round = if a1 { 12 } else { 6 };
    assert!(writes >= per_round * ROUNDS, "{what}: {writes} TTBR writes");
    assert!(writes - scans >= per_round / 3 * ROUNDS, "{what}: {scans} of {writes} TTBR writes scanned the micro-TLBs");
}

#[test]
fn asid_in_ttbr0_interpreter() { check(false, false); }

#[test]
fn asid_in_ttbr0_jit() { check(false, true); }

#[test]
fn asid_in_ttbr1_interpreter() { check(true, false); }

#[test]
fn asid_in_ttbr1_jit() { check(true, true); }
