//! The A64 JIT's random differential test in the browser build (tools/wasm-a64-jit-diff.mjs):
//! short programs of integer, FP and SIMD instructions, loads, stores and forward branches, run
//! by the interpreter and by compiled code from the same state. Every register, NZCV and the
//! memory they use must match (FPSR's exception flags apart: compiled code has none).
use arm_a64::Cpu;
use emu_core::{Bus, Core, FlatRam, Trap};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) }
    fn below(&mut self, n: u64) -> u64 { (self.next() >> 20) % n }
    fn bits(&mut self, n: u32) -> u32 { (self.next() >> 24) as u32 & ((1u64 << n) - 1) as u32 }
    /// a value an FP operation has a rule for, or an ordinary one
    fn single(&mut self) -> u32 {
        let s = self.bits(1) << 31;
        s | match self.below(16) {
            0 => 0, 1 => 0x7f80_0000, 2 => 0x7fc0_0000 | self.bits(20), 3 => 0x7f80_0001 | self.bits(20), 4 => self.bits(23), 5 => 1, 6 => 0x0080_0000, 7 => 0x7f7f_ffff,
            8 => 0x3f80_0000, 9 => 0x4f00_0000 | self.bits(3), 10 => 0x0080_0000 | self.bits(24), 11 => 0x3f00_0000 | self.bits(8) << 16,
            _ => 0x3800_0000 + self.bits(28),
        }
    }
    fn double(&mut self) -> u64 {
        let s = (self.bits(1) as u64) << 63;
        s | match self.below(16) {
            0 => 0, 1 => 0x7ff << 52, 2 => 0xfff << 51 | self.bits(30) as u64, 3 => 0x7ff << 52 | 1 | self.bits(30) as u64, 4 => self.next() >> 12, 5 => 1, 6 => 1 << 52, 7 => 0x7fef_ffff_ffff_ffff,
            8 => 0x3ff << 52, 9 => 0x41e0_0000_0000_0000 | self.bits(3) as u64, 10 => 0x43e0_0000_0000_0000, 11 => (self.single() & 0x7fff_ffff) as u64, 12 => 0x3690_0000_0000_0000 + (self.next() >> 5 >> 5),
            _ => 0x3f00_0000_0000_0000 + (self.next() >> 10),
        }
    }
    fn vector(&mut self) -> u128 {
        match self.below(8) {
            0 => self.next() as u128 | (self.next() as u128) << 64,
            1 => self.single() as u128,
            2 => self.double() as u128,
            3 | 4 => self.double() as u128 | (self.double() as u128) << 64,
            _ => (0..4).fold(0, |v, _| v << 32 | self.single() as u128),
        }
    }
    fn general(&mut self) -> u64 { match self.below(8) { 0 => 0, 1 => u64::MAX, 2 => 1 << 63, 3 => 0x8000_0000, 4 => self.bits(6) as u64, 5 => self.next() as u32 as u64, _ => self.next() } }
}

/// x1: the data; x2: an index into it
const DATA: u64 = 0x8000;
const CODE: u64 = 0x1000;
const SIZE: usize = 0x10000;

fn put(w: u32, hi: u32, lo: u32, v: u32) -> u32 { let m = ((1u64 << (hi - lo + 1)) - 1) as u32; w & !(m << lo) | (v & m) << lo }

/// A random instruction: mostly from the groups the JIT compiles.
fn instruction(r: &mut Rng, fp_only: bool) -> u32 {
    // general registers: x0, x3..x10 (and xzr/sp now and then), V registers: v0..v7
    let gd = |r: &mut Rng| if r.below(12) == 0 { 31 } else { [0, 3, 4, 5, 6, 7, 8, 9, 10][r.below(9) as usize] };
    let v = |r: &mut Rng| r.bits(3);
    let kind = if fp_only { r.below(10) } else { r.below(20) };
    match kind {
        // scalar FP, one group in full; conversions to and from general registers
        0..=2 => { let w = 0x1e20_0000 | r.bits(16) & 0xfc00 | r.bits(1) << 22; let g = w & 0xfc00 == 0; let w = if g { w | r.bits(1) << 31 | r.bits(5) << 16 } else { put(w, 20, 16, if w & 0x7c00 == 0x4000 { r.bits(4) } else { v(r) }) };
                  let cmp = w & 0x3c00 == 0x2000; let w = put(w, 9, 5, if g { gd(r) & 31 } else { v(r) }); let w = if g && r.bits(1) == 0 { put(w, 9, 5, v(r)) } else { w };
                  if w & 0x1c00 == 0x1000 { return put(put(w, 9, 5, 0), 4, 0, v(r)) | r.bits(8) << 13; }
                  put(w, 4, 0, if cmp { [0, 8, 16, 24][r.below(4) as usize] } else if g { gd(r) } else if w & 0xc00 == 0x400 { r.bits(4) } else { v(r) }) }
        3 => 0x1f00_0000 | r.bits(1) << 22 | r.bits(1) << 21 | r.bits(1) << 15 | v(r) << 16 | v(r) << 10 | v(r) << 5 | v(r),
        4..=7 => {
            // Advanced SIMD data processing
            if r.below(3) == 0 {
                // one register: two-misc and across/pairwise, scalar or vector, with a small opcode
                let w = 0x0e20_0800 | r.bits(2) << 29 | r.bits(2) << 22 | r.bits(5) << 12 | if r.bits(1) == 0 { 0x0010_0000 } else { 0 };
                let w = if w & 1 << 30 != 0 && r.bits(1) == 0 { w | 0x1000_0000 } else { w };
                return w | v(r) << 5 | v(r);
            }
            let top = [0x0e00_0000u32, 0x0f00_0000, 0x5e00_0000, 0x5f00_0000, 0x0e20_0400, 0x0e20_0000][r.below(6) as usize];
            let w = top | r.bits(1) << 30 | r.bits(1) << 29 | (r.bits(14) & 0x3fff) << 10;
            let w = if r.bits(2) == 0 { w } else { put(w, 20, 19, 0) };
            put(put(w, 9, 5, if w & 0x9fe0_fc00 & !0x4000_0000 == 0x0e00_1c00 { gd(r) } else { v(r) }), 4, 0, v(r))
        }
        // V-register loads and stores
        8 | 9 => {
            let (rt, rt2) = (v(r), v(r));
            match r.below(6) {
                0 => 0x3d00_0000 | r.bits(2) << 30 | r.bits(2) << 22 | r.bits(4) << 10 | 1 << 5 | rt,
                1 => 0x3c00_0000 | r.bits(2) << 30 | r.bits(2) << 22 | r.bits(6) << 12 | 1 << 5 | rt,
                2 => 0x3c20_0800 | r.bits(2) << 30 | r.bits(2) << 22 | 2 << 16 | [2, 3, 6, 7][r.below(4) as usize] << 13 | r.bits(1) << 12 | 1 << 5 | rt,
                3 => 0x2d00_0000 | r.below(3) as u32 * 0x4000_0000 | r.bits(1) << 22 | r.bits(4) << 15 | rt2 << 10 | 1 << 5 | rt,
                4 => 0x0c00_7000 | r.bits(1) << 30 | r.bits(1) << 22 | r.bits(2) << 10 | 1 << 5 | rt,
                _ => 0x0d00_0000 | r.bits(1) << 30 | r.bits(1) << 22 | (r.bits(6) & 0x37) << 10 | 1 << 5 | rt,
            }
        }
        // exclusive and ordered accesses (unpredictable where a register is used twice), DC ZVA
        10 if r.bits(1) == 0 => {
            if r.below(8) == 0 { return 0xd50b_7421; }
            let w = 0x0800_7c20 | r.bits(2) << 30 | r.bits(1) << 15;
            match r.below(4) { 0 => w | 0x009f_8000 | r.bits(1) << 22 | gd(r), 1 => w | 0x005f_0000 | gd(r), 2 => 0x38bf_c020 | r.bits(2) << 30 | gd(r), _ => w | 3 << 16 | [0, 4, 5, 31][r.below(4) as usize] }
        }
        10 => 0x3800_0000 | r.bits(2) << 30 | r.bits(2) << 22 | r.bits(6) << 12 | 1 << 5 | gd(r), // LDUR, STUR
        11 => 0x2900_0000 | r.below(3) as u32 * 0x4000_0000 | r.bits(1) << 22 | r.bits(4) << 15 | gd(r) << 10 | 1 << 5 | gd(r),
        // forward branches over one or two instructions
        12 => 0x5400_0000 | (2 + r.bits(1)) << 5 | r.bits(4),
        13 => (if r.bits(1) == 0 { 0x3400_0000 } else { 0x3600_0000 | r.bits(5) << 19 }) | r.bits(1) << 31 | r.bits(1) << 24 | (2 + r.bits(1)) << 5 | gd(r),
        // integer: immediate, register, multiply, conditional
        14 => 0x1000_0000 | r.bits(3) << 29 | (2 + r.below(6) as u32) << 23 | r.bits(13) << 10 | gd(r) << 5 | gd(r),
        15 | 16 => 0x0a00_0000 | r.bits(3) << 29 | r.bits(1) << 24 | r.bits(3) << 21 | gd(r) << 16 | r.bits(6) << 10 | gd(r) << 5 | gd(r),
        17 => 0x1a00_0000 | r.bits(3) << 29 | r.below(4) as u32 * 0x0040_0000 | gd(r) << 16 | r.bits(6) << 10 | gd(r) << 5 | (if r.bits(1) == 0 { gd(r) } else { r.bits(4) }),
        18 => 0x1b00_0000 | r.bits(1) << 31 | r.bits(3) << 21 | gd(r) << 16 | r.bits(1) << 15 | gd(r) << 10 | gd(r) << 5 | gd(r),
        _ => 0x5ac0_0000 | r.bits(1) << 31 | r.bits(3) << 10 | gd(r) << 5 | gd(r),
    }
}

#[derive(Clone)]
struct State { el: u8, x: [u64; 31], sp: u64, v: [u128; 32], nzcv: u32, fpcr: u64, data: Vec<u8> }

fn run(code: &[u32], s: &State, jit: bool) -> Result<State, String> {
    let mut ram = FlatRam::new(0, SIZE);
    for (k, w) in code.iter().enumerate() { let _ = ram.write32(CODE + 4 * k as u64, *w); }
    ram.mem[DATA as usize..DATA as usize + s.data.len()].copy_from_slice(&s.data);
    let mut c = Cpu::new();
    c.brk_to_host = true;
    c.profile.v81_atomics = true;
    (c.el, c.pc, c.nzcv, c.fpcr) = (s.el, CODE, s.nzcv, s.fpcr);
    c.sys.cpacr_el1 = 3 << 20;
    (c.x, c.v, c.sp[s.el as usize]) = (s.x, s.v, s.sp);
    c.spsel = s.el != 0;
    (c.ram, c.ram_len) = (ram.mem.as_mut_ptr(), SIZE as u64);
    if jit { c.jit = arm_a64::jit::Jit::with(1 << 16, 1); c.chain_until = 4000; }
    // twice: the second time the loads and stores have their pages at hand
    for pass in 0..2 {
        for n in 0..=8 * code.len() {
            match c.step(&mut ram) { Err(Trap::Brk(_)) => break, Err(e) => return Err(format!("{e:?}")), _ if n == 8 * code.len() => return Err("no end".into()), _ => {} }
        }
        if pass == 0 {
            ram.mem[DATA as usize..DATA as usize + s.data.len()].copy_from_slice(&s.data);
            (c.pc, c.nzcv, c.x, c.v, c.sp[s.el as usize]) = (CODE, s.nzcv, s.x, s.v, s.sp);
        }
    }
    Ok(State { x: c.x, sp: c.sp[s.el as usize], el: s.el, v: c.v, nzcv: c.nzcv, fpcr: c.fpcr, data: ram.mem[DATA as usize..DATA as usize + s.data.len()].to_vec() })
}

fn differences(a: &State, b: &State) -> Vec<String> {
    let mut d = Vec::new();
    for k in 0..31 { if a.x[k] != b.x[k] { d.push(format!("x{k}: {:x}, compiled {:x}", a.x[k], b.x[k])); } }
    if a.sp != b.sp { d.push(format!("sp: {:x}, compiled {:x}", a.sp, b.sp)); }
    for k in 0..32 { if a.v[k] != b.v[k] { d.push(format!("v{k}: {:032x}, compiled {:032x}", a.v[k], b.v[k])); } }
    if a.nzcv != b.nzcv { d.push(format!("nzcv: {:x}, compiled {:x}", a.nzcv >> 28, b.nzcv >> 28)); }
    if a.data != b.data { d.push("memory differs".into()); }
    d
}

/// `cases` random programs of up to `len` instructions; `fz`: under FPCR.FZ. The number that
/// differ; the first, cut down to what is needed, is described in `report`.
pub fn diff(cases: u32, len: u32, fz: bool, seed: u64, report: &mut String) -> u32 {
    let mut r = Rng(seed | 1);
    let mut failures = 0;
    let mut n = 0;
    while n < cases {
        // mostly a program's code: the kernel's leaves FP arithmetic to the interpreter
        let mut s = State { el: (r.below(8) == 0) as u8, x: std::array::from_fn(|_| r.general()), sp: 0xc000, v: std::array::from_fn(|_| r.vector()), nzcv: r.bits(4) << 28, fpcr: (fz as u64) << 24, data: (0..512).map(|_| 0).collect() };
        (s.x[1], s.x[2]) = (DATA + 128, r.bits(4) as u64);
        for c in s.data.chunks_mut(16) { c.copy_from_slice(&r.vector().to_le_bytes()); }
        // instructions the interpreter takes one at a time
        let mut code: Vec<u32> = Vec::new();
        let want = 1 + r.below(len as u64) as usize;
        let mut tries = 0;
        while code.len() < want && tries < 4000 {
            tries += 1;
            let i = instruction(&mut r, len < 4);
            if run(&[i, BRK, BRK, BRK, BRK], &s, false).is_ok() { code.push(i); }
        }
        if code.is_empty() { continue; }
        n += 1;
        // half of the longer ones in a loop of three, counted in x12 (branches in it may skip the
        // count, and end up at the loop's end or past it)
        let looped = len > 3 && r.bits(1) == 0;
        s.x[12] = 3;
        let end = |c: &[u32]| {
            if !looped { return [c, &[BRK; 4]].concat(); }
            // sub x12, x12, #1; cbnz x12, start (the flags pass around the loop)
            let back = 0xb500_0000 | (((-(c.len() as i32) - 3) as u32) & 0x7ffff) << 5 | 12;
            [c, &[0xd503_201f, 0xd503_201f, 0xd100_058c, back, BRK, BRK, BRK, BRK]].concat()
        };
        let bad = |c: &[u32]| match (run(&end(c), &s, false), run(&end(c), &s, true)) {
            (Ok(a), Ok(b)) => { let d = differences(&a, &b); (!d.is_empty()).then_some(d) }
            (Err(_), _) => None,
            (Ok(_), Err(e)) => Some(vec![e]),
        };
        if bad(&code).is_none() { continue; }
        failures += 1;
        if failures > 1 { continue; }
        // leave out what the difference does not need
        let mut k = 0;
        while k < code.len() { let mut c = code.clone(); c.remove(k); if bad(&c).is_some() { code = c; } else { k += 1; } }
        let used: Vec<String> = (0..8).map(|k| format!("v{k}={:032x}", s.v[k])).collect();
        *report = format!("{}\n  {}\n  {} nzcv={:x} x={:x?}", code.iter().map(|w| format!("{w:08x}")).collect::<Vec<_>>().join(" "), bad(&code).unwrap_or_default().join("\n  "), used.join(" "), s.nzcv >> 28, &s.x[..11]);
    }
    failures
}
const BRK: u32 = 0xd420_0000;
