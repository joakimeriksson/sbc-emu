//! The shader JIT against the interpreter on random blocks (`check`): from `cargo test` and, in
//! the browser build, from `tools/wasm-v3d-jit-check.mjs`.

use crate::jit::{block_for, Low};
use crate::qpu::{decode, Env, Inst, Thread, TmuKind, TmuReq, LANES, V};

/// Memory with the program at 0x1000 and words made from addresses elsewhere; every TMU,
/// TLB and VPM access logged.
struct Mem { prog: Vec<u64>, log: Vec<String>, n: u32, vary: u32 }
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
        vec![[self.n; LANES]]
    }
    fn ldvary(&mut self, t: &mut Thread) -> (V, V) {
        // (a count of its own, as `FsEnv`'s: the block fetches varyings before its TMU requests)
        self.vary += 1;
        (std::array::from_fn(|l| self.vary ^ t.fx[l].to_bits()), std::array::from_fn(|l| self.vary.wrapping_mul(3) ^ t.fy[l].to_bits()))
    }
    fn tlb_write(&mut self, _t: &mut Thread, lanes: u16, v: &V, cfg: Option<u32>) { self.log.push(format!("tlb {lanes:#x} {v:x?} {cfg:x?}")); }
}

fn state(t: &Thread) -> String {
    format!("done {} final {} prev {} end_in {:?} fa {:#x} fb {:#x} pc {:#x} unif {:#x} insns {} cfg {:x?} req {:x?} {:x?} {:x?} {:x?} {:x?} {:x?} {:x?} out {:x?} vpm {:x?} delayed {:x?}",
            t.done, t.final_section, t.prev_thrsw_dbg(), t.end_in_dbg(), t.fa, t.fb, t.pc, t.unif, t.insns, t.tmu_cfg, t.tmu_req.s, t.tmu_req.t, t.tmu_req.r, t.tmu_req.i, t.tmu_req.b, t.tmu_req.dref, t.tmu_req.data,
            t.tmu_out, t.vpm, t.delayed_dbg())
}

/// `blocks` random blocks: the interpreter, the block's IR (`eval`) and its compiled code leave
/// the same state (registers, flags, uniform pointer, TMU and VPM state, delayed writes, thread
/// switch and branch bookkeeping) and make the same TMU and TLB accesses in the same order.
/// Ok: a summary; Err: the first difference.
pub fn check(seed: u64, blocks: usize) -> Result<String, String> {
    let mut seed = seed | 1;
    let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
    const SPECIAL: [u32; 16] = [0, 0x8000_0000, 0x3f80_0000, 0xbf80_0000, 0x0000_0001, 0x8000_0010, 0x7f80_0000, 0xff80_0000,
                                0x7fc0_0000, 0x7f7f_ffff, 0x0000_001f, 0xffff_ffff, 0x7c01_7e00, 0x3c00_bc00, 0x0001_8001, 0x7f80_0001];
    let (mut total, mut compiled, mut branches) = (0, 0, 0);
    for _ in 0..blocks {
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
        let Some(blk) = block_for(&mut |k| { let w = prog.get(k).copied().unwrap_or(0x3c20_3186_bb80_0000); (decode(w), w) }) else { continue };
        let n = blk.len;
        if blk.branch.is_some() { branches += 1; }
        total += 1;
        if blk.code.compiled() { compiled += 1; }
        let mut t = Thread::new(0x1000, 0x8000, rnd() & 1 != 0);
        t.set_prev_thrsw_dbg(rnd() & 1 != 0);
        let val = |r: u64| -> u32 { match r % 4 { 0 => SPECIAL[(r >> 8) as usize % SPECIAL.len()], 1 => (r >> 16) as u32 & 0x3f, _ => (r >> 20) as u32 } };
        for k in 0..64 { for l in 0..LANES { t.r.rf[k][l] = val(rnd()); } }
        for k in 0..6 { for l in 0..LANES { t.r.acc[k][l] = val(rnd()); } }
        for l in 0..LANES { t.r.rtop[l] = val(rnd()); }
        t.fa = rnd() as u16; t.fb = rnd() as u16;
        t.tidx = 5; t.lr = 0x1234; t.barrier_id = 3;
        for l in 0..LANES { t.fx[l] = l as f32 + 0.5; t.fy[l] = 2.0 * l as f32; t.xcd[l] = l as i32; t.ycd[l] = 7 - l as i32; }
        t.vpm = (0..8).map(|_| std::array::from_fn(|_| rnd() as u32)).collect();
        t.vpm_out_base = 2;
        for k in 0..8 { t.tmu_out.push_back([100 + k; LANES]); }
        let (mut u, mut v) = (t.clone(), t.clone());
        let (mut e1, mut e2, mut e3) = (Mem { prog: prog.clone(), log: Vec::new(), n: 0, vary: 0 }, Mem { prog: prog.clone(), log: Vec::new(), n: 0, vary: 0 }, Mem { prog: prog.clone(), log: Vec::new(), n: 0, vary: 0 });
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
    if total <= blocks / 2 || branches <= blocks / 10 { return Err(format!("only {total} blocks, {branches} with branches")); }
    if simd_jit::available() && compiled != total { return Err(format!("{compiled} of {total} blocks compiled")); }
    Ok(format!("v3d: {total} random blocks ({branches} ending with a branch) match the interpreter, {compiled} compiled"))
}
