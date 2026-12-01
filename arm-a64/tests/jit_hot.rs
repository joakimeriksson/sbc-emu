//! The JIT's hot counters: blocks that share a counter slot and run in turn all get compiled.
//! (The counters used to be direct-mapped and reset on every collision, so two such blocks
//! reset each other forever and stayed in the interpreter.)
use arm_a64::{jit, Cpu};
use emu_core::{Core, FlatRam, Trap};

const RAM: usize = 16 << 20;
const LOAD: u64 = 0x8_0000;
const ADD_X0_1: u32 = 0x9100_0400; // add x0, x0, #1
const SUBS_X1_1: u32 = 0xf100_0421; // subs x1, x1, #1
const BRK0: u32 = 0xd420_0000;

fn put(ram: &mut FlatRam, pc: u64, w: u32) { ram.mem[pc as usize..pc as usize + 4].copy_from_slice(&w.to_le_bytes()); }
fn b(from: u64, to: u64) -> u32 { 0x1400_0000 | (((to.wrapping_sub(from) as i64 >> 2) as u32) & 0x3ff_ffff) }
fn b_ne(from: u64, to: u64) -> u32 { 0x5400_0001 | ((((to.wrapping_sub(from) as i64 >> 2) as u32) & 0x7_ffff) << 5) }

/// A loop of `iters` iterations through one-instruction blocks at `pcs` in turn (each ends in a
/// branch to the next; the last one's `b.ne` reaches 1 MiB back to the first), run with the JIT at compile threshold `hot`. Returns the cpu.
fn run(pcs: &[u64], iters: u16, hot: u32, sets: Option<usize>) -> Cpu {
    let mut ram = FlatRam::new(0, RAM);
    put(&mut ram, LOAD, 0xd280_0001 | (iters as u32) << 5); // movz x1, #iters
    put(&mut ram, LOAD + 4, b(LOAD + 4, pcs[0]));
    for (i, &pc) in pcs.iter().enumerate() {
        put(&mut ram, pc, ADD_X0_1);
        if let Some(&next) = pcs.get(i + 1) {
            put(&mut ram, pc + 4, b(pc + 4, next));
        } else {
            put(&mut ram, pc + 4, SUBS_X1_1);
            put(&mut ram, pc + 8, b_ne(pc + 8, pcs[0]));
            put(&mut ram, pc + 12, BRK0);
        }
    }
    let mut cpu = Cpu::new();
    cpu.brk_to_host = true;
    cpu.ram = ram.mem.as_mut_ptr();
    cpu.ram_len = RAM as u64;
    cpu.el = 1;
    cpu.pc = LOAD;
    cpu.jit = jit::Jit::with(4 << 20, hot);
    if let (Some(n), Some(j)) = (sets, cpu.jit.as_deref_mut()) { j.set_hot_sets(n); }
    cpu.chain_until = arm_a64::UNBOUNDED;
    for _ in 0..10_000_000 {
        match cpu.step(&mut ram) {
            Ok(()) => {}
            Err(Trap::Brk(0)) => {
                assert_eq!(cpu.x[0], pcs.len() as u64 * iters as u64);
                return cpu;
            }
            Err(t) => panic!("{t:?} at pc {:#x}", cpu.pc),
        }
    }
    panic!("no brk, pc {:#x}", cpu.pc)
}

/// The share of guest instructions that ran in compiled code, in percent.
fn compiled_share(cpu: &Cpu) -> u64 { cpu.jit.as_ref().unwrap().exec_insns * 100 / cpu.instret }

/// Two busybox functions 0x40004 apart shared a slot of the old table (index
/// `(pc ^ pc >> 16) >> 2`) and were interpreted forever in a shell loop.
#[test]
fn blocks_that_shared_a_slot_get_compiled() {
    if jit::Jit::with(1 << 20, 1).is_none() { return; }
    let cpu = run(&[0x10_0000, 0x14_0004], 2000, 8, None);
    let share = compiled_share(&cpu);
    assert!(share >= 95, "only {share}% of the loop ran compiled");
    let j = cpu.jit.as_ref().unwrap();
    assert!(j.has_block(0x10_0000) && j.has_block(0x14_0004));
}

/// More blocks in one set than it has entries, at the native and the browser thresholds: all
/// of them get compiled, and the one-off entry block does not.
#[test]
fn more_colliding_blocks_than_ways_all_get_compiled() {
    if jit::Jit::with(1 << 20, 1).is_none() { return; }
    for (pcs, hot) in [
        (&[0x10_0000u64, 0x10_1000][..], 8),
        (&[0x10_0000, 0x10_1000, 0x10_2000][..], 8),
        (&[0x10_0000, 0x10_1000, 0x10_2000, 0x10_3000, 0x10_4000][..], 8),
        (&[0x10_0000, 0x10_1000, 0x10_2000][..], 1024),
    ] {
        let cpu = run(pcs, 20_000, hot, Some(1));
        let j = cpu.jit.as_ref().unwrap();
        for &pc in pcs { assert!(j.has_block(pc), "{} blocks, hot {hot}: {pc:#x} not compiled", pcs.len()); }
        assert!(!j.has_block(LOAD), "the entry block ran once and was compiled");
        let share = compiled_share(&cpu);
        assert!(share >= 90, "{} blocks, hot {hot}: only {share}% ran compiled", pcs.len());
    }
}
