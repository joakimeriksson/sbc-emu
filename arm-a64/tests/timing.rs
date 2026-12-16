//! The Cortex-A53 timing model (`arm_a64::timing`) on small programs: issue width, latencies,
//! the caches and DRAM, the prefetcher, branch prediction. The expectations are the model's
//! design figures (`Params::cortex_a53`, LLVM's A53 latencies), within a margin for the code
//! around the measured part (fetch, the loop's setup).
mod common;
use arm_a64::timing::{Cluster, Params, Stats};
use arm_a64::Cpu;
use common::{assemble, LOAD, RAM};
use emu_core::{Bus, Core, FlatRam, Trap};

/// Run `src` at EL1 (MMU off) with a timing model at 1000 MHz until `brk #0`; `brk #1` starts
/// the count again (after a warm-up). `init` prepares RAM first. Returns the stats and the core.
fn timed(src: &str, init: impl FnOnce(&mut FlatRam)) -> (Stats, Cpu) {
    let code = assemble(src);
    let mut ram = FlatRam::new(0, RAM);
    ram.load(LOAD, &code).unwrap();
    init(&mut ram);
    let mut cpu = Cpu::new();
    cpu.brk_to_host = true;
    cpu.ram = ram.mem.as_mut_ptr();
    cpu.ram_len = ram.mem.len() as u64;
    cpu.el = 1;
    cpu.pc = LOAD;
    cpu.sp = [0x40_0000, 0x50_0000, 0x60_0000, 0x70_0000];
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.enable_timing(0, Cluster::new(Params::cortex_a53(1000), 1));
    for _ in 0..10_000_000 {
        match cpu.step(&mut ram) {
            Ok(()) => {}
            Err(Trap::Brk(0)) => return (cpu.timing.as_ref().unwrap().stats(), cpu),
            Err(Trap::Brk(1)) => { cpu.pc += 4; cpu.timing.as_mut().unwrap().reset_stats(); }
            Err(t) => panic!("stopped with {t:?} at {:#x}", cpu.pc),
        }
    }
    panic!("no brk");
}

/// Cycles of `body` per repetition: `n` copies in a loop, run twice to warm the caches and the
/// predictor, then `LOOPS` times measured; less the same without the body (the loop's own
/// instructions, which pair with the body's when there is room).
const LOOPS: u64 = 20;
fn cycles_of(setup: &str, body: &str, n: usize, init: impl Fn(&mut FlatRam)) -> u64 {
    let prog = |b: &str| format!("{setup}\nmov x28, #2\nbl 9f\nbrk #1\nmov x28, #{LOOPS}\nbl 9f\nbrk #0\n9:\n{b}\nsubs x28, x28, #1\nb.ne 9b\nret");
    let with = timed(&prog(&format!(".rept {n}\n{body}\n.endr")), &init).0.cycles;
    let without = timed(&prog(""), &init).0.cycles;
    (with - without) / LOOPS
}

fn near(got: u64, want: u64, pct: u64) -> bool { got.abs_diff(want) * 100 <= want * pct }

#[test]
fn a_dependent_chain_issues_one_per_cycle_and_independent_pairs_two() {
    let dep = cycles_of("", "add x0, x0, #1", 200, |_| {});
    assert!(near(dep, 200, 5), "dependent adds: {dep} cycles for 200");
    let pairs = cycles_of("", "add x0, x0, #1\nadd x1, x1, #1", 100, |_| {});
    assert!(near(pairs, 100, 5), "independent pairs: {pairs} cycles for 100 pairs");
    // two loads never pair (one load/store unit)
    let loads = cycles_of("mov x2, #0x200000", "ldr x0, [x2]\nldr x1, [x2, #8]", 50, |_| {});
    assert!(near(loads, 100, 5), "loads: {loads} cycles for 100");
}

#[test]
fn latencies_multiply_and_load_to_use() {
    let mul = cycles_of("mov x1, #3", "mul x0, x0, x1", 100, |_| {});
    assert!(near(mul, 400, 5), "64-bit multiply chain: {mul} cycles for 100 (4 each)");
    // a chain of L1 hits: each load waits for the one before (3 cycles)
    let chase = cycles_of("mov x0, #0x200000", "ldr x0, [x0]", 100, |r| { r.write64(0x20_0000, 0x20_0000).unwrap(); });
    assert!(near(chase, 300, 5), "L1 pointer chase: {chase} cycles for 100");
    // FMLA chains through its accumulator in 4 cycles, its full latency is 8
    let acc = cycles_of("", "fmla v0.4s, v1.4s, v2.4s", 100, |_| {});
    assert!(near(acc, 400, 5), "FMLA accumulator chain: {acc} cycles for 100");
    let full = cycles_of("", "fmla v0.4s, v1.4s, v2.4s\nfadd v1.4s, v0.4s, v0.4s", 50, |_| {});
    assert!(near(full, 50 * 12, 5), "FMLA then a use of its result: {full} cycles for 50");
}

#[test]
fn a_pointer_chase_through_dram_costs_the_memory_latency() {
    // 200 nodes 64 KiB + a line apart: every one misses the L1 and the L2
    let nodes: Vec<u64> = (0..200u64).map(|k| 0x10_0000 + ((k * 37) % 200) * 0x1_0040).collect();
    let init = |r: &mut FlatRam| { for w in nodes.windows(2) { r.write64(w[0], w[1]).unwrap(); } };
    let setup = format!("mov x0, #{:#x}\nmovk x0, #{:#x}", nodes[0] & 0xffff_0000, nodes[0] & 0xffff);
    let prog = |b: &str| format!("{setup}\n{b}\nbrk #0");
    let c = timed(&prog(".rept 199\nldr x0, [x0]\n.endr"), init).0.cycles - timed(&prog(""), init).0.cycles;
    let per = c / 199;
    // the L2's 12 cycles and DRAM's 110 ns at 1 GHz, and the use
    assert!((115..=135).contains(&per), "{per} cycles per DRAM load");
}

#[test]
fn the_prefetcher_hides_most_of_a_sequential_stream() {
    // sum 64 KiB, 8 bytes at a time
    let (s, _) = timed("mov x0, #0x200000\nmov x2, #8192\n1: ldr x1, [x0], #8\nadd x3, x3, x1\nsubs x2, x2, #1\nb.ne 1b\nbrk #0", |_| {});
    let lines = 65536 / 64;
    assert!(s.prefetches > lines / 2, "{} prefetches for {lines} lines", s.prefetches);
    // without the prefetcher each line would cost ~120 cycles
    let per_line = s.cycles / lines;
    assert!(per_line < 60, "{per_line} cycles per line ({s:?})");
    // the loop branch is predicted
    assert!(s.mispredicts * 100 < s.branches, "{} of {} mispredicted", s.mispredicts, s.branches);
}

#[test]
fn virtual_time_is_the_modelled_cycles_at_the_clock() {
    let (s, cpu) = timed(".rept 1000\nadd x0, x0, #1\n.endr\nbrk #0", |_| {});
    // 1000 MHz: one ns per cycle; the retired-instruction counter is time, not instructions
    assert_eq!(cpu.now_ns(), s.cycles * 1000 / 1000);
    assert_eq!(s.retired, 1000, "brk does not retire");
}


#[test]
fn the_markers_are_noted_for_the_machine_and_otherwise_nops() {
    for (m, want) in [("hint #124", 124u8), ("hint #125", 125), ("hint #126", 126), ("hint #127", 127)] {
        let r = common::run(&format!("mov x0, #7\n{m}\nadd x0, x0, #1\nbrk #0"));
        assert_eq!((r.cpu.timing_mark, r.x(0)), (Some(want), 8), "{m}");
    }
    // the hints around them stay NOPs
    assert_eq!(common::run("hint #123\nbrk #0").cpu.timing_mark, None);
    assert_eq!(arm_a64::timing::mark_of(0xd503_2f9f), Some(124));
    assert_eq!(arm_a64::timing::mark_of(0xd503_201f), None);
}
