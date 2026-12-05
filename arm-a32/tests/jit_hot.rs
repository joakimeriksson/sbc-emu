//! The JIT's hot counters (`count_hot` in jit.rs, a copy of arm-a64's): blocks that share a
//! counter set and run in turn all get compiled; code that runs once does not; an entry of a
//! block that stopped running does not hold its set for good; a periodic stream of one-off
//! code does not keep a block out. (The counters used to be direct-mapped and reset on every
//! collision, so two blocks sharing a slot reset each other forever and stayed in the
//! interpreter.) The blocks are ARM code in SVC mode with the MMU off; they end in
//! `ldr pc, [pc, #-4]` with the target word after it, so no region reaches a neighbour.
use arm_a32::{CodeWatch, Cpu};
use emu_core::{Core, FlatRam, Trap};

const RAM: usize = 32 << 20;
const LOAD: u32 = 0x8000;
const ADD_R0_1: u32 = 0xe280_0001; // add r0, r0, #1
const ADD_R4_1: u32 = 0xe284_4001; // add r4, r4, #1
const ADD_R5_1: u32 = 0xe285_5001; // add r5, r5, #1
const SUBS_R1_1: u32 = 0xe251_1001; // subs r1, r1, #1
const SUBS_R2_1: u32 = 0xe252_2001; // subs r2, r2, #1
const BX_R3: u32 = 0xe12f_ff13;
const BX_R7: u32 = 0xe12f_ff17;
const LDR_PC: u32 = 0xe51f_f004; // ldr pc, [pc, #-4]: to the word after it
const BKPT: u32 = 0xe120_0070;

fn put(ram: &mut FlatRam, pc: u32, w: u32) {
    ram.mem[pc as usize..pc as usize + 4].copy_from_slice(&w.to_le_bytes());
}
/// `ldr pc, [pc, #-4]; .word to` at `at` (8 bytes): a jump anywhere that ends the region.
fn jmp(ram: &mut FlatRam, at: u32, to: u32) {
    put(ram, at, LDR_PC);
    put(ram, at + 4, to);
}
fn b_cond(cond: u32, from: u32, to: u32) -> u32 {
    let d = to.wrapping_sub(from).wrapping_sub(8) as i32;
    assert!(d.abs() < 1 << 25, "branch out of range");
    cond << 28 | 0x0a00_0000 | ((d >> 2) as u32 & 0xff_ffff)
}
fn movw(rd: u32, imm: u32) -> u32 {
    0xe300_0000 | (imm >> 12 & 15) << 16 | rd << 12 | imm & 0xfff
}
fn movt(rd: u32, imm: u32) -> u32 {
    0xe340_0000 | (imm >> 28 & 15) << 16 | rd << 12 | imm >> 16 & 0xfff
}

/// A core with the JIT at threshold `hot` (and `sets` hot-counter sets if given).
fn core(ram: &mut FlatRam, hot: u32, sets: Option<usize>) -> Option<Cpu> {
    let mut cpu = Cpu::new();
    cpu.cpsr = 0x1d3;
    cpu.r[15] = LOAD;
    // SAFETY: the callers keep `ram` alive while the core runs
    unsafe { cpu.set_ram(ram.mem.as_mut_ptr(), 0, ram.mem.len() as u32) };
    if !cpu.enable_jit(CodeWatch::new(0, ram.mem.len() as u32)) {
        return None;
    }
    cpu.jit_set_hot(hot);
    if let Some(n) = sets {
        cpu.jit_set_hot_sets(n);
    }
    cpu.chain_until = u64::MAX;
    Some(cpu)
}

/// Run the program in `ram` from LOAD to `bkpt`.
fn run(mut ram: FlatRam, hot: u32, sets: Option<usize>) -> Cpu {
    let mut cpu = core(&mut ram, hot, sets).unwrap();
    loop {
        match cpu.step(&mut ram) {
            Ok(()) => {}
            Err(Trap::Brk(_)) => return cpu,
            Err(t) => panic!("{t:?} at pc {:#x}", cpu.r[15]),
        }
    }
}

/// The share of guest instructions that ran in compiled code, in percent.
fn compiled_share(cpu: &Cpu) -> u64 {
    let (all, compiled) = cpu.jit_insns().unwrap();
    assert_eq!(all, cpu.instret);
    compiled * 100 / all
}
fn available() -> bool {
    core(&mut FlatRam::new(0, 1 << 16), 1, None).is_some()
}

/// A loop of `iters` iterations through blocks at `pcs` in turn (`add r0; jump next`, the last
/// one `add r0; subs r1; beq out; jump first`). With `dead`, a block at `dead.0` runs `dead.1`
/// times first (a loop of its own) and never again.
fn ring(pcs: &[u32], iters: u16, dead: Option<(u32, u16)>) -> FlatRam {
    let mut ram = FlatRam::new(0, RAM);
    put(&mut ram, LOAD, movw(1, iters as u32));
    match dead {
        Some((d, n)) => {
            put(&mut ram, LOAD + 4, movw(2, n as u32));
            jmp(&mut ram, LOAD + 8, d);
            put(&mut ram, d, ADD_R5_1);
            put(&mut ram, d + 4, SUBS_R2_1);
            put(&mut ram, d + 8, b_cond(1, d + 8, d)); // bne d
            jmp(&mut ram, d + 12, pcs[0]);
        }
        None => jmp(&mut ram, LOAD + 4, pcs[0]),
    }
    for (i, &pc) in pcs.iter().enumerate() {
        put(&mut ram, pc, ADD_R0_1);
        if let Some(&next) = pcs.get(i + 1) {
            jmp(&mut ram, pc + 4, next);
        } else {
            put(&mut ram, pc + 4, SUBS_R1_1);
            put(&mut ram, pc + 8, b_cond(0, pc + 8, pc + 20)); // beq out
            jmp(&mut ram, pc + 12, pcs[0]);
            put(&mut ram, pc + 20, BKPT);
        }
    }
    ram
}

fn check_ring(pcs: &[u32], iters: u16, hot: u32, sets: Option<usize>, dead: Option<(u32, u16)>, min_share: u64) -> Cpu {
    let cpu = run(ring(pcs, iters, dead), hot, sets);
    assert_eq!(cpu.r[0], pcs.len() as u32 * iters as u32);
    for &pc in pcs {
        assert!(cpu.jit_has_block(pc), "{} blocks, hot {hot}, sets {sets:?}: {pc:#x} not compiled", pcs.len());
    }
    let share = compiled_share(&cpu);
    assert!(share >= min_share, "{} blocks, hot {hot}, sets {sets:?}: only {share}% ran compiled", pcs.len());
    cpu
}

/// 0x100000 and 0x140004 shared a slot of the old table (index `(pc ^ pc >> 16) >> 2`, 16,384
/// slots), as two busybox functions 0x40004 apart did in arm-a64's table: run in turn, they
/// reset each other's count and were interpreted forever.
#[test]
fn blocks_that_shared_a_slot_of_the_old_table_get_compiled() {
    if !available() {
        return;
    }
    check_ring(&[0x10_0000, 0x14_0004], 2000, 8, None, None, 95);
}

/// A probe core for the hot-counter set of a pc (`sets` sets, or the full table).
fn probe(sets: Option<usize>) -> (Cpu, FlatRam) {
    let mut ram = FlatRam::new(0, 1 << 16);
    let cpu = core(&mut ram, 8, sets).unwrap();
    (cpu, ram)
}

/// `n` block addresses, each on a page of its own, that share one hot-counter set of the full
/// table.
fn colliding(n: usize) -> Vec<u32> {
    let (p, _ram) = probe(None);
    let mut by_set = std::collections::HashMap::<usize, Vec<u32>>::new();
    for pc in (0x10_0000..RAM as u32 - 32).step_by(32) {
        let v = by_set.entry(p.jit_hot_set_of(pc).unwrap()).or_default();
        if v.last().is_some_and(|&l| l >> 12 == pc >> 12) {
            continue;
        }
        v.push(pc);
        if v.len() == n {
            return v.clone();
        }
    }
    panic!("no set with {n} blocks");
}

/// Blocks that share a set of the full table (more of them than a set has entries) and run in
/// turn all get compiled; also in a table of one set, at the browser's threshold too, and 16
/// of them in one set (about the most an aging period of 16.5 newcomers on average allows).
#[test]
fn colliding_blocks_all_get_compiled() {
    if !available() {
        return;
    }
    for n in [2, 3, 5] {
        let pcs = colliding(n);
        let cpu = check_ring(&pcs, 2000, 8, None, None, 95);
        // the one-off entry block is not compiled
        assert!(!cpu.jit_has_block(LOAD));
    }
    let pcs: Vec<u32> = (0..16).map(|i| 0x10_0000 + i * 0x1000).collect();
    for (n, hot, share) in [(2, 8, 90), (3, 8, 90), (5, 8, 90), (3, 256, 90), (3, 1024, 90), (16, 8, 50)] {
        let cpu = check_ring(&pcs[..n], 20_000, hot, Some(1), None, share);
        assert!(!cpu.jit_has_block(LOAD));
    }
}

/// A block that ran `c` times (fewer than `hot`) and stopped holds the entry ahead in its set;
/// two blocks that then collide with it and run in turn still get compiled, within
/// `hot + 12 × c` runs (each of their runs is a newcomer to the set, and an aging step every 9
/// to 24 newcomers lowers the stale count by one). In the full table, at hot 8 and at the
/// browser's 256 (`WASM_HOT`).
#[test]
fn a_block_that_stopped_running_does_not_hold_its_set() {
    if !available() {
        return;
    }
    for (hot, c, within) in [(8u32, 2u16, 32u16), (8, 7, 92), (256, 100, 1_456), (256, 255, 3_316)] {
        let v = colliding(3);
        check_ring(&v[1..], within, hot, None, Some((v[0], c)), 0);
    }
}

/// A compiled block's entry is the first to be taken: two blocks that collide with a compiled
/// one and run in turn are compiled after `hot` runs each, as if the set were empty.
#[test]
fn a_compiled_blocks_entry_is_free_at_once() {
    if !available() {
        return;
    }
    for hot in [8u32, 256] {
        let v = colliding(3);
        // v[0] runs hot + 2 times: it is compiled at its hot-th run
        check_ring(&v[1..], hot as u16 + 2, hot, None, Some((v[0], hot as u16 + 2)), 0);
    }
}

/// A compiled block whose page is written (which drops its code) and that runs again is
/// compiled again at once: it does not have to earn `hot` runs a second time.
#[test]
fn an_invalidated_block_is_compiled_again_at_once() {
    if !available() {
        return;
    }
    // (in three different slots of the old direct-mapped table too, which recompiled such a
    // block at once as well: its slot still held a count of `hot`)
    let (a, t, v) = (0x10_0000u32, 0x11_0100u32, 0x12_0200u32);
    let mut ram = FlatRam::new(0, RAM);
    put(&mut ram, LOAD, movw(1, 20));
    put(&mut ram, LOAD + 4, movw(5, (a + 0x800) & 0xffff));
    put(&mut ram, LOAD + 8, movt(5, a + 0x800));
    put(&mut ram, LOAD + 12, movw(7, t & 0xffff));
    put(&mut ram, LOAD + 16, movt(7, t));
    jmp(&mut ram, LOAD + 20, a);
    // a: add r0; bx r7 (to t while r1 counts down, then to v)
    put(&mut ram, a, ADD_R0_1);
    put(&mut ram, a + 4, BX_R7);
    put(&mut ram, t, SUBS_R1_1);
    put(&mut ram, t + 4, b_cond(1, t + 4, t + 20)); // bne back to a
    put(&mut ram, t + 8, 0xe585_9000); // str r9, [r5]: a store to a's page drops its code
    put(&mut ram, t + 12, movw(7, v & 0xffff));
    put(&mut ram, t + 16, movt(7, v));
    jmp(&mut ram, t + 20, a);
    put(&mut ram, v, BKPT);
    let cpu = run(ram, 8, None);
    assert_eq!(cpu.r[0], 21);
    let (_, _, dropped) = cpu.jit_stats().unwrap();
    assert!(dropped >= 1, "the store did not drop the block");
    assert!(cpu.jit_has_block(a), "the invalidated block ran once more and was not compiled again");
}

/// `warm` blocks run in a loop of `iters` iterations; each iteration also runs `cold` blocks
/// that never run again (one-off code, as a new process's start-up). Returns the cpu.
fn warm_and_cold(warm: u32, cold: u32, iters: u16, hot: u32, sets: Option<usize>) -> Cpu {
    let mut ram = FlatRam::new(0, RAM);
    let (wbase, cbase) = (0x10_0000u32, 0x20_0000u32);
    // the cold blocks of one iteration and its tail, in whole pages (`add r3, r3, #region`)
    let region = (cold * 16 + 16).next_multiple_of(4096);
    assert!(region >> 12 < 256 && cbase + region * iters as u32 <= RAM as u32);
    put(&mut ram, LOAD, movw(1, iters as u32));
    put(&mut ram, LOAD + 4, movw(3, cbase & 0xffff));
    put(&mut ram, LOAD + 8, movt(3, cbase));
    jmp(&mut ram, LOAD + 12, wbase);
    for i in 0..warm {
        let pc = wbase + i * 16;
        put(&mut ram, pc, ADD_R0_1);
        if i + 1 < warm {
            jmp(&mut ram, pc + 4, pc + 16);
        } else {
            put(&mut ram, pc + 4, BX_R3);
        }
    }
    for it in 0..iters as u32 {
        let r = cbase + it * region;
        for c in 0..cold {
            put(&mut ram, r + c * 16, ADD_R4_1);
            jmp(&mut ram, r + c * 16 + 4, r + c * 16 + 16);
        }
        let t = r + cold * 16;
        put(&mut ram, t, 0xe283_3a00 | region >> 12); // add r3, r3, #region
        put(&mut ram, t + 4, SUBS_R1_1);
        if it + 1 < iters as u32 {
            jmp(&mut ram, t + 8, wbase);
        } else {
            put(&mut ram, t + 8, BKPT);
        }
    }
    let cpu = run(ram, hot, sets);
    assert_eq!((cpu.r[0], cpu.r[4]), (warm * iters as u32, cold * iters as u32));
    cpu
}

/// Code that runs once is not compiled, also when it floods the table (here 2,000 to 120,000
/// one-off blocks); the warm loop next to it is.
#[test]
fn one_off_code_is_not_compiled() {
    if !available() {
        return;
    }
    for (warm, cold, iters, hot, sets) in [(100u32, 300u32, 200u16, 8, None), (300, 1_200, 100, 8, Some(1024)), (2_000, 400, 300, 8, Some(1024)), (40, 400, 1_200, 256, Some(1024))] {
        let cpu = warm_and_cold(warm, cold, iters, hot, sets);
        let missing = (0..warm).filter(|i| !cpu.jit_has_block(0x10_0000 + i * 16)).count();
        assert_eq!(missing, 0, "warm {warm}, cold {cold}, hot {hot}: {missing} warm blocks not compiled");
        let (compiled, _, _) = cpu.jit_stats().unwrap();
        assert!(compiled <= warm as u64 + 2, "warm {warm}, cold {cold}, hot {hot}: {compiled} compiled");
    }
}

/// Block A runs `runs` times; each run comes with three one-off blocks (U: `r7 = V; jump A`,
/// V: `jump W`, W: `jump` the next U), and `phase` one-off blocks come first: all in A's
/// hot-counter set (`sets` None: the full table). Whether A was compiled.
fn a_with_periodic_one_offs(hot: u32, sets: Option<usize>, runs: usize, phase: usize) -> bool {
    let ram_len = if sets.is_none() { 160 << 20 } else { RAM };
    let a = 0x10_0000u32;
    let (p, _pram) = probe(sets);
    let s = p.jit_hot_set_of(a).unwrap();
    let need = phase + 3 * runs;
    let mut pos = Vec::with_capacity(need);
    let mut pc = 0x20_0000u32;
    while pos.len() < need {
        assert!(pc + 16 < ram_len as u32, "RAM too small for {need} blocks in one set");
        if p.jit_hot_set_of(pc).unwrap() == s {
            pos.push(pc);
            pc += 16;
        } else {
            pc += 4;
        }
    }
    let mut ram = FlatRam::new(0, ram_len);
    put(&mut ram, a, ADD_R4_1);
    put(&mut ram, a + 4, BX_R7);
    jmp(&mut ram, LOAD, pos[0]);
    for q in 0..phase {
        jmp(&mut ram, pos[q], pos[q + 1]);
    }
    for r in 0..runs {
        let (u, v, w) = (pos[phase + 3 * r], pos[phase + 3 * r + 1], pos[phase + 3 * r + 2]);
        put(&mut ram, u, movw(7, v & 0xffff));
        put(&mut ram, u + 4, movt(7, v));
        jmp(&mut ram, u + 8, a);
        jmp(&mut ram, v, w);
        if r + 1 < runs {
            jmp(&mut ram, w, pos[phase + 3 * r + 3]);
        } else {
            put(&mut ram, w, BKPT);
        }
    }
    let cpu = run(ram, hot, sets);
    assert_eq!(cpu.r[4], runs as u32);
    cpu.jit_has_block(a)
}

/// A block that runs every time, with the same number of one-off blocks in its set between its
/// runs (a periodic stream of newcomers), is compiled whatever the stream's phase. (With an
/// aging step every 16th newcomer exactly, it never got into the entry that stays in most
/// phases: the step always fell just before a one-off block.)
#[test]
fn a_periodic_stream_of_one_off_code_does_not_keep_a_block_out() {
    if !available() {
        return;
    }
    for (hot, sets, runs) in [(8u32, None, 250usize), (64, None, 300), (256, Some(1), 1_500)] {
        let stuck: Vec<usize> = (0..16).filter(|&phase| !a_with_periodic_one_offs(hot, sets, runs, phase)).collect();
        assert!(stuck.is_empty(), "hot {hot}, sets {sets:?}: A not compiled after {runs} runs in phases {stuck:?}");
    }
}

/// The JIT's instruction split (`jit_insns`) counts from when the JIT was turned on or a
/// snapshot was restored, although `instret` carries over core resets and comes back with
/// snapshots (the report used to call everything before that "interpreted").
#[test]
fn the_instruction_split_starts_with_the_jit_and_at_a_restore() {
    use emu_core::snap::{Snap, R, W};
    if !available() {
        return;
    }
    let pcs = [0x10_0000, 0x10_1000];
    let mut ram = ring(&pcs, 1000, None);
    // a core reset keeps instret, then turns the JIT on again
    let mut cpu = Cpu::new();
    cpu.instret = 1_000_000_000;
    cpu.cpsr = 0x1d3;
    cpu.r[15] = LOAD;
    // SAFETY: ram outlives the core's use of it in this test
    unsafe { cpu.set_ram(ram.mem.as_mut_ptr(), 0, RAM as u32) };
    assert!(cpu.enable_jit(CodeWatch::new(0, RAM as u32)));
    cpu.chain_until = u64::MAX;
    let to_bkpt = |cpu: &mut Cpu, ram: &mut FlatRam| loop {
        match cpu.step(ram) {
            Ok(()) => {}
            Err(Trap::Brk(_)) => break,
            Err(t) => panic!("{t:?} at pc {:#x}", cpu.r[15]),
        }
    };
    to_bkpt(&mut cpu, &mut ram);
    let (all, compiled) = cpu.jit_insns().unwrap();
    assert_eq!(all, cpu.instret - 1_000_000_000);
    assert!(compiled * 100 / all >= 90, "{compiled} of {all} compiled");
    // a snapshot restored: nothing has run since
    let mut w = W(Vec::new());
    cpu.save(&mut w);
    cpu.load(&mut R::new(&w.0)).unwrap();
    let at = cpu.instret;
    assert_eq!(cpu.jit_insns(), Some((0, 0)));
    cpu.r[15] = LOAD;
    cpu.r[0] = 0;
    to_bkpt(&mut cpu, &mut ram);
    let (all, compiled) = cpu.jit_insns().unwrap();
    assert_eq!(all, cpu.instret - at);
    assert!(compiled <= all && compiled * 100 / all >= 90, "{compiled} of {all} compiled");
}

/// A compiled block's entry outlives a newcomer while the other entry of its set is free: the
/// newcomer takes the free one, so the compiled block, dropped and run again, is compiled
/// again at once. (Both used to count as 0 with the tie to way 0, so the newcomer took the
/// compiled block's entry and the block had to earn `hot` runs again.)
#[test]
fn a_newcomer_takes_a_free_entry_before_a_compiled_blocks() {
    if !available() {
        return;
    }
    // one set: x (a loop of its own, then a jump to y) and y (add r4; bkpt) share it
    let (x, y) = (0x10_0000u32, 0x12_0000u32);
    let mut ram = FlatRam::new(0, RAM);
    put(&mut ram, x, ADD_R0_1);
    put(&mut ram, x + 4, SUBS_R1_1);
    put(&mut ram, x + 8, b_cond(1, x + 8, x)); // bne x
    jmp(&mut ram, x + 12, y);
    put(&mut ram, y, ADD_R4_1);
    put(&mut ram, y + 4, BKPT);
    let mut cpu = core(&mut ram, 8, Some(1)).unwrap();
    let go = |cpu: &mut Cpu, ram: &mut FlatRam, iters: u32| {
        cpu.r[15] = x;
        cpu.r[1] = iters;
        loop {
            match cpu.step(ram) {
                Ok(()) => {}
                Err(Trap::Brk(_)) => return,
                Err(t) => panic!("{t:?} at pc {:#x}", cpu.r[15]),
            }
        }
    };
    // x runs 10 times: compiled at its 8th run, into way 0 of the empty set; y is a newcomer
    go(&mut cpu, &mut ram, 10);
    assert!(cpu.jit_has_block(x) && !cpu.jit_has_block(y));
    cpu.code_changed(Some(x as u64 >> 12));
    // x runs once more: compiled at once if its entry is still there
    go(&mut cpu, &mut ram, 1);
    assert_eq!((cpu.r[0], cpu.r[4]), (11, 2));
    let (_, _, dropped) = cpu.jit_stats().unwrap();
    assert!(dropped >= 1, "the code change did not drop the block");
    assert!(cpu.jit_has_block(x), "the newcomer took the compiled block's entry while the other was free");
}
