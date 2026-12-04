//! The flags of the add pipe's operations (`sf`), with the JIT and without: against VC4C's table
//! of results and flags measured on a Pi (`vc4c_hw.rs`), and against VC4C's emulator
//! (`src/asm/OpCodes.cpp`, translated below) over edge values.

use super::vc4c_hw::{OPERANDS, SATURATED, TABLES};
use crate::asm::*;
use crate::mem::Mem;
use crate::qpu::{self, op, Code, Env, Qpu, Stop};

const CODE: u32 = 0x1000;

struct NoEnv;
impl Env for NoEnv {}

/// `o` with `sf` on every pair `(a[k], b[k])`, sixteen lanes a run: each pair's result and
/// flags (bit 0 Z, 1 N, 2 C).
fn run_op(o: u8, a: &[u32], b: &[u32], jit: bool) -> Vec<(u32, u8)> {
    run_insn(nop().add(o, 5, A, B).ra(1).rb(2).sf(), a, b, jit)
}

/// Instruction `i`, which reads ra1 and rb2 and writes ra5, on every pair `(a[k], b[k])` as
/// `run_op`.
fn run_insn(i: I, a: &[u32], b: &[u32], jit: bool) -> Vec<(u32, u8)> {
    crate::jit::set_enabled(jit);
    let mut p = vec![i];
    p.extend_from_slice(&end());
    let code_bytes = bytes(&p);
    let mut ram = vec![0u8; 0x1_0000];
    ram[CODE as usize..CODE as usize + code_bytes.len()].copy_from_slice(&code_bytes);
    let mut out = Vec::new();
    let runs = crate::jit::runs();
    for (ca, cb) in a.chunks(16).zip(b.chunks(16)) {
        let mut q = Qpu::new();
        for l in 0..16 {
            q.ra[1][l] = ca[l % ca.len()];
            q.rb[2][l] = cb[l % cb.len()];
        }
        // mixed flags before: every lane's three must be written
        (q.z, q.n, q.c) = (0x5555, 0xaaaa, 0x3333);
        q.start(CODE, 0x8000);
        let mut code = Code::default();
        assert_eq!(q.run(&mut code, &mut Mem::new(&mut ram), &mut NoEnv, 100), Stop::End);
        for l in 0..ca.len() {
            out.push((q.ra[5][l], (q.z >> l & 1 | (q.n >> l & 1) << 1 | (q.c >> l & 1) << 2) as u8));
        }
    }
    if jit && crate::jit::enabled() {
        assert!(crate::jit::runs() > runs, "{:#018x}: the JIT did not run", i.0);
    }
    crate::jit::set_enabled(true);
    out
}

fn flags(f: u8) -> String {
    format!("{}{}{}", if f & 2 != 0 { "n" } else { "" }, if f & 4 != 0 { "c" } else { "" }, if f & 1 != 0 { "z" } else { "" })
}

/// Every add-pipe operation on VC4C's measured operands: our flags are the hardware's wherever
/// our result is. Results are the hardware's too, except where the model is known to differ
/// (counted, so that a change shows): `fadd`, `fsub` and `itof` round to nearest (the hardware
/// truncates: one step nearer zero) and `fadd` and `fsub` keep -0 (the hardware gives +0), with
/// the hardware's flags all the same; `fadd` and `fsub` follow IEEE with NaN operands (the
/// hardware gives an infinity) and `ftoi` saturates out of range (the hardware gives 0), with
/// other flags.
#[test]
fn flags_match_the_hardware_table() {
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let mut differ = Vec::new();
    for &(o, name, res, fl) in TABLES {
        let fl = fl.as_bytes();
        let (a, b): (Vec<u32>, Vec<u32>) = if res.len() == 15 { (OPERANDS.to_vec(), vec![0; 15]) } else { pairs(&OPERANDS) };
        for jit in [false, true] {
            let got = run_op(o, &a, &b, jit);
            // results that differ: with a NaN operand (and of those, how many flags differ too),
            // -0, rounding, ftoi out of range (flags differing)
            let mut n = [0; 6];
            for k in 0..res.len() {
                let (r, f) = got[k];
                let ctx = format!("jit {jit}: {:#x} {name} {:#x} = {r:#x}", a[k], b[k]);
                let (want, same_flags) = (fl[k] - b'0', f == fl[k] - b'0');
                if r == res[k] {
                    assert_eq!(flags(f), flags(want), "{ctx}: flags");
                    continue;
                }
                let (x, y) = (f32::from_bits(a[k]), f32::from_bits(b[k]));
                let float = o == op::FADD || o == op::FSUB;
                if float && (x.is_nan() || y.is_nan()) {
                    n[0] += 1;
                    n[1] += !same_flags as usize;
                } else if float && r == 0x8000_0000 && res[k] == 0 {
                    // the hardware's +0 and our -0 set the same flags
                    assert_eq!(flags(f), flags(want), "{ctx}, the hardware's +0: flags");
                    n[2] += 1;
                } else if (float || o == op::ITOF) && r >> 31 == res[k] >> 31 && (r & 0x7fff_ffff).wrapping_sub(1) == res[k] & 0x7fff_ffff {
                    // rounded the other way: the same sign and the same flags
                    assert_eq!(flags(f), flags(want), "{ctx}, the hardware's {:#x}: flags", res[k]);
                    n[3] += 1;
                } else if o == op::FTOI && !(x.abs() < 2147483648.0) {
                    n[4] += 1;
                    n[5] += !same_flags as usize;
                } else {
                    panic!("{ctx}, the hardware's {:#x}", res[k]);
                }
            }
            if n != [0; 6] {
                differ.push((name, jit, n));
            }
        }
    }
    // (NaN operand, of those with other flags, -0, rounding, ftoi out of range, of those with
    // other flags): with a NaN operand the hardware gives an infinity (C or N set), ours a NaN
    // (no flags); out of range the hardware's ftoi gives 0 (Z), ours INT_MAX (none) or INT_MIN (N)
    let known = [("fadd", [56, 56, 1, 12, 0, 0]), ("fsub", [56, 56, 6, 10, 0, 0]), ("ftoi", [0, 0, 0, 0, 2, 2]), ("itof", [0, 0, 0, 1, 0, 0])];
    let known: Vec<_> = known.iter().flat_map(|&(name, n)| [(name, false, n), (name, true, n)]).collect();
    assert_eq!(differ, known);
}

/// `add` and `sub` through the regfile-A 32-bit saturating pack (pack 8) on VC4C's measured
/// operands (its `resultSaturated` column), with the JIT and without: the results are the
/// hardware's, except where the model is known to differ (counted, so that a change shows). The
/// model saturates the exact result; the hardware's `sub` saturates every overflow to the other
/// end (`0x80000000 - 1` gives `0x80000000` on the model and `0x7fffffff` on the hardware,
/// `0 - 0x80000000` the reverse), its `add` as the model does. The model is not changed yet.
#[test]
fn sat32_matches_the_hardware_table() {
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let (a, b) = pairs(&OPERANDS);
    let mut differ = Vec::new();
    for &(o, name, res) in SATURATED {
        for jit in [false, true] {
            let got = run_insn(nop().add(o, 5, A, B).ra(1).rb(2).pack(8), &a, &b, jit);
            let mut n = 0;
            for k in 0..res.len() {
                let r = got[k].0;
                if r == res[k] {
                    continue;
                }
                let (x, y) = (a[k] as i32 as i64, b[k] as i32 as i64);
                let exact = if o == op::ADD { x + y } else { x - y };
                let ctx = format!("jit {jit}: {:#x} {name} {:#x} = {r:#x}, the hardware's {:#x}", a[k], b[k], res[k]);
                // an overflow saturated to the other end: the only known difference
                let ours = exact.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                let other = if ours < 0 { i32::MAX } else { i32::MIN };
                assert!(exact != ours as i64 && r == ours as u32 && res[k] == other as u32, "{ctx}");
                n += 1;
            }
            differ.push((name, jit, n));
        }
    }
    assert_eq!(differ, [("add", false, 0), ("add", true, 0), ("sub", false, 38), ("sub", true, 38)]);
}

// ---- VC4C's emulator, translated closely from its src/asm/OpCodes.cpp at commit 60c45367
// (`calcLiteral`, `checkMinMaxCarry`, `setFlags`; MIT licence, the notice in vc4c_hw.rs):
// (result, carry)

fn std_min(a: u32, b: u32) -> u32 { if f32::from_bits(b) < f32::from_bits(a) { b } else { a } }
fn std_max(a: u32, b: u32) -> u32 { if f32::from_bits(a) < f32::from_bits(b) { b } else { a } }
fn abs(a: u32) -> u32 { f32::from_bits(a).abs().to_bits() }

/// VC4C's `checkMinMaxCarry` (OpCodes.cpp), translated closely; MIT licence, notice in vc4c_hw.rs.
fn check_min_max_carry(a: u32, b: u32) -> bool {
    let (x, y) = (f32::from_bits(a), f32::from_bits(b));
    if x.is_nan() && y.is_nan() {
        return (a as i32) > (b as i32);
    }
    if x.is_nan() {
        return !x.is_sign_negative();
    }
    if y.is_nan() {
        return y.is_sign_negative();
    }
    x > y
}

/// VC4C's `calcLiteral` (OpCodes.cpp) for these operations, translated closely; MIT licence,
/// notice in vc4c_hw.rs.
fn vc4c(o: u8, a: u32, b: u32) -> (u32, bool) {
    let (x, y) = (f32::from_bits(a), f32::from_bits(b));
    let cmc = check_min_max_carry;
    match o {
        op::FMIN => {
            if x.is_nan() {
                return (if x.is_sign_negative() { a } else { b }, cmc(a, b));
            }
            if y.is_nan() {
                return (if y.is_sign_negative() { b } else { a }, cmc(a, b));
            }
            if x.abs() < f32::MIN_POSITIVE && y.abs() < f32::MIN_POSITIVE && !(x == 0.0 && y == 0.0) {
                return (if x.abs() < y.abs() { a } else { b }, x.abs() > y.abs());
            }
            (std_min(a, b), x > y)
        }
        op::FMAX => {
            if x.is_nan() {
                return (if x.is_sign_negative() { b } else { a }, cmc(a, b));
            }
            if y.is_nan() {
                return (if y.is_sign_negative() { a } else { b }, cmc(a, b));
            }
            if x == 0.0 && y == 0.0 {
                return (b, false);
            }
            if x.abs() < f32::MIN_POSITIVE && y.abs() < f32::MIN_POSITIVE {
                return (if x.abs() > y.abs() { a } else { b }, x.abs() > y.abs());
            }
            (std_max(a, b), x > y)
        }
        op::FMINABS => {
            let c = cmc(abs(a), abs(b));
            if x.is_nan() {
                return (abs(b), c);
            }
            if y.is_nan() {
                return (abs(a), c);
            }
            (std_min(abs(a), abs(b)), c)
        }
        op::FMAXABS => {
            let c = cmc(abs(a), abs(b));
            if x.is_nan() {
                return (abs(a), c);
            }
            if y.is_nan() {
                return (abs(b), c);
            }
            if x.is_infinite() {
                return (abs(a), c);
            }
            if y.is_infinite() {
                return (abs(b), c);
            }
            (std_max(abs(a), abs(b)), c)
        }
        op::MIN => (((a as i32).min(b as i32)) as u32, (a as i32) > (b as i32)),
        op::MAX => (((a as i32).max(b as i32)) as u32, (a as i32) > (b as i32)),
        op::SHR | op::ASR => {
            let n = b & 0x1f;
            let r = if o == op::SHR { a >> n } else { ((a as i32) >> n) as u32 };
            (r, n != 0 && (a >> (n.wrapping_sub(1) & 31)) & 1 != 0)
        }
        op::SHL => {
            let n = b & 0x1f;
            ((a << n), ((a as u64) << n >> 32) & 1 == 1)
        }
        _ => unreachable!(),
    }
}

/// VC4C's `setFlags(lit, carry)`: Z for all bits zero, N for bit 31.
fn vc4c_flags(r: u32, c: bool) -> u8 { (r == 0) as u8 | ((r >> 31) as u8) << 1 | (c as u8) << 2 }

fn pairs(vals: &[u32]) -> (Vec<u32>, Vec<u32>) {
    vals.iter().flat_map(|&a| vals.iter().map(move |&b| (a, b))).unzip()
}

/// fmin, fmax, fminabs and fmaxabs: results and flags against VC4C's emulator for every pair of
/// edge values (zeros, denormals, FLT_MIN, 1, FLT_MAX, Inf, NaNs with payloads, both signs).
#[test]
fn float_min_max_flags_match_vc4c() {
    let pos = [0, 1, 2, 0x40_0000, 0x7f_ffff, 0x80_0000, 0x80_0001, 0x3f80_0000, 0x4000_0000, 0x7f7f_ffff, 0x7f80_0000,
               0x7f80_0001, 0x7fc0_0000, 0x7fc0_0001, 0x7fff_ffff];
    let vals: Vec<u32> = pos.iter().flat_map(|&x| [x, x | 0x8000_0000]).collect();
    let (a, b) = pairs(&vals);
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    for o in [op::FMIN, op::FMAX, op::FMINABS, op::FMAXABS] {
        for jit in [false, true] {
            for (k, (r, f)) in run_op(o, &a, &b, jit).into_iter().enumerate() {
                let (wr, wc) = vc4c(o, a[k], b[k]);
                let ctx = format!("jit {jit}: op {o} {:#x} {:#x}", a[k], b[k]);
                assert_eq!(r, wr, "{ctx}: result");
                assert_eq!(r, qpu::add_op(o, a[k], b[k]), "{ctx}: add_op");
                assert_eq!(flags(f), flags(vc4c_flags(wr, wc)), "{ctx} = {r:#x}: flags");
            }
        }
    }
}

/// Integer min and max (C: the first operand greater, signed) and the shifts (C: the last bit
/// shifted out), against VC4C's emulator.
#[test]
fn integer_min_max_and_shift_flags_match_vc4c() {
    let vals = [0, 1, 2, 3, 31, 32, 33, 63, 0x7fff_ffff, 0x8000_0000, 0x8000_0001, 0xffff_ffff, 0xffff_fffe, 0x1234_5678,
                0x4000_0000, 0xc000_0000, 0xffff_ffe1];
    let (a, b) = pairs(&vals);
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    for o in [op::MIN, op::MAX, op::SHR, op::ASR, op::SHL] {
        for jit in [false, true] {
            for (k, (r, f)) in run_op(o, &a, &b, jit).into_iter().enumerate() {
                let (wr, wc) = vc4c(o, a[k], b[k]);
                let ctx = format!("jit {jit}: op {o} {:#x} {:#x}", a[k], b[k]);
                assert_eq!(r, wr, "{ctx}: result");
                assert_eq!(flags(f), flags(vc4c_flags(wr, wc)), "{ctx} = {r:#x}: flags");
            }
        }
    }
}
