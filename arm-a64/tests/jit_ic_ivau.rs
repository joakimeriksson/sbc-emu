//! `IC IVAU` from EL0 through mappings it cannot read: an execute-only alias of a code page
//! (Linux's PAGE_EXECONLY) and an address not mapped yet. The JIT must drop the code of that one
//! physical page (not everything), code rewritten through a writable alias must run afterwards,
//! and an unmapped address faults as on the hardware (Data Abort, ISS.CM = 1), so the kernel can
//! map it and run the instruction again. A tagged address (TCR_EL1.TBI0) names the same page;
//! SCTLR_EL1.UCI = 0 traps EL0's cache maintenance before anything else; EL0's undefined forms
//! (IC IALLU, AT) have no side effect; other cores learn of the page through `ic_bcast`.
//! A page no core holds code from any more is not broadcast again (`code_pages` lanes), and
//! the count of blocks compiled since the last flush, live or dropped, is what the browser's
//! function-table bound limits (`Jit::max_blocks`). DC CVAP/CVADP are UNDEFINED (no FEAT_DPB);
//! SCTLR_EL1.UCT = 0 traps EL0's CTR_EL0 reads; SCTLR_EL1.DZE = 0 traps EL0's DC ZVA (and sets
//! DCZID_EL0.DZP), also in a block compiled while DZE was set.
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
/// execute-only to PA 0x85000); VA 0x204000 = PA 0x85000 for EL1 only, never executable.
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
    w64(ram, 0x103020, 0x85000 | PAGE | PXN | UXN);
}

/// `ic ivau` on `ivau`, with UCI set.
fn program(ivau: u64) -> String { program_with(ivau, "ic ivau, x11", true) }

/// EL1: MMU on (TCR_EL1.TBI0 set, as Linux does; SCTLR_EL1.UCI as `uci` says), vectors, then EL0
/// at `user` (0x84000). The lower-EL synchronous vector records ESR/FAR in x25/x26 and counts in
/// x27; a Data Abort installs descriptor x23 at x24 and returns to retry, anything else returns
/// past the instruction. After rewriting `f` (and DC CVAU on it) the user program puts `ivau`
/// in x11 and runs `maint`.
fn program_with(ivau: u64, maint: &str, uci: bool) -> String {
    program_sctlr(ivau, maint, if uci { "orr x0, x0, #(1 << 26)" } else { "bic x0, x0, #(1 << 26)" })
}

/// `program_with`, with `sctlr` (instructions on x0 = SCTLR_EL1) in place of the UCI choice.
fn program_sctlr(ivau: u64, maint: &str, sctlr: &str) -> String {
    let uci = sctlr;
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

#[test]
fn ic_ivau_at_el0_through_an_el1_only_alias() {
    // EL0 cannot access VA 0x204000 at all; IC IVAU names its page anyway, without a fault
    // (the architecture leaves a Permission fault here IMPLEMENTATION DEFINED; a fault would
    // make Linux, which finds the page present, run the instruction again forever)
    check_rewritten(&program(0x204040), 0);
}

#[test]
fn dc_zva_at_el0_traps_without_dze() {
    // a word is stored in the block, DC ZVA, the word read back, then DCZID_EL0 read
    let maint = "add x12, x9, #64\n str x9, [x12]\n dc zva, x12\n ldr x14, [x12]\n mrs x13, dczid_el0";
    // DZE = 0 (its reset value): EC 0x18, ISS Op0 1, Op2 1, Op1 3, CRn 7, Rt 12, CRm 4, a
    // write; nothing zeroed; DCZID_EL0.DZP = 1
    let iss = (1 << 20) | (1 << 17) | (3 << 14) | (7 << 10) | (12 << 5) | (4 << 1);
    let prog = program_sctlr(0x200040, maint, "orr x0, x0, #(1 << 26)\n bic x0, x0, #(1 << 14)");
    for jit in [false, true] {
        let (c, _) = run(&prog, jit);
        assert_eq!((c.x[27], c.x[25]), (1, (0x18 << 26) | (1 << 25) | iss), "jit {jit}");
        assert_eq!((c.x[14], c.x[13]), (0x200000, 0x14), "jit {jit}: zeroed, or DZP 0");
    }
    // DZE = 1 (Linux): the block is zeroed, DZP = 0
    let prog = program_sctlr(0x200040, maint, "orr x0, x0, #(1 << 26)\n orr x0, x0, #(1 << 14)");
    for jit in [false, true] {
        let (c, _) = run(&prog, jit);
        assert_eq!((c.x[27], c.x[14], c.x[13]), (0, 0, 4), "jit {jit}");
    }
    // DCZID_EL0 at EL1 reads DZP 0 whatever DZE says
    let r = common::run_at("mrs x1, sctlr_el1\n bic x1, x1, #(1 << 14)\n msr sctlr_el1, x1\n mrs x2, dczid_el0\n brk #0", 1);
    assert_eq!(r.x(2), 4);
}

/// A DC ZVA compiled at EL0 while DZE = 1 (zeroing natively) and run again after EL1 cleared
/// DZE traps: DZE is part of the block key, so the old block is not used.
#[test]
fn dc_zva_compiled_with_dze_traps_once_dze_is_cleared() {
    let prog = "
        mrs x0, sctlr_el1
        orr x0, x0, #(1 << 14)
        msr sctlr_el1, x0
        isb
        adr x0, vectors
        msr vbar_el1, x0
        mov x0, #0
        msr spsr_el1, x0
        adr x0, user
        msr elr_el1, x0
        eret
        .org 0x800
    vectors:
        brk #9
        .org 0xc00
        mrs x25, esr_el1
        lsr x0, x25, #26
        cmp x0, #0x15
        b.ne 1f
        // SVC: clear DZE and return
        mrs x1, sctlr_el1
        bic x1, x1, #(1 << 14)
        msr sctlr_el1, x1
        isb
        eret
    1:  add x27, x27, #1
        mrs x0, elr_el1
        add x0, x0, #4
        msr elr_el1, x0
        eret
        .org 0x1000
    user:
        mov x9, #0x1234
        mov x12, #0x300000
        mov x20, #20
    1:  bl z
        subs x20, x20, #1
        b.ne 1b
        mov x15, x14
        svc #0
        bl z
        mrs x13, dczid_el0
        brk #0
        .org 0x2000
    z:  str x9, [x12]
        dc zva, x12
        ldr x14, [x12]
        ret";
    for jit in [false, true] {
        let (c, _) = run(prog, jit);
        // zeroed while DZE = 1; afterwards a trap, the word kept, DZP 1
        assert_eq!(c.x[15], 0, "jit {jit}");
        assert_eq!((c.x[27], c.x[25] >> 26, c.x[14], c.x[13]), (1, 0x18, 0x1234, 0x14), "jit {jit}");
        if jit && c.jit.is_some() {
            assert!(c.jit.as_ref().unwrap().has_block(LOAD + 0x2000), "z ran compiled");
        }
    }
}

#[test]
fn dc_cvap_and_cvadp_are_undefined() {
    // no FEAT_DPB/DPB2 (ID_AA64ISAR1_EL1.DPB = 0): UNDEFINED at EL0, before the UCI trap and
    // also with UCI set (EC 0, IL; without UCI the DC CVAU before them traps too)
    let maint = "sys #3, c7, c12, #1, x11\n sys #3, c7, c13, #1, x11";
    for uci in [false, true] {
        let prog = program_with(0x200040, maint, uci);
        for jit in [false, true] {
            let (c, _) = run(&prog, jit);
            assert_eq!((c.x[27], c.x[25]), (2 + !uci as u64, 1 << 25), "uci {uci} jit {jit}");
        }
    }
    // and at EL1
    let r = common::run_at("
        ldr x0, =0x90000
        msr vbar_el1, x0
        mov x11, #0x1000
        sys #3, c7, c12, #1, x11
        sys #3, c7, c13, #1, x11
        brk #0
        .ltorg
        .org 0x10000 + 0x200
        mrs x1, esr_el1
        add x2, x2, #1
        mrs x0, elr_el1
        add x0, x0, #4
        msr elr_el1, x0
        eret", 1);
    assert_eq!(r.trap, Trap::Brk(0));
    assert_eq!((r.x(1), r.x(2)), (1 << 25, 2));
}

#[test]
fn ctr_el0_at_el0_traps_without_uct() {
    let maint = "mrs x12, ctr_el0";
    // UCT = 0: EC 0x18, ISS Op0 3, Op2 1, Op1 3, CRn 0, Rt 12, CRm 0, a read
    let iss = (3 << 20) | (1 << 17) | (3 << 14) | (12 << 5) | 1;
    let prog = program_sctlr(0x200040, maint, "orr x0, x0, #(1 << 26)\n bic x0, x0, #(1 << 15)");
    for jit in [false, true] {
        let (c, _) = run(&prog, jit);
        assert_eq!((c.x[27], c.x[25], c.x[12]), (1, (0x18 << 26) | (1 << 25) | iss, 0), "jit {jit}");
    }
    let prog = program_sctlr(0x200040, maint, "orr x0, x0, #(1 << 26)\n orr x0, x0, #(1 << 15)");
    for jit in [false, true] {
        let (c, _) = run(&prog, jit);
        assert_eq!((c.x[27], c.x[12]), (0, 0x8444_c004), "jit {jit}");
    }
}

/// A core of a two-core machine in the tests below: EL1, MMU off, its own JIT (as when the
/// cores run on their own threads), the machine's shared `code_pages`.
fn core(ram: &mut FlatRam, map: &std::sync::Arc<[std::sync::atomic::AtomicU64]>, pc: u64) -> Cpu {
    let mut cpu = Cpu::new();
    cpu.brk_to_host = true;
    cpu.ram = ram.mem.as_mut_ptr();
    cpu.ram_len = RAM as u64;
    cpu.el = 1;
    cpu.pc = pc;
    cpu.sp = [0x7f_0000; 4];
    cpu.code_pages = Some(map.clone());
    cpu.jit = jit::Jit::with(4 << 20, 1);
    cpu.chain_until = arm_a64::UNBOUNDED;
    cpu
}

/// Run `cpu` to its next `brk`, and past it; returns the immediate.
fn to_brk(cpu: &mut Cpu, ram: &mut FlatRam) -> u16 {
    for _ in 0..1_000_000 {
        match cpu.step(ram) {
            Ok(()) => {}
            Err(Trap::Brk(n)) => { cpu.pc += 4; return n; }
            Err(t) => panic!("{t:?} at pc {:#x}", cpu.pc),
        }
    }
    panic!("no brk, pc {:#x}", cpu.pc)
}

#[test]
fn ic_ivau_broadcasts_a_page_only_while_some_core_holds_code_from_it() {
    // core 0 runs f (page 0x85) and invalidates the page line by line, then twice more; core 1
    // ran f before. Each core clears its own lane of the page when it drops its code there.
    let prog = "
        mov x20, #4
    1:  bl f
        subs x20, x20, #1
        b.ne 1b
        ldr x11, =0x85000
        mov x12, #64
    2:  ic ivau, x11
        add x11, x11, #64
        subs x12, x12, #1
        b.ne 2b
        dsb ish
        isb
        brk #1
        ldr x11, =0x85000
        ic ivau, x11
        dsb ish
        isb
        brk #2
        ic ivau, x11
        dsb ish
        isb
        brk #3
        brk #0
        .ltorg
        .org 0x3000
        bl f
        brk #0
        .org 0x5000
    f:  add x5, x5, #1
        ret";
    let mut ram = FlatRam::new(0, RAM);
    ram.load(LOAD, &assemble(prog)).unwrap();
    let map = Cpu::code_page_map(RAM as u64);
    let mut c1 = core(&mut ram, &map, LOAD + 0x3000);
    if c1.jit.is_none() { return; } // hosts without a JIT: nothing is compiled
    assert_eq!(to_brk(&mut c1, &mut ram), 0);
    let mut c0 = core(&mut ram, &map, LOAD);
    let stats = |c: &Cpu| { let j = c.jit.as_ref().unwrap(); (j.ivau_bcasts, j.ivau_skips) };
    // the first of the 64 drops core 0's code and goes to core 1, whose lane is still set; so
    // do the other 63 (core 1 has not applied the broadcast yet)
    assert_eq!(to_brk(&mut c0, &mut ram), 1);
    assert_eq!(c0.ic_bcast, Some(F_PAGE));
    assert_eq!(stats(&c0), (64, 0));
    assert_eq!(c0.x[5], 4);
    assert!(!c0.jit.as_ref().unwrap().has_block(LOAD + 0x5000), "f dropped");
    // core 1 applies it (as the boards do): its code goes, and its lane
    c1.jit_invalidate(c0.ic_bcast.take().unwrap());
    assert!(!c1.jit.as_ref().unwrap().has_block(LOAD + 0x5000));
    // no core holds code from the page now: nothing to drop, nothing for the others
    assert_eq!(to_brk(&mut c0, &mut ram), 2);
    assert_eq!((c0.ic_bcast, stats(&c0)), (None, (64, 1)));
    // core 1 compiles f again: the page counts again
    c1.pc = LOAD + 0x3000;
    assert_eq!(to_brk(&mut c1, &mut ram), 0);
    assert_eq!(to_brk(&mut c0, &mut ram), 3);
    assert_eq!((c0.ic_bcast, stats(&c0)), (Some(F_PAGE), (65, 1)));
}

#[test]
fn blocks_dropped_by_ic_ivau_count_toward_the_flush_bound() {
    // a guest that rewrites f and invalidates it 200 times compiles f 200 times while one
    // block of it lives at a time; with a bound of 16 blocks (the browser's is 32,768 table
    // slots) the JIT flushes every 16 compiles, so the slots in use stay bounded
    let prog = "
        mov x9, #0
        mov x5, #0
        ldr x11, =0x85000
        mov x12, #200
    1:  mov w10, #0xd2800000
        orr w10, w10, w9, lsl #5
        str w10, [x11]
        dc cvau, x11
        dsb ish
        ic ivau, x11
        dsb ish
        isb
        blr x11
        add x5, x5, x0
        add x9, x9, #1
        cmp x9, x12
        b.ne 1b
        brk #0
        .ltorg
        .org 0x5000
        mov x0, #0
        ret";
    let mut ram = FlatRam::new(0, RAM);
    ram.load(LOAD, &assemble(prog)).unwrap();
    let map = Cpu::code_page_map(RAM as u64);
    let mut c = core(&mut ram, &map, LOAD);
    let Some(j) = c.jit.as_mut() else { return };
    j.max_blocks = 16;
    assert_eq!(to_brk(&mut c, &mut ram), 0);
    assert_eq!(c.x[5], (0..200).sum::<u64>(), "the new f ran every time");
    let j = c.jit.as_ref().unwrap();
    assert!(j.compiled >= 200, "{} compiles", j.compiled);
    // a flush before the 17th, 33rd, ... compile
    assert_eq!(j.full_flushes, (j.compiled - 1) / 16, "{} flushes for {} compiles", j.full_flushes, j.compiled);
}

/// The program of the lane tests below: `bl f` (page 0x85) at LOAD + 0x3000, and an IC IVAU of
/// f's page at LOAD + 0x3800.
const LANE_PROG: &str = "
        .org 0x3000
        bl f
        brk #0
        .org 0x3800
        ldr x11, =0x85000
        ic ivau, x11
        dsb ish
        isb
        brk #0
        .ltorg
        .org 0x5000
    f:  add x5, x5, #1
        ret";

/// Core `c` runs the code at LOAD + `at` to its `brk`; returns whether it passed an IC IVAU on.
fn run_at_brk(c: &mut Cpu, ram: &mut FlatRam, at: u64) -> bool {
    c.pc = LOAD + at;
    c.ic_bcast = None;
    assert_eq!(to_brk(c, ram), 0);
    c.ic_bcast.take().is_some()
}

#[test]
fn psci_cpu_on_keeps_the_lane_with_the_jit() {
    // a core rebuilt by CPU_ON (as the boards' reset_core) keeps its JIT and so its lane: when
    // it drops f's page, the page counts as free again (a new lane would leave the old one set)
    let mut ram = FlatRam::new(0, RAM);
    ram.load(LOAD, &assemble(&format!("nop\n{LANE_PROG}"))).unwrap();
    let map = Cpu::code_page_map(RAM as u64);
    let mut c1 = core(&mut ram, &map, LOAD);
    if c1.jit.is_none() { return; }
    let mut c0 = core(&mut ram, &map, LOAD);
    assert!(!run_at_brk(&mut c1, &mut ram, 0x3000));
    let mut fresh = Cpu::new();
    fresh.take_code_pages_from(&c1);
    c1.hand_jit_to(&mut fresh);
    let mut c1 = fresh;
    assert!(c1.jit.as_ref().unwrap().has_block(LOAD + 0x5000));
    assert!(run_at_brk(&mut c0, &mut ram, 0x3800), "core 1 holds f");
    c1.jit_invalidate(F_PAGE);
    assert!(!run_at_brk(&mut c0, &mut ram, 0x3800), "nobody holds f");
}

#[test]
fn going_onto_threads_the_jit_keeper_drops_the_shared_code() {
    // single-threaded, one JIT passes between the cores: core 1 compiles f into it under its
    // lane (without the host barriers a thread per core needs), then core 0 keeps it as the
    // cores go onto their own threads. That code is dropped, and what core 0 compiles from then
    // on is under its own lane: core 1 dropping its lane (a broadcast it applies) must not make
    // the page look free while core 0 runs f.
    let mut ram = FlatRam::new(0, RAM);
    ram.load(LOAD, &assemble(&format!("nop\n{LANE_PROG}"))).unwrap();
    let map = Cpu::code_page_map(RAM as u64);
    let mut c1 = core(&mut ram, &map, LOAD);
    if c1.jit.is_none() { return; }
    let mut c0 = core(&mut ram, &map, LOAD);
    c0.jit = None;
    let mut c2 = core(&mut ram, &map, LOAD);
    assert!(!run_at_brk(&mut c1, &mut ram, 0x3000));
    c1.hand_jit_to(&mut c0);
    assert!(c0.jit.as_ref().unwrap().has_block(LOAD + 0x5000));
    for c in [&mut c0, &mut c1, &mut c2] {
        c.enter_threaded();
        if c.jit.is_none() { c.enable_jit(); }
    }
    assert!(!c0.jit.as_ref().unwrap().has_block(LOAD + 0x5000), "the code compiled on one thread is gone");
    assert!(!run_at_brk(&mut c0, &mut ram, 0x3000));
    assert!(c0.jit.as_ref().unwrap().has_block(LOAD + 0x5000), "core 0 compiled f again");
    c1.jit_invalidate(F_PAGE);
    assert!(run_at_brk(&mut c2, &mut ram, 0x3800), "core 0 holds f");
    c0.jit_invalidate(F_PAGE);
    assert!(!run_at_brk(&mut c2, &mut ram, 0x3800), "nobody holds f");
}
