//! `IC IVAU` from EL0 through mappings it cannot read: an execute-only alias of a code page
//! (Linux's PAGE_EXECONLY) and an address not mapped yet. The JIT must drop the code of that one
//! physical page (not everything), code rewritten through a writable alias must run afterwards,
//! and an unmapped address faults as on the hardware (Data Abort, ISS.CM = 1), so the kernel can
//! map it and run the instruction again. A tagged address (TCR_EL1.TBI0) names the same page;
//! SCTLR_EL1.UCI = 0 traps EL0's cache maintenance before anything else; EL0's undefined forms
//! (IC IALLU, AT) have no side effect; other cores learn of the page through `ic_bcast`.
mod common;
use arm_a64::{jit, Cpu};
use common::{assemble, LOAD};
use emu_core::{Core, FlatRam, Trap};

const RAM: usize = 16 << 20;
/// page descriptor bits: valid page, AttrIndx 0, inner shareable, AF
const PAGE: u64 = 0x703;
const AP_EL0_RW: u64 = 1 << 6;
const AP_RO: u64 = 3 << 6;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
/// the physical page of `f`, the code rewritten and invalidated
const F_PAGE: u64 = 0x85;

fn w64(ram: &mut FlatRam, pa: usize, v: u64) { ram.mem[pa..pa + 8].copy_from_slice(&v.to_le_bytes()); }

/// L1 0x100000 -> L2 0x101000. L2[0] -> L3 0x102000: VA 0..2M identity, EL1 only, except the
/// user pages 0x84000..0x87fff (read-only and executable at EL0). L2[1] -> L3 0x103000: VA
/// 0x200000 = PA 0x85000 writable at EL0, never executable; VA 0x201000 = PA 0x85000
/// execute-only at EL0 (no EL0 read); VA 0x202000 not mapped (the fault handler maps it as
/// execute-only to PA 0x85000).
fn tables(ram: &mut FlatRam) {
    w64(ram, 0x100000, 0x101000 | 3);
    w64(ram, 0x101000, 0x102000 | 3);
    w64(ram, 0x101008, 0x103000 | 3);
    for i in 0..512u64 {
        let user = (0x84..0x88).contains(&i);
        w64(ram, 0x102000 + 8 * i as usize, (i << 12) | PAGE | if user { AP_RO | PXN } else { 0 });
    }
    w64(ram, 0x103000, 0x85000 | PAGE | AP_EL0_RW | PXN | UXN);
    w64(ram, 0x103008, 0x85000 | PAGE | PXN);
}

/// `ic ivau` on `ivau`, with UCI set.
fn program(ivau: u64) -> String { program_with(ivau, "ic ivau, x11", true) }

/// EL1: MMU on (TCR_EL1.TBI0 set, as Linux does; SCTLR_EL1.UCI as `uci` says), vectors, then EL0
/// at `user` (0x84000). The lower-EL synchronous vector records ESR/FAR in x25/x26 and counts in
/// x27; a Data Abort installs descriptor x23 at x24 and returns to retry, anything else returns
/// past the instruction. After rewriting `f` (and DC CVAU on it) the user program puts `ivau`
/// in x11 and runs `maint`.
fn program_with(ivau: u64, maint: &str, uci: bool) -> String {
    let uci = if uci { "orr x0, x0, #(1 << 26)" } else { "bic x0, x0, #(1 << 26)" };
    format!("
        ldr x0, =0xff
        msr mair_el1, x0
        ldr x0, =0x100000
        msr ttbr0_el1, x0
        ldr x0, =0x2080190019
        msr tcr_el1, x0
        isb
        mrs x0, sctlr_el1
        orr x0, x0, #1
        {uci}
        msr sctlr_el1, x0
        isb
        adr x0, vectors
        msr vbar_el1, x0
        ldr x24, =0x103010
        ldr x23, ={desc:#x}
        mov x0, #0
        msr spsr_el1, x0
        ldr x0, =0x84000
        msr elr_el1, x0
        eret
        .ltorg
        .org 0x800
    vectors:
        brk #9
        .org 0xa00
        brk #9
        .org 0xc00
        mrs x25, esr_el1
        mrs x26, far_el1
        add x27, x27, #1
        lsr x0, x25, #26
        cmp x0, #0x24
        b.ne 1f
        str x23, [x24]
        dsb ish
        eret
    1:  mrs x0, elr_el1
        add x0, x0, #4
        msr elr_el1, x0
        eret
        .org 0x4000
    user:
        mov x20, #200
    1:  bl f
        bl g
        subs x20, x20, #1
        b.ne 1b
        brk #1
        ldr w10, newinsn
        mov x9, #0x200000
        str w10, [x9]
        dc cvau, x9
        dsb ish
        ldr x11, ={ivau:#x}
        {maint}
        dsb ish
        isb
        brk #2
        mov x20, #200
    2:  bl f
        bl g
        subs x20, x20, #1
        b.ne 2b
        brk #0
    newinsn:
        add x6, x6, #1
        .org 0x5000
    f:  add x5, x5, #1
        ret
        .org 0x6000
    g:  add x7, x7, #1
        ret", desc = 0x85000 | PAGE | PXN)
}

/// JIT counters at a checkpoint: (compiled, flushes, pages invalidated, blocks invalidated)
type Stats = (u64, u64, u64, u64);

/// Run to `brk #0`; `brk #1`/`brk #2` are checkpoints that record the JIT's counters.
fn run(prog: &str, jit: bool) -> (Cpu, Vec<Stats>) {
    let mut ram = FlatRam::new(0, RAM);
    ram.load(LOAD, &assemble(prog)).unwrap();
    tables(&mut ram);
    let mut cpu = Cpu::new();
    cpu.brk_to_host = true;
    cpu.ram = ram.mem.as_mut_ptr();
    cpu.ram_len = RAM as u64;
    cpu.el = 1;
    cpu.pc = LOAD;
    cpu.sp = [0x7f_0000; 4];
    if jit {
        cpu.jit = jit::Jit::with(4 << 20, 1);
        cpu.chain_until = arm_a64::UNBOUNDED;
    }
    let mut marks = Vec::new();
    for _ in 0..1_000_000 {
        match cpu.step(&mut ram) {
            Ok(()) => {}
            Err(Trap::Brk(0)) => return (cpu, marks),
            Err(Trap::Brk(1 | 2)) => {
                marks.push(cpu.jit.as_ref().map_or((0, 0, 0, 0), |j| (j.compiled, j.flushes, j.inval_pages, j.inval_blocks)));
                cpu.pc += 4;
            }
            Err(Trap::Exception(..)) => {}
            Err(t) => panic!("{t:?} at pc {:#x} el {}", cpu.pc, cpu.el),
        }
    }
    panic!("no brk, pc {:#x}, {} exceptions taken", cpu.pc, cpu.x[27])
}

/// The JIT dropped f's page alone: no flush, one page, its one block.
fn check_one_page(j: &Cpu, marks: &[Stats]) {
    assert!(j.jit.is_some());
    let [(compiled, flushes, pages, blocks), (_, flushes2, pages2, blocks2)] = marks else { panic!("{marks:?}") };
    assert!(*compiled >= 3, "user loop, f and g compiled: {marks:?}");
    assert_eq!(flushes2 - flushes, 0, "IC IVAU flushed everything: {marks:?}");
    assert_eq!((pages2 - pages, blocks2 - blocks), (1, 1), "one page with f's one block: {marks:?}");
    let end = j.jit.as_ref().unwrap();
    assert_eq!(end.flushes, *flushes2, "no flush later either");
}

/// The JIT dropped nothing between the checkpoints.
fn check_nothing_dropped(j: &Cpu, marks: &[Stats]) {
    let [(_, flushes, pages, _), (_, flushes2, pages2, _)] = marks else { panic!("{marks:?}") };
    assert_eq!((flushes2 - flushes, pages2 - pages), (0, 0), "nothing dropped: {marks:?}");
    assert_eq!(j.ic_bcast, None, "nothing for the other cores");
}

/// `prog` rewrites f and invalidates it with IC IVAU: the new f runs, and the JIT dropped f's
/// page alone and told the other cores (`ic_bcast`, which every board passes on) of that page.
fn check_rewritten(prog: &str, faults: u64) -> (Cpu, Cpu) {
    let (i, _) = run(prog, false);
    // f was rewritten from `add x5` to `add x6` between the loops
    assert_eq!((i.x[5], i.x[6], i.x[7], i.x[27]), (200, 200, 400, faults), "interpreter");
    assert_eq!(i.ic_bcast, Some(F_PAGE), "interpreter: the other cores drop f's page");
    let (j, marks) = run(prog, true);
    assert_eq!((j.x[5], j.x[6], j.x[7], j.x[27]), (200, 200, 400, faults), "jit");
    assert_eq!(j.ic_bcast, Some(F_PAGE), "jit: the other cores drop f's page");
    // hosts without the native JIT run the interpreter only
    if j.jit.is_some() { check_one_page(&j, &marks); }
    (i, j)
}

#[test]
fn ic_ivau_through_an_execute_only_alias() {
    check_rewritten(&program(0x201040), 0);
}

#[test]
fn ic_ivau_on_an_unmapped_address_faults_at_el0() {
    // Data Abort from a lower EL (0x24), IL, CM, WnR, level 3 translation fault
    let esr = (0x24 << 26) | (1 << 25) | (1 << 8) | (1 << 6) | 7;
    let (i, j) = check_rewritten(&program(0x202040), 1);
    // the retried instruction found the page the handler mapped
    for c in [&i, &j] { assert_eq!((c.x[25], c.x[26]), (esr, 0x202040)); }
}

#[test]
fn ic_ivau_through_a_tagged_address() {
    // TBI0: the top byte is not part of the address (the walk itself does not model TBI)
    check_rewritten(&program(0x5a00_0000_0020_1040), 0);
    // unmapped and tagged: one fault (FAR keeps the tag), then the retry finds the page
    let (i, j) = check_rewritten(&program(0x5a00_0000_0020_2040), 1);
    for c in [&i, &j] { assert_eq!(c.x[26], 0x5a00_0000_0020_2040); }
}

#[test]
fn ic_ivau_and_dc_cvau_trap_at_el0_without_uci() {
    // SCTLR_EL1.UCI = 0: DC CVAU and IC IVAU trap (EC 0x18) before IC IVAU's Data Abort (the
    // address is unmapped). ISS: Op0 1, Op2 1, Op1 3, CRn 7, Rt 11, CRm 5, a write.
    let iss = (1 << 20) | (1 << 17) | (3 << 14) | (7 << 10) | (11 << 5) | (5 << 1);
    let prog = program_with(0x202040, "ic ivau, x11", false);
    for jit in [false, true] {
        let (c, marks) = run(&prog, jit);
        assert_eq!((c.x[27], c.x[25]), (2, (0x18 << 26) | (1 << 25) | iss), "jit {jit}");
        if c.jit.is_some() { check_nothing_dropped(&c, &marks); }
    }
}

#[test]
fn ic_iallu_and_at_are_undefined_at_el0_without_side_effects() {
    let prog = program_with(0x201040, "ic iallu\n ic ialluis\n at s1e1r, x11", true);
    for jit in [false, true] {
        let (c, marks) = run(&prog, jit);
        // three UNDEFINED instructions (EC 0, IL)
        assert_eq!((c.x[27], c.x[25]), (3, 1 << 25), "jit {jit}");
        assert_eq!(c.sys.par_el1, 0, "AT wrote PAR_EL1");
        if c.jit.is_some() { check_nothing_dropped(&c, &marks); }
    }
}

#[test]
fn ic_ivau_on_an_unmapped_address_at_el1_drops_everything() {
    // EL1 does not fault (kept as before, rare): it drops all compiled code instead
    let prog = "
        mov x20, #100
    1:  add x5, x5, #1
        subs x20, x20, #1
        b.ne 1b
        brk #1
        ldr x0, =0xff
        msr mair_el1, x0
        ldr x0, =0x100000
        msr ttbr0_el1, x0
        ldr x0, =0x80190019
        msr tcr_el1, x0
        isb
        mrs x0, sctlr_el1
        orr x0, x0, #1
        msr sctlr_el1, x0
        isb
        ldr x11, =0x203000
        ic ivau, x11
        dsb ish
        isb
        brk #2
        brk #0";
    let (j, marks) = run(prog, true);
    assert_eq!(j.x[5], 100);
    assert_eq!(j.ic_bcast, Some(u64::MAX), "every core drops everything");
    if j.jit.is_some() {
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[1].1 - marks[0].1, 1, "one full flush: {marks:?}");
    }
}
