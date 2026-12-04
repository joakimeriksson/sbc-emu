//! The JIT's hot counters (`count_hot` in jit.rs): blocks that share a counter set and run in
//! turn all get compiled; a wide, evenly used working set gets compiled as with the old
//! direct-mapped table; code that runs once does not; an entry of a block that stopped running
//! does not hold its set for good. (The counters used to be direct-mapped and reset on every
//! collision, so two blocks sharing a slot reset each other forever and stayed in the
//! interpreter.)
use arm_a64::{jit, Cpu};
use emu_core::{Core, FlatRam, Trap};

const RAM: usize = 16 << 20;
const LOAD: u64 = 0x8_0000;
const ADD_X0_1: u32 = 0x9100_0400; // add x0, x0, #1
const ADD_X4_1: u32 = 0x9100_0484; // add x4, x4, #1
const ADD_X5_1: u32 = 0x9100_04a5; // add x5, x5, #1
const SUBS_X1_1: u32 = 0xf100_0421; // subs x1, x1, #1
const SUBS_X2_1: u32 = 0xf100_0442; // subs x2, x2, #1
const BR_X3: u32 = 0xd61f_0060; // br x3
const BRK0: u32 = 0xd420_0000;

fn put(ram: &mut FlatRam, pc: u64, w: u32) { ram.mem[pc as usize..pc as usize + 4].copy_from_slice(&w.to_le_bytes()); }
fn b(from: u64, to: u64) -> u32 { 0x1400_0000 | (((to.wrapping_sub(from) as i64 >> 2) as u32) & 0x3ff_ffff) }
fn b_ne(from: u64, to: u64) -> u32 {
    let d = to.wrapping_sub(from) as i64;
    assert!(d.abs() < 1 << 20, "b.ne out of range");
    0x5400_0001 | ((((d >> 2) as u32) & 0x7_ffff) << 5)
}
/// movz xd, #(imm << 16 * hw)
fn movz(rd: u32, imm: u16, hw: u32) -> u32 { 0xd280_0000 | hw << 21 | (imm as u32) << 5 | rd }

/// Run the program in `ram` from LOAD to `brk #0` with the JIT at threshold `hot` (and `sets`
/// hot-counter sets if given).
fn run(mut ram: FlatRam, hot: u32, sets: Option<usize>) -> Cpu {
    let mut cpu = Cpu::new();
    cpu.brk_to_host = true;
    cpu.ram = ram.mem.as_mut_ptr();
    cpu.ram_len = ram.mem.len() as u64;
    cpu.el = 1;
    cpu.pc = LOAD;
    cpu.jit = jit::Jit::with(64 << 20, hot);
    if let (Some(n), Some(j)) = (sets, cpu.jit.as_deref_mut()) { j.set_hot_sets(n); }
    cpu.chain_until = arm_a64::UNBOUNDED;
    loop {
        match cpu.step(&mut ram) {
            Ok(()) => {}
            Err(Trap::Brk(0)) => return cpu,
            Err(t) => panic!("{t:?} at pc {:#x}", cpu.pc),
        }
    }
}

fn jit_of(cpu: &Cpu) -> &jit::Jit { cpu.jit.as_deref().unwrap() }
/// The share of guest instructions that ran in compiled code, in percent.
fn compiled_share(cpu: &Cpu) -> u64 { jit_of(cpu).exec_insns * 100 / cpu.instret }
fn available() -> bool { jit::Jit::with(1 << 20, 1).is_some() }

/// A loop of `iters` iterations through blocks at `pcs` in turn (`add x0; b next`, the last one
/// `add x0; subs x1; b.eq out; b first`). With `dead` > 0, a block at `dead_pc` runs `dead` times
/// first (a loop of its own) and never again.
fn ring(pcs: &[u64], iters: u16, dead: Option<(u64, u16)>) -> FlatRam {
    let mut ram = FlatRam::new(0, RAM);
    put(&mut ram, LOAD, movz(1, iters, 0));
    match dead {
        Some((d, n)) => {
            put(&mut ram, LOAD + 4, movz(2, n, 0));
            put(&mut ram, LOAD + 8, b(LOAD + 8, d));
            put(&mut ram, d, ADD_X5_1);
            put(&mut ram, d + 4, SUBS_X2_1);
            put(&mut ram, d + 8, b_ne(d + 8, d));
            put(&mut ram, d + 12, b(d + 12, pcs[0]));
        }
        None => put(&mut ram, LOAD + 4, b(LOAD + 4, pcs[0])),
    }
    for (i, &pc) in pcs.iter().enumerate() {
        put(&mut ram, pc, ADD_X0_1);
        if let Some(&next) = pcs.get(i + 1) {
            put(&mut ram, pc + 4, b(pc + 4, next));
        } else {
            // subs x1; b.eq brk; b first (reaches the whole RAM, unlike b.ne)
            put(&mut ram, pc + 4, SUBS_X1_1);
            put(&mut ram, pc + 8, 0x5400_0040);
            put(&mut ram, pc + 12, b(pc + 12, pcs[0]));
            put(&mut ram, pc + 16, BRK0);
        }
    }
    ram
}

fn check_ring(pcs: &[u64], iters: u16, hot: u32, sets: Option<usize>, dead: Option<(u64, u16)>, min_share: u64) -> Cpu {
    let cpu = run(ring(pcs, iters, dead), hot, sets);
    assert_eq!(cpu.x[0], pcs.len() as u64 * iters as u64);
    let j = jit_of(&cpu);
    for &pc in pcs { assert!(j.has_block(pc), "{} blocks, hot {hot}, sets {sets:?}: {pc:#x} not compiled", pcs.len()); }
    let share = compiled_share(&cpu);
    assert!(share >= min_share, "{} blocks, hot {hot}, sets {sets:?}: only {share}% ran compiled", pcs.len());
    cpu
}

/// Two busybox functions 0x40004 apart shared a slot of the old table (index
/// `(pc ^ pc >> 16) >> 2`) and were interpreted forever in a shell loop.
#[test]
fn blocks_that_shared_a_slot_of_the_old_table_get_compiled() {
    if !available() { return; }
    check_ring(&[0x10_0000, 0x14_0004], 2000, 8, None, None, 95);
}

/// `n` block addresses (32 bytes apart at least) that share one hot-counter set of the full
/// table (contiguous code spreads evenly over the sets: they lie far apart).
fn colliding(n: usize) -> Vec<u64> {
    let j = jit::Jit::with(1 << 20, 8).unwrap();
    let mut by_set = std::collections::HashMap::<usize, Vec<u64>>::new();
    for pc in (0x10_0000..RAM as u64 - 32).step_by(32) {
        let v = by_set.entry(j.hot_set_of(pc)).or_default();
        v.push(pc);
        if v.len() == n { return v.clone(); }
    }
    panic!("no set with {n} blocks");
}

/// Blocks that share a set of the full table (more of them than a set has entries) and run in
/// turn all get compiled; also in a table of one set, at the browser's threshold too, and 16
/// of them in one set (about the most an aging period of 16.5 newcomers on average allows).
#[test]
fn colliding_blocks_all_get_compiled() {
    if !available() { return; }
    for n in [2, 3, 5] {
        let pcs = colliding(n);
        let cpu = check_ring(&pcs, 2000, 8, None, None, 95);
        // the one-off entry block is not compiled
        assert!(!jit_of(&cpu).has_block(LOAD));
    }
    let pcs: Vec<u64> = (0..16).map(|i| 0x10_0000 + i * 0x1000).collect();
    for (n, hot, share) in [(2, 8, 90), (3, 8, 90), (5, 8, 90), (3, 1024, 90), (16, 8, 50)] {
        let cpu = check_ring(&pcs[..n], 20_000, hot, Some(1), None, share);
        assert!(!jit_of(&cpu).has_block(LOAD));
    }
}

/// A block that ran `c` times (fewer than `hot`) and stopped holds the entry ahead in its set;
/// two blocks that then collide with it and run in turn still get compiled, within
/// `hot + 12 × c` runs (each of their runs is a newcomer to the set, and an aging step every 9
/// to 24 newcomers lowers the stale count by one). In the full table, at hot 8 and at the
/// browser's 1024.
#[test]
fn a_block_that_stopped_running_does_not_hold_its_set() {
    if !available() { return; }
    for (hot, c, within) in [(8u32, 2u16, 32u16), (8, 7, 92), (1024, 100, 2_224), (1024, 1023, 13_300)] {
        let v = colliding(3);
        check_ring(&v[1..], within, hot, None, Some((v[0], c)), 0);
    }
}

/// A compiled block's entry is the first to be taken: two blocks that collide with a compiled
/// one and run in turn are compiled after `hot` runs each, as if the set were empty.
#[test]
fn a_compiled_blocks_entry_is_free_at_once() {
    if !available() { return; }
    for hot in [8u32, 1024] {
        let v = colliding(3);
        // v[0] runs hot + 2 times: it is compiled at its hot-th run
        check_ring(&v[1..], hot as u16 + 2, hot, None, Some((v[0], hot as u16 + 2)), 0);
    }
}

/// A compiled block whose code is invalidated (`IC IVAU`) and runs again is compiled again at
/// once: it does not have to earn `hot` runs a second time.
#[test]
fn an_invalidated_block_is_compiled_again_at_once() {
    if !available() { return; }
    let (a, t, v) = (0x10_0000u64, 0x11_0000u64, 0x12_0000u64);
    let mut ram = FlatRam::new(0, RAM);
    put(&mut ram, LOAD, movz(1, 20, 0));
    put(&mut ram, LOAD + 4, movz(5, (a >> 16) as u16, 1));
    put(&mut ram, LOAD + 8, movz(7, (t >> 16) as u16, 1));
    put(&mut ram, LOAD + 12, b(LOAD + 12, a));
    // a: add x0; br x7 (to t while x1 counts down, then to v)
    put(&mut ram, a, ADD_X0_1);
    put(&mut ram, a + 4, 0xd61f_00e0);
    put(&mut ram, t, SUBS_X1_1);
    put(&mut ram, t + 4, b_ne(t + 4, a));
    put(&mut ram, t + 8, 0xd50b_7525); // ic ivau, x5
    put(&mut ram, t + 12, 0xd503_3b9f); // dsb ish
    put(&mut ram, t + 16, 0xd503_3fdf); // isb
    put(&mut ram, t + 20, movz(7, (v >> 16) as u16, 1));
    put(&mut ram, t + 24, b(t + 24, a));
    put(&mut ram, v, BRK0);
    let cpu = run(ram, 8, None);
    assert_eq!(cpu.x[0], 21);
    let j = jit_of(&cpu);
    assert!(j.inval_blocks >= 1, "the IC IVAU did not drop the block");
    assert!(j.has_block(a), "the invalidated block ran once more and was not compiled again");
}

/// A loop through `n` one-instruction blocks (`add x0; b next`, 16 bytes apart): a wide,
/// evenly used working set.
fn wide(n: u64, iters: u16) -> FlatRam {
    let pcs: Vec<u64> = (0..n).map(|i| 0x10_0000 + i * 16).collect();
    ring(&pcs, iters, None)
}

/// Working sets of 5,000 to 150,000 blocks, each run equally often (the old direct-mapped
/// table compiled them all up to 65,536: contiguous code does not collide in it, and the
/// blocks alone in their slot above that), and one at the browser's threshold with the table
/// scaled down (same blocks per set) to keep the test short.
#[test]
fn wide_working_sets_get_compiled() {
    if !available() { return; }
    for (n, iters, hot, sets) in [(5_000u64, 100u16, 8, None), (10_000, 100, 8, None), (20_000, 100, 8, None), (40_000, 100, 8, None), (150_000, 100, 8, None), (1_250, 3_000, 1024, Some(1024))] {
        let cpu = run(wide(n, iters), hot, sets);
        assert_eq!(cpu.x[0], n * iters as u64);
        let (c, share) = (jit_of(&cpu).compiled, compiled_share(&cpu));
        assert!(c >= n, "{n} blocks, hot {hot}: {c} compiled");
        assert!(share >= if hot == 8 { 75 } else { 60 }, "{n} blocks, hot {hot}: only {share}% ran compiled");
    }
}

/// `warm` blocks run in a loop of `iters` iterations; each iteration also runs `cold` blocks
/// that never run again (one-off code, as a new process's start-up). Returns the cpu.
fn warm_and_cold(warm: u64, cold: u64, iters: u16, hot: u32, sets: Option<usize>) -> Cpu {
    let mut ram = FlatRam::new(0, RAM);
    let (wbase, cbase) = (0x10_0000u64, 0x20_0000u64);
    // the cold blocks of one iteration and its tail, in whole pages (`add x3, x3, #n, lsl #12`)
    let region = (cold * 16 + 12).next_multiple_of(4096);
    assert!(cbase + region * iters as u64 <= RAM as u64);
    put(&mut ram, LOAD, movz(1, iters, 0));
    put(&mut ram, LOAD + 4, movz(3, (cbase >> 16) as u16, 1));
    put(&mut ram, LOAD + 8, b(LOAD + 8, wbase));
    for i in 0..warm {
        let pc = wbase + i * 16;
        put(&mut ram, pc, ADD_X0_1);
        put(&mut ram, pc + 4, if i + 1 < warm { b(pc + 4, pc + 16) } else { BR_X3 });
    }
    for it in 0..iters as u64 {
        let r = cbase + it * region;
        for c in 0..cold {
            put(&mut ram, r + c * 16, ADD_X4_1);
            put(&mut ram, r + c * 16 + 4, b(r + c * 16 + 4, r + c * 16 + 16));
        }
        let t = r + cold * 16;
        put(&mut ram, t, 0x9140_0063 | ((region >> 12) as u32) << 10); // add x3, x3, #region
        put(&mut ram, t + 4, SUBS_X1_1);
        put(&mut ram, t + 8, b(t + 8, if it + 1 < iters as u64 { wbase } else { t + 12 }));
        if it + 1 == iters as u64 { put(&mut ram, t + 12, BRK0); }
    }
    let cpu = run(ram, hot, sets);
    assert_eq!((cpu.x[0], cpu.x[4]), (warm * iters as u64, cold * iters as u64));
    cpu
}

/// Code that runs once is not compiled, also when it floods the table (here 2,000 to 120,000
/// one-off blocks); the warm loop next to it is.
#[test]
fn one_off_code_is_not_compiled() {
    if !available() { return; }
    for (warm, cold, iters, hot, sets) in [(100u64, 300u64, 200u16, 8, None), (300, 1_200, 100, 8, Some(1024)), (2_000, 400, 300, 8, Some(1024)), (40, 400, 1_200, 1024, Some(1024))] {
        let cpu = warm_and_cold(warm, cold, iters, hot, sets);
        let j = jit_of(&cpu);
        let missing = (0..warm).filter(|i| !j.has_block(0x10_0000 + i * 16)).count();
        assert_eq!(missing, 0, "warm {warm}, cold {cold}, hot {hot}: {missing} warm blocks not compiled");
        assert!(j.compiled <= warm + 2, "warm {warm}, cold {cold}, hot {hot}: {} compiled", j.compiled);
    }
}

/// movk xd, #(imm << 16 * hw)
fn movk(rd: u32, imm: u16, hw: u32) -> u32 { 0xf280_0000 | hw << 21 | (imm as u32) << 5 | rd }

/// Block A runs `runs` times; each run comes with three one-off blocks (U: `x7 = V; b A`,
/// V: `b W`, W: `b` the next U), and `phase` one-off blocks come first: all in A's hot-counter
/// set (`sets` None: the full table, with RAM enough for that many blocks in one set). Whether
/// A was compiled.
fn a_with_periodic_one_offs(hot: u32, sets: Option<usize>, runs: usize, phase: usize) -> bool {
    let ram_len = if sets.is_none() { 192 << 20 } else { RAM };
    let a = 0x10_0000u64;
    let mut probe = jit::Jit::with(1 << 20, hot).unwrap();
    if let Some(n) = sets { probe.set_hot_sets(n); }
    let s = probe.hot_set_of(a);
    let need = phase + 3 * runs;
    let mut pos = Vec::with_capacity(need);
    let mut pc = 0x20_0000u64;
    while pos.len() < need {
        assert!(pc + 16 < ram_len as u64, "RAM too small for {need} blocks in one set");
        if probe.hot_set_of(pc) == s { pos.push(pc); pc += 16; } else { pc += 4; }
    }
    let mut ram = FlatRam::new(0, ram_len);
    put(&mut ram, a, ADD_X4_1);
    put(&mut ram, a + 4, 0xd61f_00e0); // br x7
    put(&mut ram, LOAD, b(LOAD, pos[0]));
    for p in 0..phase { put(&mut ram, pos[p], b(pos[p], pos[p + 1])); }
    for r in 0..runs {
        let (u, v, w) = (pos[phase + 3 * r], pos[phase + 3 * r + 1], pos[phase + 3 * r + 2]);
        put(&mut ram, u, movz(7, v as u16, 0));
        put(&mut ram, u + 4, movk(7, (v >> 16) as u16, 1));
        put(&mut ram, u + 8, b(u + 8, a));
        put(&mut ram, v, b(v, w));
        put(&mut ram, w, if r + 1 < runs { b(w, pos[phase + 3 * r + 3]) } else { BRK0 });
    }
    let cpu = run(ram, hot, sets);
    assert_eq!(cpu.x[4], runs as u64);
    jit_of(&cpu).has_block(a)
}

/// A block that runs every time, with the same number of one-off blocks in its set between its
/// runs (a periodic stream of newcomers), is compiled whatever the stream's phase. (With an
/// aging step every 16th newcomer exactly, it never got into the entry that stays in 11 of 16
/// phases: the step always fell just before a one-off block.)
#[test]
fn a_periodic_stream_of_one_off_code_does_not_keep_a_block_out() {
    if !available() { return; }
    for (hot, sets, runs) in [(8u32, None, 250usize), (64, None, 300), (1024, Some(1), 4_000)] {
        let stuck: Vec<usize> = (0..16).filter(|&phase| !a_with_periodic_one_offs(hot, sets, runs, phase)).collect();
        assert!(stuck.is_empty(), "hot {hot}, sets {sets:?}: A not compiled after {runs} runs in phases {stuck:?}");
    }
}

/// A compiled block's entry outlives a newcomer while the other entry of its set is free: the
/// newcomer takes the free one, so the compiled block, invalidated and run again, is compiled
/// again at once. (Both used to count as 0 with the tie to way 0, so the newcomer took the
/// compiled block's entry and the block had to earn `hot` runs again.)
#[test]
fn a_newcomer_takes_a_free_entry_before_a_compiled_blocks() {
    if !available() { return; }
    // one set: x (a loop of its own) and y after it (add x4; brk), where x's block exits
    let (x, y) = (0x10_0000u64, 0x10_000cu64);
    let mut ram = FlatRam::new(0, RAM);
    put(&mut ram, x, ADD_X0_1);
    put(&mut ram, x + 4, SUBS_X1_1);
    put(&mut ram, x + 8, b_ne(x + 8, x));
    put(&mut ram, y, ADD_X4_1);
    put(&mut ram, y + 4, BRK0);
    let mut cpu = Cpu::new();
    cpu.brk_to_host = true;
    cpu.ram = ram.mem.as_mut_ptr();
    cpu.ram_len = ram.mem.len() as u64;
    cpu.el = 1;
    cpu.jit = jit::Jit::with(64 << 20, 8);
    cpu.jit.as_deref_mut().unwrap().set_hot_sets(1);
    cpu.chain_until = arm_a64::UNBOUNDED;
    let mut go = |cpu: &mut Cpu, ram: &mut FlatRam, iters: u64| {
        cpu.pc = x;
        cpu.x[1] = iters;
        loop {
            match cpu.step(ram) {
                Ok(()) => {}
                Err(Trap::Brk(0)) => return,
                Err(t) => panic!("{t:?} at pc {:#x}", cpu.pc),
            }
        }
    };
    // x runs 10 times: compiled at its 8th run, into way 0 of the empty set; y is a newcomer
    go(&mut cpu, &mut ram, 10);
    assert!(jit_of(&cpu).has_block(x) && !jit_of(&cpu).has_block(y));
    cpu.jit.as_deref_mut().unwrap().invalidate_page(x >> 12);
    assert!(!jit_of(&cpu).has_block(x));
    // x runs once more: compiled at once if its entry is still there
    go(&mut cpu, &mut ram, 1);
    assert_eq!((cpu.x[0], cpu.x[4]), (11, 2));
    assert!(jit_of(&cpu).has_block(x), "the newcomer took the compiled block's entry while the other was free");
}
