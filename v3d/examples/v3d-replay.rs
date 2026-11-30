//! Replay a V3D job capture (`SBC_V3D_CAPTURE`, see `v3d::capture`) on the host:
//!
//!   cargo run --release -p v3d --example v3d-replay -- CAPTURE [ROUNDS] [-v]
//!
//! Runs the captured jobs ROUNDS times (default 3) and prints, per kind, the median host time
//! per round and the QPU instructions, then one hash over the memory every job left: two runs
//! (builds, `SBC_V3D_JIT`, `SBC_V3D_THREADS`) that render the same give the same hash.
//! `-v` lists every job. The job memory is laid out before each job, outside the timing.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// CPU time of the whole process (all threads) in ns: on a shared host the wall-clock time of a
/// job depends on the other load, its CPU time much less.
fn cpu_ns() -> u64 {
    #[repr(C)]
    struct Ts { s: i64, ns: i64 }
    extern "C" { fn clock_gettime(clk: i32, ts: *mut Ts) -> i32; }
    const PROCESS_CPU: i32 = if cfg!(target_os = "macos") { 12 } else { 2 };
    let mut t = Ts { s: 0, ns: 0 };
    // SAFETY: a plain libc call writing the struct it is given
    unsafe { clock_gettime(PROCESS_CPU, &mut t) };
    t.s as u64 * 1_000_000_000 + t.ns as u64
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let verbose = args.iter().any(|a| a == "-v");
    let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let Some(path) = pos.first() else { eprintln!("usage: v3d-replay CAPTURE [ROUNDS] [-v]"); std::process::exit(2) };
    let rounds: usize = pos.get(1).and_then(|s| s.parse().ok()).unwrap_or(3);
    let cap = v3d::capture::load(std::path::Path::new(path.as_str())).unwrap_or_else(|e| { eprintln!("{path}: {e}"); std::process::exit(1) });
    let mut mem = v3d::capture::ReplayMem::new(&cap);
    eprintln!("{} jobs, {} distinct pages, {} MiB of replay memory", cap.jobs.len(), cap.pages.len(), mem.ram.len() >> 20);
    let mut times = vec![[0u64; 4]; rounds];
    let mut cpu = vec![[0u64; 4]; rounds];
    let mut insns = [0u64; 4];
    let mut count = [0usize; 4];
    let mut first_hash = None;
    for round in 0..rounds {
        let mut rep = v3d::capture::Replayer::new();
        let mut all = DefaultHasher::new();
        for (n, j) in cap.jobs.iter().enumerate() {
            mem.load(&cap, j);
            let c0 = cpu_ns();
            let r = rep.run(&mut mem, j);
            let k = j.kind as usize & 3;
            times[round][k] += r.ns;
            cpu[round][k] += cpu_ns() - c0;
            if round == 0 { insns[k] += r.insns; count[k] += 1; }
            r.hash.hash(&mut all);
            if verbose && round == 0 { println!("{n:4} {:6} {:9.3} ms {:10} insns  {:016x}", j.kind_name(), r.ns as f64 / 1e6, r.insns, r.hash); }
        }
        let h = all.finish();
        match first_hash { None => first_hash = Some(h), Some(f) if f != h => eprintln!("round {round}: hash {h:016x} differs from round 0's {f:016x}"), _ => {} }
    }
    for (k, name) in ["bin", "render", "tfu", "csd"].iter().enumerate() {
        if count[k] == 0 { continue; }
        let mut t: Vec<u64> = times.iter().map(|t| t[k]).collect();
        t.sort();
        let med = t[t.len() / 2] as f64 / 1e6;
        let mut c: Vec<u64> = cpu.iter().map(|t| t[k]).collect();
        c.sort();
        let cmed = c[c.len() / 2] as f64 / 1e6;
        println!("{name:6} {:4} jobs  {:9.2} ms/round (median of {rounds}; min {:.2})  {:6.2} ms/job  CPU {:9.2} ms/round (min {:.2})  {:12} QPU instructions",
                 count[k], med, t[0] as f64 / 1e6, med / count[k] as f64, cmed, c[0] as f64 / 1e6, insns[k]);
    }
    let (runs, jinsns, refused) = v3d::jit::runs();
    let total: u64 = insns.iter().sum::<u64>() * rounds as u64;
    if runs > 0 {
        println!("JIT (this thread): {runs} block runs, {:.1} instructions each, {:.0}% of QPU instructions; {refused} refused; {} blocks compiled",
                 jinsns as f64 / runs as f64, 100.0 * jinsns as f64 / total.max(1) as f64, simd_jit::stats().0);
    }
    for (what, n, len) in v3d::jit::stop_stats().into_iter().take(15) { println!("  block runs {n:9} ({:5.1} insns) ended by {what}", len as f64 / n as f64); }
    println!("hash {:016x}", first_hash.unwrap_or(0));
}
