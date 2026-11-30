//! SM70 (Ampere SM87) instructions that cuda-samples' kernels need, run through the decoder and
//! the interpreter. Every instruction word is one NVIDIA's ptxas produced for sm_87, with its
//! disassembly from nvdisasm (CUDA 12.6) beside it.
use maxwell_shader::isa::*;
use maxwell_shader::{run, Host, Lanes, Program, Window};
use std::collections::HashMap;

const EXIT: u128 = 0x000fea0003800000_000000000000794d;
const SHARED_WINDOW: u64 = 0x7_0000_0000;
const LOCAL_WINDOW: u64 = 0x8_0000_0000;

#[derive(Default)]
struct Gpu {
    global: HashMap<u64, u8>,
    shared: Vec<u8>,
    cb: HashMap<(u32, u32), u32>,
}

impl Host<32> for Gpu {
    fn cbuf(&self, index: u32, offset: u32) -> u32 {
        self.cb.get(&(index, offset)).copied().unwrap_or(0)
    }
    fn load(&mut self, addr: u64, out: &mut [u8]) {
        for (k, b) in out.iter_mut().enumerate() {
            *b = self.global.get(&(addr + k as u64)).copied().unwrap_or(0);
        }
    }
    fn store(&mut self, addr: u64, data: &[u8]) {
        for (k, &b) in data.iter().enumerate() {
            self.global.insert(addr + k as u64, b);
        }
    }
    fn window(&self, addr: u64) -> Window {
        if addr.wrapping_sub(SHARED_WINDOW) < 1 << 24 {
            Window::Shared((addr - SHARED_WINDOW) as u32)
        } else if addr.wrapping_sub(LOCAL_WINDOW) < 1 << 24 {
            Window::Local((addr - LOCAL_WINDOW) as u32)
        } else {
            Window::Global
        }
    }
    fn shared(&mut self) -> &mut [u8] {
        &mut self.shared
    }
}

impl Gpu {
    fn word(&mut self, addr: u64) -> u32 {
        let mut b = [0; 4];
        self.load(addr, &mut b);
        u32::from_le_bytes(b)
    }
    fn shared_word(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.shared[at..at + 4].try_into().unwrap())
    }
}

fn program(code: &[u128]) -> Program {
    let words: Vec<u64> = code.iter().chain([&EXIT]).flat_map(|w| [*w as u64, (*w >> 64) as u64]).collect();
    Program::decode_sm70_at(0, &mut |a| words.get(a as usize / 8).copied()).unwrap()
}

/// Runs `code` on the lanes in `mask`, after `setup`.
fn exec(code: &[u128], mask: u32, gpu: &mut Gpu, setup: impl FnOnce(&mut Lanes<32>)) -> (Program, Lanes<32>) {
    let p = program(code);
    let mut l = Lanes::<32>::new();
    l.set_local_size(64);
    l.start(&p, mask, 0);
    setup(&mut l);
    let mut fuel = 10_000;
    run(&p, &mut l, gpu, &mut fuel);
    (p, l)
}

/// The register an operation of the program writes (where the decoder put a uniform one).
fn dest(p: &Program, f: impl Fn(&Op) -> Option<Reg>) -> Reg {
    p.insts().iter().find_map(|i| f(&i.op)).expect("the operation")
}

#[test]
fn redux_reduces_over_running_lanes() {
    // REDUX.SUM.S32 UR4, R5 and REDUX.MAX.S32 UR5, R5 (simpleAtomicIntrinsics)
    for (word, want) in [(0x000e24000000c200_00000000050473c4u128, 0u32), (0x000eaa0000014200_00000000050573c4, 1)] {
        let mask = 0x00ff_0f0f;
        let (p, l) = exec(&[word], mask, &mut Gpu::default(), |l| l.gpr[5] = std::array::from_fn(|i| (i as i32 - 10) as u32));
        let d = dest(&p, |op| if let Op::Redux { d, .. } = *op { Some(d) } else { None });
        let vals = (0..32).filter(|i| mask >> i & 1 != 0).map(|i| i - 10);
        let expect = if want == 0 { vals.sum::<i32>() } else { vals.max().unwrap() };
        assert!(l.gpr[d as usize].iter().all(|&v| v as i32 == expect), "{:?}", p.insts()[0].op);
    }
}

#[test]
fn match_any_groups_equal_lanes() {
    // MATCH.ANY R0, R5 (jacobiCudaGraphs)
    let (_, l) = exec(&[0x000e6200000e8000_00000000050073a1], !0, &mut Gpu::default(), |l| l.gpr[5] = std::array::from_fn(|i| i as u32 % 3));
    for i in 0..32 {
        let want = (0..32).filter(|j| j % 3 == i % 3).fold(0u32, |m, j| m | 1 << j);
        assert_eq!(l.gpr[0][i], want);
    }
}

#[test]
fn generic_load_and_store_follow_the_windows() {
    let mut gpu = Gpu { shared: vec![0; 256], ..Default::default() };
    gpu.shared[0x40..0x44].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    gpu.store(0x9000, &0xcafe_f00du32.to_le_bytes());
    // LD.E R12, [R20.64]: even lanes read shared memory through its window, odd ones global
    let (_, l) = exec(&[0x000ea6000c101900_00000004140c7980], !0, &mut gpu, |l| {
        l.gpr[20] = std::array::from_fn(|i| if i % 2 == 0 { (SHARED_WINDOW + 0x40) as u32 } else { 0x9000 });
        l.gpr[21] = std::array::from_fn(|i| if i % 2 == 0 { (SHARED_WINDOW >> 32) as u32 } else { 0 });
    });
    for i in 0..32 {
        assert_eq!(l.gpr[12][i], if i % 2 == 0 { 0x1234_5678 } else { 0xcafe_f00d }, "lane {i}");
    }
    // ST.E.64 [R18.64], R8: lane 0 to shared memory at 0x80, lane 1 to global memory
    exec(&[0x000fe8000c101b04_0000000812007985], 3, &mut gpu, |l| {
        l.gpr[18] = [(SHARED_WINDOW + 0x80) as u32, 0xa000].into_iter().chain([0; 30]).collect::<Vec<_>>().try_into().unwrap();
        l.gpr[19] = [(SHARED_WINDOW >> 32) as u32, 0].into_iter().chain([0; 30]).collect::<Vec<_>>().try_into().unwrap();
        l.gpr[8] = [11; 32];
        l.gpr[9] = [22; 32];
    });
    assert_eq!((gpu.shared_word(0x80), gpu.shared_word(0x84)), (11, 22));
    assert_eq!((gpu.word(0xa000), gpu.word(0xa004)), (11, 22));
}

#[test]
fn shared_atomics() {
    let mut gpu = Gpu { shared: vec![0; 64], ..Default::default() };
    // ATOMS.ADD R77, [R74], R7: every lane adds its number to word 8; each gets the sum before it
    let (_, l) = exec(&[0x0042a40000000000_000000074a4d738c], !0, &mut gpu, |l| {
        l.gpr[74] = [8; 32];
        l.gpr[7] = std::array::from_fn(|i| i as u32);
    });
    assert_eq!(gpu.shared_word(8), (0..32).sum::<u32>());
    assert_eq!(l.gpr[77][5], (0..5).sum::<u32>());
    // ATOMS.POPC.INC.32 RZ, [R5+URZ] (histogram): one per lane
    exec(&[0x0001e2000d00003f_0000000005ff7f8c], 0xffff, &mut gpu, |l| l.gpr[5] = std::array::from_fn(|i| 16 + 4 * (i as u32 % 2)));
    assert_eq!((gpu.shared_word(16), gpu.shared_word(20)), (8, 8));
    // ATOMS.CAST.SPIN.64 R10, [R13], R8, R10: stores R10:R11 where the pair at R13 is R8:R9
    gpu.shared[32..40].copy_from_slice(&7u64.to_le_bytes());
    let (_, l) = exec(&[0x001e24000180040a_000000080d0a738d], 3, &mut gpu, |l| {
        l.gpr[13] = [32; 32];
        l.gpr[8] = [7, 6].into_iter().chain([0; 30]).collect::<Vec<_>>().try_into().unwrap();
        l.gpr[9] = [0; 32];
        l.gpr[10] = [99; 32];
        l.gpr[11] = [0; 32];
    });
    assert_eq!((l.gpr[10][0], l.gpr[10][1]), (1, 0));
    assert_eq!(u64::from_le_bytes(gpu.shared[32..40].try_into().unwrap()), 99);
}

#[test]
fn global_compare_and_swap() {
    // ATOMG.E.CAS.STRONG.SYS PT, R4, [R2+0x1c], R4, R5: a 64-bit address (simpleAtomicIntrinsics)
    let mut gpu = Gpu::default();
    gpu.store(0x2_0000_001c, &5u32.to_le_bytes());
    let (_, l) = exec(&[0x000ea200001f4105_00001c04020473a9], 1, &mut gpu, |l| {
        l.gpr[2] = [0; 32];
        l.gpr[3] = [2; 32];
        l.gpr[4] = [5; 32];
        l.gpr[5] = [9; 32];
    });
    assert_eq!((l.gpr[4][0], gpu.word(0x2_0000_001c)), (5, 9));
}

#[test]
fn doubles() {
    let pair = |l: &mut Lanes<32>, r: usize, v: f64| {
        l.gpr[r] = [v.to_bits() as u32; 32];
        l.gpr[r + 1] = [(v.to_bits() >> 32) as u32; 32];
    };
    let get = |l: &Lanes<32>, r: usize| f64::from_bits(l.gpr[r][0] as u64 | (l.gpr[r + 1][0] as u64) << 32);
    // DADD R10, R2, R10; DFMA R14, R12, R12, R14; DSETP.GEU.AND P0, PT, R14, 1, PT
    let (_, l) = exec(
        &[0x002288000000000a_00000000020a7229, 0x001064000000000e_0000000c0c0e722b, 0x002e1c0003f0e000_3ff000000e00742a],
        !0,
        &mut Gpu::default(),
        |l| {
            pair(l, 2, 1.25);
            pair(l, 10, 2.5);
            pair(l, 12, 0.5);
            pair(l, 14, 0.5);
        },
    );
    assert_eq!((get(&l, 10), get(&l, 14)), (3.75, 0.75));
    assert_eq!(l.pred[0], 0, "0.75 >= 1 is false");
    for (a, b, want) in [(1.0, 2.0, false), (2.0, 1.0, true), (f64::NAN, 1.0, false), (1.0, f64::NAN, true), (0.0, -0.0, true), (-0.0, 0.0, false)] {
        assert_eq!(maxwell_shader_dmax(a, b), want, "max({a}, {b})");
    }
}

/// DSETP.MAX P0, P1, R2, R4 through the interpreter: whether max(a, b) is a.
fn maxwell_shader_dmax(a: f64, b: f64) -> bool {
    // DSETP.MAX.AND P0, P1, R22, c[0x2][0x8], PT (eigenvalues), b from the constant buffer
    let mut gpu = Gpu::default();
    gpu.cb.insert((2, 8), b.to_bits() as u32);
    gpu.cb.insert((2, 12), (b.to_bits() >> 32) as u32);
    let (_, l) = exec(&[0x002e22000390f000_008002001600762a], 1, &mut gpu, |l| {
        l.gpr[22] = [a.to_bits() as u32; 32];
        l.gpr[23] = [(a.to_bits() >> 32) as u32; 32];
    });
    assert_eq!(l.pred[1] & 1 != 0, a.is_nan() && b.is_nan());
    l.pred[0] & 1 != 0
}

#[test]
fn float_operand_modifiers() {
    // FFMA R15, |R13|, 0.23164190351963043213, R0 (BlackScholes)
    let (_, l) = exec(&[0x000fe200000002003e6d33890d0f7823], 1, &mut Gpu::default(), |l| {
        l.gpr[13] = [(-2.0f32).to_bits(); 32];
        l.gpr[0] = [1.0f32.to_bits(); 32];
    });
    assert_eq!(f32::from_bits(l.gpr[15][0]), 2.0f32.mul_add(0.231_641_9, 1.0));
    // FSEL R3, -R3, R3, !P0 (quasirandomGenerator): P0 clear selects -R3
    let (_, l) = exec(&[0x000fc80004000100_0000000303037208], 1, &mut Gpu::default(), |l| l.gpr[3] = [1.5f32.to_bits(); 32]);
    assert_eq!(f32::from_bits(l.gpr[3][0]), -1.5);
}

#[test]
fn bit_operations() {
    // BREV R4, R5 (SobolQRNG); SGXT R4, R0, 0x18 (cppIntegration)
    let (_, l) = exec(&[0x000e620000000000_0000000500047301], 1, &mut Gpu::default(), |l| l.gpr[5] = [0x0000_00f1; 32]);
    assert_eq!(l.gpr[4][0], 0x8f00_0000);
    let (_, l) = exec(&[0x044fe40000000200_000000180004781a], 1, &mut Gpu::default(), |l| l.gpr[0] = [0x0080_0001; 32]);
    assert_eq!(l.gpr[4][0], 0xff80_0001);
    // PLOP3.LUT P0, PT, P0, P1, P2, 0xe0, 0x0 (fastWalshTransform): P0 & (P1 | P2)
    let (_, l) = exec(&[0x000fe40000703c20_000000000000781c], !0, &mut Gpu::default(), |l| {
        l.pred[0] = 0b1111_0000;
        l.pred[1] = 0b1100_1100;
        l.pred[2] = 0b1010_1010;
    });
    assert_eq!(l.pred[0] & 0xff, 0b1110_0000);
}

#[test]
fn local_memory_at_the_top_of_its_window() {
    // STL.64 [0xfffdf8], R2 and LDL.64 R2, [0xfffdf8]: what NVIDIA's compiler adds around
    // MEMBAR.SYS. Between them R2 is changed (IADD3 R2, R2, 0x1, RZ from a listing).
    let (_, l) = exec(
        &[0x0013e40000100a00_fffdf802ff007387, 0x000fe20007ffe0ff_0000000102027810, 0x002e220000100a00_fffdf800ff027983],
        1,
        &mut Gpu::default(),
        |l| {
            l.gpr[2] = [0x1111; 32];
            l.gpr[3] = [0x2222; 32];
        },
    );
    assert_eq!((l.gpr[2][0], l.gpr[3][0]), (0x1111, 0x2222));
}

#[test]
fn clock_advances() {
    // S2UR UR6, SR_CLOCKLO twice with work between them (concurrentKernels' clock_block spins
    // on clock64() until enough cycles have gone by)
    let s2ur = 0x000e22000000500000000000000679c3u128;
    let s2ur7 = s2ur & !(0xffu128 << 16) | 7 << 16;
    let nop = 0x000fc00000000000_0000000000007918u128;
    let (p, l) = exec(&[s2ur, nop, nop, nop, s2ur7], 1, &mut Gpu::default(), |_| {});
    let regs: Vec<Reg> = p.insts().iter().filter_map(|i| if let Op::S2R { d, sys: 0x50 } = i.op { Some(d) } else { None }).collect();
    assert_eq!(regs.len(), 2);
    assert!(l.gpr[regs[1] as usize][0] > l.gpr[regs[0] as usize][0]);
}
