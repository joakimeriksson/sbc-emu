//! SDOT and UDOT (FEAT_DotProd) against the host CPU's, on the interpreter; UNDEFINED on a core
//! without them.
#![cfg(target_arch = "aarch64")]
use arm_a64::{Cpu, CpuProfile};
use emu_core::{Bus, Core, FlatRam, Trap};
use std::arch::asm;

fn emulated(word: u32, v: [u128; 3]) -> u128 {
    let mut ram = FlatRam::new(0, 0x1000);
    ram.write32(0, word).unwrap();
    let mut c = Cpu::new();
    c.profile = CpuProfile::CORTEX_A55_RK3566;
    c.sys.cpacr_el1 = 3 << 20;
    (c.el, c.pc) = (1, 0);
    c.v[..3].copy_from_slice(&v);
    c.step(&mut ram).unwrap();
    c.v[0]
}

macro_rules! check {
    ($v:expr, $($text:literal),*) => { $({
        let v: [u128; 3] = $v;
        let (mut d, word): (u128, u32);
        // SAFETY: the instruction only changes v0; its word is read from the code
        unsafe {
            asm!(".arch_extension dotprod", "ldr q0, [{p}]", "ldp q1, q2, [{p}, #16]", "2:", $text, "str q0, [{o}]", "adr {a}, 2b", "ldr {w:w}, [{a}]",
                p = in(reg) &v, o = in(reg) { d = 0; &mut d }, a = out(reg) _, w = out(reg) word, out("v0") _, out("v1") _, out("v2") _);
        }
        assert_eq!(emulated(word, v), d, "{} ({word:08x}) of {v:x?}", $text);
    })* };
}

#[test]
fn as_the_host_does_them() {
    if !std::arch::is_aarch64_feature_detected!("dotprod") { return; }
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s };
    for k in 0..2000 {
        let mut r = || match k % 4 { 0 => u128::from(next()) << 64 | u128::from(next()), 1 => u128::MAX, 2 => 0x8080_8080_8080_8080_7f7f_7f7f_7f7f_7f7f, _ => u128::from(next()) };
        check!([r(), r(), r()], "udot v0.4s, v1.16b, v2.16b", "sdot v0.4s, v1.16b, v2.16b", "udot v0.2s, v1.8b, v2.8b", "sdot v0.2s, v1.8b, v2.8b",
            "udot v0.4s, v1.16b, v2.4b[0]", "sdot v0.4s, v1.16b, v2.4b[3]", "udot v0.2s, v1.8b, v2.4b[2]", "sdot v0.2s, v1.8b, v2.4b[1]");
    }
}

#[test]
fn undefined_on_other_cores() {
    for word in [0x6e81_9466u32, 0x4f82_e020] {
        let mut ram = FlatRam::new(0, 0x1000);
        ram.write32(0, word).unwrap();
        let mut c = Cpu::new();
        (c.el, c.pc, c.sys.cpacr_el1) = (1, 0, 3 << 20);
        assert!(matches!(c.step(&mut ram), Err(Trap::Exception(..))));
        assert_eq!(c.esr[1] >> 26, 0);
    }
}
