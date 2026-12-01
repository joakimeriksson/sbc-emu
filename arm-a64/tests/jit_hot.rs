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
    cpu.ram_len = RAM as u64;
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
/// turn all get compiled; also in a table of one set, at the browser's threshold too.
#[test]
fn colliding_blocks_all_get_compiled() {
    if !available() { return; }
    for n in [2, 3, 5] {
        let pcs = colliding(n);
        let cpu = check_ring(&pcs, 2000, 8, None, None, 95);
        // the one-off entry block is not compiled
        assert!(!jit_of(&cpu).has_block(LOAD));
    }
    let pcs: Vec<u64> = (0..5).map(|i| 0x10_0000 + i * 0x1000).collect();
    for (n, hot) in [(2, 8), (3, 8), (5, 8), (3, 1024)] {
        let cpu = check_ring(&pcs[..n], 20_000, hot, Some(1), None, 90);
        assert!(!jit_of(&cpu).has_block(LOAD));
    }
}

/// A block that ran a few times and stopped keeps the entry ahead in its set; blocks that
/// then collide with it in turn still get compiled once the counts are halved.
#[test]
fn a_block_that_stopped_running_does_not_hold_its_set() {
    if !available() { return; }
    let pcs: Vec<u64> = (0..3).map(|i| 0x10_0000 + i * 0x1000).collect();
    check_ring(&pcs, 60_000, 8, Some(1), Some((0x10_8000, 5)), 90);
}

/// A loop through `n` one-instruction blocks (`add x0; b next`, 16 bytes apart): a wide,
/// evenly used working set.
fn wide(n: u64, iters: u16) -> FlatRam {
    let pcs: Vec<u64> = (0..n).map(|i| 0x10_0000 + i * 16).collect();
    ring(&pcs, iters, None)
}

/// Working sets of 5,000 to 40,000 blocks, each run equally often (the old direct-mapped
/// table compiled them all: contiguous code does not collide in it), and one at the browser's
/// threshold with the table scaled down to keep the test short.
#[test]
fn wide_working_sets_get_compiled() {
    if !available() { return; }
    for (n, iters, hot, sets) in [(5_000u64, 100u16, 8, None), (10_000, 100, 8, None), (20_000, 100, 8, None), (40_000, 100, 8, None), (1_250, 3_000, 1024, Some(1024))] {
        let cpu = run(wide(n, iters), hot, sets);
        assert_eq!(cpu.x[0], n * iters as u64);
        let (c, share) = (jit_of(&cpu).compiled, compiled_share(&cpu));
        assert!(c >= n, "{n} blocks, hot {hot}: {c} compiled");
        assert!(share >= if hot == 8 { 80 } else { 60 }, "{n} blocks, hot {hot}: only {share}% ran compiled");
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
