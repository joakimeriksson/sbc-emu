//! The shader JIT against the interpreter: on random blocks (`check`) and on random whole
//! programs (`check_programs`), from `cargo test` and, in the browser build, from
//! `tools/wasm-v3d-jit-check.mjs`.

use crate::jit::{block_for, Low};
use crate::qpu::{decode, Env, Inst, Stop, Thread, TmuKind, TmuReq, LANES, V};

/// Memory with the program at 0x1000 and words made from addresses elsewhere; every TMU,
/// TLB and VPM access logged.
struct Mem { prog: Vec<u64>, log: Vec<String>, n: u32, vary: u32, two: bool }
impl Mem {
    /// `two`: each TMU lookup returns two results (else one).
    fn new(prog: &[u64], two: bool) -> Self { Mem { prog: prog.to_vec(), log: Vec::new(), n: 0, vary: 0, two } }
}
impl Env for Mem {
    fn read32(&mut self, va: u32) -> u32 {
        let k = (va.wrapping_sub(0x1000) / 8) as usize;
        if va >= 0x1000 && k < self.prog.len() + 16 {
            // past the program: nops with a thread switch (as `block_for` is given)
            let w = self.prog.get(k).copied().unwrap_or(0x3c20_3186_bb80_0000);
            return if va & 4 != 0 { (w >> 32) as u32 } else { w as u32 };
        }
        // uniforms: floats, small integers, TMU configs alike
        let h = va.wrapping_mul(2654435761);
        match h >> 30 { 0 => 0x3f80_0000 ^ (h & 0xff_ffff), 1 => h & 0x3f, _ => h }
    }
    fn write32(&mut self, va: u32, v: u32) { self.log.push(format!("w {va:#x} {v:#x}")); }
    fn tmu(&mut self, _t: &Thread, k: TmuKind, cfg: &[u32], req: &TmuReq, lanes: u16) -> Vec<V> {
        self.log.push(format!("tmu {k:?} {cfg:x?} {:x?} {:x?} {:x?} {:x?} {:x?} {lanes:#x}", req.s, req.t, req.r, req.b, req.data));
        self.n += 1;
        if self.two { vec![[self.n; LANES], [self.n ^ 0x5555; LANES]] } else { vec![[self.n; LANES]] }
    }
    fn ldvary(&mut self, t: &mut Thread) -> (V, V) {
        // (a count of its own, as `FsEnv`'s: the block fetches varyings before its TMU requests)
        self.vary += 1;
        (std::array::from_fn(|l| self.vary ^ t.fx[l].to_bits()), std::array::from_fn(|l| self.vary.wrapping_mul(3) ^ t.fy[l].to_bits()))
    }
    fn tlb_write(&mut self, _t: &mut Thread, lanes: u16, v: &V, cfg: Option<u32>) { self.log.push(format!("tlb {lanes:#x} {v:x?} {cfg:x?}")); }
    fn tlb_read(&mut self, _t: &mut Thread, cfg: Option<u32>) -> V { self.log.push(format!("tlbr {cfg:x?}")); [self.n.wrapping_mul(7); LANES] }
}

fn state(t: &Thread) -> String {
    format!("done {} final {} prev {} end_in {:?} fa {:#x} fb {:#x} pc {:#x} unif {:#x} unifa {:#x} lr {:#x} msf {:x?} revf {} insns {} cfg {:x?} req {:x?} {:x?} {:x?} {:x?} {:x?} {:x?} {:x?} out {:x?} vpm {:x?} delayed {:x?}",
            t.done, t.final_section, t.prev_thrsw_dbg(), t.end_in_dbg(), t.fa, t.fb, t.pc, t.unif, t.unifa, t.lr, t.msf, t.revf, t.insns, t.tmu_cfg, t.tmu_req.s, t.tmu_req.t, t.tmu_req.r, t.tmu_req.i, t.tmu_req.b, t.tmu_req.dref, t.tmu_req.data,
            t.tmu_out, t.vpm, t.delayed_dbg())
}

const SPECIAL: [u32; 16] = [0, 0x8000_0000, 0x3f80_0000, 0xbf80_0000, 0x0000_0001, 0x8000_0010, 0x7f80_0000, 0xff80_0000,
                            0x7fc0_0000, 0x7f7f_ffff, 0x0000_001f, 0xffff_ffff, 0x7c01_7e00, 0x3c00_bc00, 0x0001_8001, 0x7f80_0001];
/// A register word from a random number: special floats, small integers, anything.
fn val(r: u64) -> u32 { match r % 4 { 0 => SPECIAL[(r >> 8) as usize % SPECIAL.len()], 1 => (r >> 16) as u32 & 0x3f, _ => (r >> 20) as u32 } }

/// `blocks` random blocks: the interpreter, the block's IR (`eval`) and its compiled code leave
/// the same state (registers, flags, uniform pointer, TMU and VPM state, delayed writes, thread
/// switch and branch bookkeeping) and make the same TMU and TLB accesses in the same order.
/// Ok: a summary; Err: the first difference.
pub fn check(seed: u64, blocks: usize) -> Result<String, String> {
    check_from(seed, 0, blocks)
}

/// As `check`, but the first `skip` blocks are only made (from the same random numbers), not
/// run: a test can go straight to a block far into a seed.
pub fn check_from(seed: u64, skip: usize, blocks: usize) -> Result<String, String> {
    let mut seed = seed | 1;
    let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
    let (mut total, mut compiled, mut branches) = (0, 0, 0);
    for case in 0..blocks {
        // a block of up to 12 instructions the lowering takes, sometimes ending with a
        // branch and its delay slots
        let want = 2 + (rnd() % 11) as usize;
        let mut low = Low::new();
        let mut prog = Vec::new();
        let mut tries = 0;
        let with_branch = rnd() % 3 == 0;
        let accept = |low: &mut Low, w: u64, slot: bool| matches!(decode(w), Inst::Alu(i) if !(slot && i.sig.thrsw) && low.inst(&i).is_some());
        while prog.len() < want && tries < 20000 && !low.s.thrsw.is_some_and(|p| prog.len() >= p as usize + 3) {
            tries += 1;
            let w = rnd();
            if accept(&mut low, w, with_branch) { prog.push(w); }
        }
        if with_branch {
            let br = loop { let w = rnd(); if let Inst::Branch(_) = decode(w) { break w; } };
            prog.push(br);
            let mut k = 0;
            while k < 3 { let w = rnd(); if accept(&mut low, w, true) { prog.push(w); k += 1; } }
        }
        // (past the program: a nop with a thread switch, which no block runs into)
        let mut fetch = |k: usize| { let w = prog.get(k).copied().unwrap_or(0x3c20_3186_bb80_0000); (decode(w), w) };
        // (a skipped block is only lowered, not compiled)
        let blk = if case < skip { if !crate::jit::block_would_be_made(&mut fetch) { continue } None } else { let Some(b) = block_for(&mut fetch) else { continue }; Some(b) };
        let mut t = Thread::new(0x1000, 0x8000, rnd() & 1 != 0);
        t.set_prev_thrsw_dbg(rnd() & 1 != 0);
        for k in 0..64 { for l in 0..LANES { t.r.rf[k][l] = val(rnd()); } }
        for k in 0..6 { for l in 0..LANES { t.r.acc[k][l] = val(rnd()); } }
        for l in 0..LANES { t.r.rtop[l] = val(rnd()); }
        t.fa = rnd() as u16; t.fb = rnd() as u16;
        t.tidx = 5; t.lr = 0x1234; t.barrier_id = 3;
        for l in 0..LANES { t.fx[l] = l as f32 + 0.5; t.fy[l] = 2.0 * l as f32; t.xcd[l] = l as i32; t.ycd[l] = 7 - l as i32; }
        t.vpm = (0..8).map(|_| std::array::from_fn(|_| rnd() as u32)).collect();
        t.vpm_out_base = 2;
        // (a block reads at most 15: 12 instructions, a branch and its 3 delay slots)
        for k in 0..16 { t.tmu_out.push_back([100 + k; LANES]); }
        let Some(blk) = blk else { continue };
        let n = blk.len;
        if blk.branch.is_some() { branches += 1; }
        total += 1;
        if blk.code.compiled() { compiled += 1; }
        let (mut u, mut v) = (t.clone(), t.clone());
        let (mut e1, mut e2, mut e3) = (Mem::new(&prog, false), Mem::new(&prog, false), Mem::new(&prog, false));
        let mut code = crate::Code::default();
        t.run_with(&mut code, &mut e1, n as u64, false);
        if !u.run_block_with(&blk, &mut e2, true) || !v.run_block_with(&blk, &mut e3, false) { return Err("a block refused to run".into()); }
        let what = || prog.iter().map(|&w| format!("{w:#018x} {:?}", decode(w))).collect::<Vec<_>>().join("\n");
        for (name, x, e) in [("IR", &u, &e2), ("code", &v, &e3)] {
            if t.r != x.r {
                let mut d = String::new();
                for k in 0..crate::qpu::NREGS { let (a, b) = (t.r.clone().as_slice()[k], x.r.clone().as_slice()[k]); if a != b { d += &format!("reg {k}: interpreter {a:x?}\n        {name} {b:x?}\n"); } }
                return Err(format!("{name}: registers differ\n{d}{}", what()));
            }
            if state(&t) != state(x) { return Err(format!("{name}: state\ninterpreter {}\n{name} {}\n{}", state(&t), state(x), what())); }
            if e1.log != e.log { return Err(format!("{name}: accesses\ninterpreter {:?}\n{name} {:?}\n{}", e1.log, e.log, what())); }
        }
    }
    let run = blocks.saturating_sub(skip);
    if total <= run / 2 || branches <= run / 10 { return Err(format!("only {total} blocks, {branches} with branches")); }
    if simd_jit::available() && compiled != total { return Err(format!("{compiled} of {total} blocks compiled")); }
    Ok(format!("v3d: {total} random blocks ({branches} ending with a branch) match the interpreter, {compiled} compiled"))
}

/// A branch at instruction `at` of a program of `len`: mostly relative to an instruction of the
/// program, else absolute, to the link register or to a register; any condition and `msfign`,
/// sometimes with a uniform-stream reload.
fn branch_word(rnd: &mut dyn FnMut() -> u64, at: usize, len: usize) -> u64 {
    let sig = 16u64;
    let cond = [0u64, 2, 3, 4, 5, 6, 7][(rnd() % 7) as usize];
    let msfign = rnd() % 3;
    let r = rnd() % 100;
    let (bdi, offset): (u64, u32) = if r < 75 {
        let target = (rnd() % len as u64) as i64;
        (1, ((target - (at as i64 + 4)) * 8) as i32 as u32)
    } else if r < 90 {
        (0, 0x1000 + 8 * (rnd() % len as u64) as u32)
    } else if r < 95 { (2, 0) } else { (3, 0) };
    let (ub, bdu) = if rnd() % 5 == 0 { (1u64, rnd() % 4) } else { (0, 0) };
    let raddr = rnd() % 64;
    let lo = ((offset >> 3) & 0x1f_ffff) as u64;
    let hi = (offset >> 24) as u64;
    (sig << 53) | (lo << 35) | (cond << 32) | (hi << 24) | (msfign << 21) | (bdu << 15) | (ub << 14) | (bdi << 12) | (raddr << 6)
}

/// `programs` random programs of 4..63 instructions, run with the JIT and without from the same
/// state, in up to four runs with random instruction budgets. The programs have branches (12%:
/// relative, absolute, to the link register or a register, with and without uniform reloads, any
/// `msfign`) and so loops, thread switches, ALU instructions the lowering takes (92%) and any
/// (8%); the threads random multisample flags, `final_section`, `prev_thrsw` and TMU queue depth.
/// After every run the stop reason, registers, thread state and every memory, TMU and TLB access
/// must agree. This covers what `check` does not: blocks entered at branch targets and after
/// other blocks, budget cuts inside a program and resuming after them, barriers and faults.
/// Ok: a summary; Err: the first difference.
pub fn check_programs(seed: u64, programs: usize) -> Result<String, String> {
    let mut seed = seed | 1;
    let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
    let (mut insns_total, mut jit_insns, mut stops) = (0u64, 0u64, [0u64; 4]);
    for p in 0..programs {
        // (no block of an earlier program: blocks repeat across programs, and in the browser
        // check the table slots of earlier programs' blocks are taken back)
        crate::jit::clear_cache();
        let len = 4 + (rnd() % 60) as usize;
        let mut prog = Vec::with_capacity(len);
        while prog.len() < len {
            let r = rnd() % 100;
            if r < 12 { let at = prog.len(); prog.push(branch_word(&mut rnd, at, len)); continue; }
            let w = rnd();
            let Inst::Alu(i) = decode(w) else { continue };
            if i.sig.thrsw && rnd() % 8 != 0 { continue; }
            // most instructions ones the JIT takes on their own; some anything
            if r < 92 && Low::new().inst(&i).is_none() { continue; }
            prog.push(w);
        }
        let mut t = Thread::new(0x1000, 0x8000, rnd() & 1 != 0);
        t.set_prev_thrsw_dbg(rnd() & 1 != 0);
        for k in 0..64 { for l in 0..LANES { t.r.rf[k][l] = val(rnd()); } }
        for k in 0..6 { for l in 0..LANES { t.r.acc[k][l] = val(rnd()); } }
        for l in 0..LANES { t.r.rtop[l] = val(rnd()); }
        t.fa = rnd() as u16; t.fb = rnd() as u16;
        t.tidx = (rnd() % 8) as u32; t.lr = 0x1000 + 8 * (rnd() % len as u64) as u32; t.barrier_id = 3;
        if rnd() % 2 == 0 { for l in 0..LANES { t.msf[l] = (rnd() % 16) as u8; } }
        for l in 0..LANES { t.fx[l] = l as f32 + 0.5; t.fy[l] = 2.0 * l as f32; t.xcd[l] = l as i32; t.ycd[l] = 7 - l as i32; }
        t.vpm = (0..8).map(|_| std::array::from_fn(|_| rnd() as u32)).collect();
        t.vpm_out_base = 2;
        for k in 0..(rnd() % 10) as u32 { t.tmu_out.push_back([100 + k; LANES]); }
        let mut u = t.clone();
        let (mut e1, mut e2) = (Mem::new(&prog, true), Mem::new(&prog, true));
        let (mut c1, mut c2) = (crate::Code::default(), crate::Code::default());
        let what = || prog.iter().enumerate().map(|(k, &w)| format!("{:#06x} {w:#018x} {:?}", 0x1000 + 8 * k, decode(w))).collect::<Vec<_>>().join("\n");
        for round in 0..4 {
            let budget = 1 + rnd() % if rnd() % 2 == 0 { 40 } else { 3000 };
            let s1 = t.run_with(&mut c1, &mut e1, budget, false);
            let before = crate::jit::runs().1;
            let s2 = u.run_with(&mut c2, &mut e2, budget, true);
            jit_insns += crate::jit::runs().1 - before;
            if s1 != s2 { return Err(format!("program {p} round {round}: stop {s1:?}, with the JIT {s2:?}\n{}", what())); }
            if t.r != u.r {
                let mut d = String::new();
                for k in 0..crate::qpu::NREGS { let (a, b) = (t.r.clone().as_slice()[k], u.r.clone().as_slice()[k]); if a != b { d += &format!("reg {k}: interpreter {a:x?}\n        JIT {b:x?}\n"); } }
                return Err(format!("program {p} round {round}: registers differ\n{d}{}", what()));
            }
            if state(&t) != state(&u) { return Err(format!("program {p} round {round}: state\ninterpreter {}\nJIT         {}\n{}", state(&t), state(&u), what())); }
            if e1.log != e2.log { return Err(format!("program {p} round {round}: accesses\ninterpreter {:?}\nJIT         {:?}\n{}", e1.log, e2.log, what())); }
            stops[match s1 { Stop::Done => 0, Stop::Barrier => 1, Stop::Budget => 2, _ => 3 }] += 1;
            if s1 == Stop::Done || s1 == Stop::Fault || t.done { break; }
        }
        insns_total += t.insns;
    }
    crate::jit::clear_cache();
    // (enough programs show every kind of stop, and blocks running)
    if programs >= 200 && (jit_insns == 0 || stops.contains(&0)) {
        return Err(format!("too little covered: {jit_insns} instructions in blocks; stops done/barrier/budget/fault {stops:?}"));
    }
    Ok(format!("v3d: {programs} random programs match the interpreter: {insns_total} instructions, {jit_insns} in blocks; stops done/barrier/budget/fault {stops:?}"))
}
