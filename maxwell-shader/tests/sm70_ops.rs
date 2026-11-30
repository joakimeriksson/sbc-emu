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

/// Two warps of a workgroup through BAR.RED.POPC + B2R.RESULT and BAR.RED.AND + B2R.RESULT
/// (`__syncthreads_count`, `__syncthreads_and`), scheduled as the compute engine does: every
/// warp to the barrier, then on.
#[test]
fn barrier_reductions() {
    #[derive(Default)]
    struct Wg {
        acc: Option<u32>,
        result: u32,
        op: u8,
    }
    impl Host<32> for Wg {
        fn cbuf(&self, _: u32, _: u32) -> u32 {
            0
        }
        fn barrier_reduce(&mut self, op: u8, v: u32) {
            self.op = op;
            self.acc = Some(match self.acc {
                None => v,
                Some(a) if op == 0 => a + v,
                Some(a) if op == 1 => a & v,
                Some(a) => a | v,
            });
        }
        fn barrier_result(&mut self) -> u32 {
            self.result
        }
    }
    let p = program(&[
        0x000fe20000814000_0000000000007b1d, // BAR.RED.POPC.DEFER_BLOCKING 0x0, P1
        0x000e2800000e4000_000000000014731c, // B2R.RESULT R20
        0x000fec0000814400_0000000000007b1d, // BAR.RED.AND.DEFER_BLOCKING 0x0, P1
        0x000e640000004000_0000000000ff731c, // B2R.RESULT RZ, P0
    ]);
    let mut warps: Vec<Lanes<32>> = (0..2).map(|_| Lanes::new()).collect();
    for (k, l) in warps.iter_mut().enumerate() {
        l.start(&p, !0, 0);
        // warp 0: P1 in 5 lanes; warp 1: in all of them
        l.pred[1] = if k == 0 { 0b11111 } else { !0 };
    }
    let mut h = Wg::default();
    let mut left = [true; 2];
    while left.iter().any(|&x| x) {
        if let Some(v) = h.acc.take() {
            h.result = v;
        }
        for (k, l) in warps.iter_mut().enumerate() {
            if left[k] {
                let mut fuel = 1000;
                match run(&p, l, &mut h, &mut fuel) {
                    maxwell_shader::Exit::Done => left[k] = false,
                    maxwell_shader::Exit::Barrier => {}
                    e => panic!("{e:?}"),
                }
            }
        }
    }
    assert!(warps.iter().all(|l| l.gpr[20][7] == 37), "{}", warps[0].gpr[20][7]);
    assert!(warps.iter().all(|l| l.pred[0] == 0), "not every thread holds P1");
}

/// HMMA.16816.F32 R24, R16, R20, R32 (ptxas for mma.sync.m16n8k16.row.col.f32.f16.f16.f32) with
/// A the 16 x 16 identity: D is B's first 16 rows plus C, at the places PTX's fragment layouts
/// give (lane i: group g = i / 4, t = i % 4; A's registers hold rows g and g + 8, columns 2t, 2t + 1
/// and 2t + 8, 2t + 9; B's rows 2t, 2t + 1 and 2t + 8, 2t + 9 of column g; D's (g, 2t), (g, 2t + 1),
/// (g + 8, 2t), (g + 8, 2t + 1)).
#[test]
fn hmma_fragments() {
    let half = |x: f32| -> u32 {
        // small integers are exact in f16: sign 0, exponent and mantissa by hand
        if x == 0.0 {
            return 0;
        }
        let e = x.log2().floor() as i32;
        let m = (x / 2f32.powi(e) - 1.0) * 1024.0;
        (((e + 15) as u32) << 10) | m as u32
    };
    let a = |row: usize, col: usize| if row == col { 1.0 } else { 0.0 };
    let b = |k: usize, n: usize| (k * 8 + n) as f32;
    let (_, l) = exec(&[0x0e0fe40000001820_000000141018723c], !0, &mut Gpu::default(), |l| {
        for lane in 0..32 {
            let (g, t) = (lane / 4, lane % 4);
            let pair = |x: f32, y: f32| half(x) | half(y) << 16;
            l.gpr[16][lane] = pair(a(g, 2 * t), a(g, 2 * t + 1));
            l.gpr[17][lane] = pair(a(g + 8, 2 * t), a(g + 8, 2 * t + 1));
            l.gpr[18][lane] = pair(a(g, 2 * t + 8), a(g, 2 * t + 9));
            l.gpr[19][lane] = pair(a(g + 8, 2 * t + 8), a(g + 8, 2 * t + 9));
            l.gpr[20][lane] = pair(b(2 * t, g), b(2 * t + 1, g));
            l.gpr[21][lane] = pair(b(2 * t + 8, g), b(2 * t + 9, g));
            for r in 0..4 {
                l.gpr[32 + r][lane] = 0.5f32.to_bits();
            }
        }
    });
    for lane in 0..32 {
        let (g, t) = (lane / 4, lane % 4);
        let want = [b(g, 2 * t), b(g, 2 * t + 1), b(g + 8, 2 * t), b(g + 8, 2 * t + 1)].map(|x| x + 0.5);
        let got: Vec<f32> = (0..4).map(|r| f32::from_bits(l.gpr[24 + r][lane])).collect();
        assert_eq!(got, want, "lane {lane}");
    }
}

/// LDSM.16.M88.4 R20, [R16]: lane i gives the address of row i % 8 of matrix i / 8 and gets, in
/// register j, elements 2(i % 4) and 2(i % 4) + 1 of row i / 4 of matrix j.
#[test]
fn ldsm_rows() {
    let mut gpu = Gpu { shared: (0..1024u32).flat_map(|h| (h as u16).to_le_bytes()).collect(), ..Default::default() };
    // matrix j, row r at shared halves 64 j + 8 r: halves numbered by their position
    let (_, l) = exec(&[0x000e680000000200_000000001014783b], !0, &mut gpu, |l| l.gpr[16] = std::array::from_fn(|i| (2 * (64 * (i / 8) + 8 * (i % 8))) as u32));
    for i in 0..32 {
        for j in 0..4 {
            let first = (64 * j + 8 * (i / 4) + 2 * (i % 4)) as u32;
            assert_eq!(l.gpr[20 + j][i], first | (first + 1) << 16, "lane {i} matrix {j}");
        }
    }
}

/// CALL.ABS.NOINC 0x201739700 (R36.3's JIT calls its routine after the kernel so; the kernel is at
/// 0x201738900): the routine at +0xe00 runs and returns.
#[test]
fn absolute_call() {
    // 0x000: CALL.ABS.NOINC 0x201739700; 0x010: EXIT; 0xe00: IADD3 R2, R2, 0x1, RZ; RET.REL.NODEC R14
    let mut words = vec![0u64; 0xe20 / 8];
    let mut put = |at: usize, w: u128| {
        words[at / 8] = w as u64;
        words[at / 8 + 1] = (w >> 64) as u64;
    };
    put(0, 0x000fea0003800002_017397000000794a);
    put(0x10, EXIT);
    put(0xe00, 0x000fe20007ffe0ff_0000000102027810);
    put(0xe10, 0x000fea0003c3ffff_ffffea800e007950);
    let p = Program::decode_sm70_based(0x2_0173_8900, 0, &mut |a| words.get(a as usize / 8).copied()).unwrap();
    let mut l = Lanes::<32>::new();
    l.start(&p, 1, 0);
    l.gpr[2] = [41; 32];
    let mut fuel = 100;
    assert_eq!(run(&p, &mut l, &mut Gpu::default(), &mut fuel), maxwell_shader::Exit::Done);
    assert_eq!(l.gpr[2][0], 42);
}

/// CUDA's stack is at the top of the local window: STL.64 [R1+0x60], R12 and LDL.64 R4, [R1+0x60]
/// (BlackScholes) with R1 at 0xfffdc0 less a frame of 0x800, with 0x800 bytes of local memory
/// in the launch.
#[test]
fn stack_at_the_top_of_the_local_window() {
    let p = program(&[0x0007e20000100a00_0000600c01007387, 0x002f620000100a00_0000600001047983]);
    let mut l = Lanes::<32>::new();
    l.set_local_size(0x800);
    l.start(&p, 3, 0);
    l.gpr[1] = [0xfffdc0 - 0x800; 32];
    l.gpr[12] = [7, 8].into_iter().chain([0; 30]).collect::<Vec<_>>().try_into().unwrap();
    l.gpr[13] = [9; 32];
    let mut fuel = 100;
    run(&p, &mut l, &mut Gpu::default(), &mut fuel);
    assert_eq!((l.gpr[4][0], l.gpr[4][1], l.gpr[5][1]), (7, 8, 9));
}

/// BRX R2 -0x10 at 0 (shfl_scan's switch, `BRX R2 -0xf30` at 0xf20, with its offset for address 0):
/// to the code address in R2, a case after an EXIT that only the jump table reaches.
#[test]
fn indirect_branch_to_a_case() {
    // 0x00: BRX R2; 0x10: EXIT; 0x20: IADD3 R2, R2, 0x1, RZ; 0x30: EXIT
    let p = program(&[0x000fea000383ffff_fffffff002007949, EXIT, 0x000fe20007ffe0ff_0000000102027810]);
    let mut l = Lanes::<32>::new();
    l.start(&p, 1, 0);
    l.gpr[2] = [0x20; 32];
    let mut fuel = 100;
    assert_eq!(run(&p, &mut l, &mut Gpu::default(), &mut fuel), maxwell_shader::Exit::Done);
    assert_eq!(l.gpr[2][0], 0x21);
}

/// LEA.HI.X R25, ~R42, R25, R43, 0x2, P2 (cuBLAS, nvdisasm): the high word of a 64-bit
/// p - (i << 2) after `LEA R24, P2, -R42, R24, 0x2`: R25 + high(~(R43:R42) << 2) + P2.
#[test]
fn lea_hi_of_a_negated_pair() {
    let (p, i) = (0x2_0000_1000u64, 0x123u64);
    let low = (p as u32).wrapping_sub((i as u32) << 2);
    // the carry of the low LEA: p_lo + ~(i << 2) + 1 carries when i << 2 <= p_lo
    let carry = ((i as u32) << 2) <= p as u32;
    let (_, l) = exec(&[0x000fe400010f152b_000000192a197211], 1, &mut Gpu::default(), |l| {
        l.gpr[25] = [(p >> 32) as u32; 32];
        l.gpr[42] = [i as u32; 32];
        l.gpr[43] = [(i >> 32) as u32; 32];
        l.pred[2] = if carry { !0 } else { 0 };
    });
    assert_eq!(low as u64 | (l.gpr[25][0] as u64) << 32, p - (i << 2));
}

/// LEPC R16 (cuBLAS, before its CALL.REL): the GPU address of the instruction.
#[test]
fn lepc_gives_the_code_address() {
    let words: Vec<u64> = [0x008fe40000000000_000000000010734eu128, EXIT].iter().flat_map(|w| [*w as u64, (*w >> 64) as u64]).collect();
    let p = Program::decode_sm70_based(0x2_0173_cf00, 0, &mut |a| words.get(a as usize / 8).copied()).unwrap();
    let mut l = Lanes::<32>::new();
    l.start(&p, 1, 0);
    let mut fuel = 10;
    run(&p, &mut l, &mut Gpu::default(), &mut fuel);
    assert_eq!((l.gpr[16][0], l.gpr[17][0]), (0x0173_cf00, 2));
}

/// ATOMS.CAS returns the old value (ATOMS.CAST.SPIN, the same opcode with bits 87..88 = 3,
/// whether it stored), and shared atomics scale their address register (.X4). Words from
/// ptxas for sm_87 (`atom.shared.cas.b32/.b64`, `atom.shared.add.u32` on `sh + 4 * tid`).
#[test]
fn shared_compare_and_swap_returns_the_old_value() {
    let mut gpu = Gpu { shared: vec![0; 256], ..Default::default() };
    for i in 0..4 {
        gpu.shared[4 * i..4 * i + 4].copy_from_slice(&(10 + i as u32).to_le_bytes());
    }
    // ATOMS.CAS R3, [R15.X4], R16, R17: lanes 0..3, word i; stores 99 where it holds 11
    let (_, l) = exec(&[0x001e280000004011_000000100f03738d], 0xf, &mut gpu, |l| {
        l.gpr[15] = std::array::from_fn(|i| i as u32);
        l.gpr[16] = [11; 32];
        l.gpr[17] = [99; 32];
    });
    assert_eq!(&l.gpr[3][..4], &[10, 11, 12, 13]);
    assert_eq!((gpu.shared_word(0), gpu.shared_word(4), gpu.shared_word(8)), (10, 99, 12));
    // ATOMS.CAS.64 R6, [R15.X4], R4, R6: lane 0 at byte 0x20 (R15 = 8)
    gpu.shared[0x20..0x28].copy_from_slice(&0x1_0000_0005u64.to_le_bytes());
    let (_, l) = exec(&[0x000f260000004406_000000040f06738d], 1, &mut gpu, |l| {
        l.gpr[15] = [8; 32];
        (l.gpr[4], l.gpr[5]) = ([5; 32], [1; 32]);
        (l.gpr[6], l.gpr[7]) = ([7; 32], [2; 32]);
    });
    assert_eq!((l.gpr[6][0], l.gpr[7][0]), (5, 1));
    assert_eq!(u64::from_le_bytes(gpu.shared[0x20..0x28].try_into().unwrap()), 0x2_0000_0007);
    // ATOMS.ADD R7, [R15.X4], R0: lane i adds 1 to word i
    let (_, l) = exec(&[0x001e280000004000_000000000f07738c], 0xf, &mut gpu, |l| {
        l.gpr[15] = std::array::from_fn(|i| i as u32);
        l.gpr[0] = [1; 32];
    });
    assert_eq!(&l.gpr[7][..4], &[10, 99, 12, 13]);
    assert_eq!((gpu.shared_word(0), gpu.shared_word(12)), (11, 14));
}

/// MATCH.ALL (bit 79 clear): the mask of the running lanes where all hold the same value, and
/// a predicate; MATCH.ANY (bit 79) the lanes equal to each. Words from ptxas for sm_87.
#[test]
fn match_all_and_any() {
    // MATCH.ALL P0, R9, R17; MATCH.ANY R8, R16; MATCH.ALL.U64 PT, R11, R4
    let code = [0x000e620000000000_00000000110973a1u128, 0x000eb000000e8000_00000000100873a1, 0x000ee200000e0200_00000000040b73a1];
    let mask = 0x0000_ff0f;
    for (same, pair_same) in [(true, false), (false, true)] {
        let (_, l) = exec(&code, mask, &mut Gpu::default(), |l| {
            l.gpr[17] = std::array::from_fn(|i| if same || i != 8 { 5 } else { 6 });
            l.gpr[16] = std::array::from_fn(|i| i as u32 % 2);
            l.gpr[4] = [3; 32];
            l.gpr[5] = std::array::from_fn(|i| if pair_same || i != 3 { 0 } else { 1 });
        });
        assert_eq!(l.gpr[9][0], if same { mask } else { 0 });
        assert_eq!(l.pred[0] & mask, if same { mask } else { 0 });
        assert_eq!(l.gpr[11][0], if pair_same { mask } else { 0 });
        assert_eq!((l.gpr[8][0], l.gpr[8][1]), (mask & 0x5555_5555, mask & 0xaaaa_aaaa));
    }
}

/// The same LEPC code at two GPU addresses (another process, or the module loaded after other
/// allocations): each gets its own address, also where the shader JIT runs it (its compiled
/// code is cached by the instruction words).
#[test]
fn lepc_at_two_code_addresses() {
    // LEPC R16; IADD3 R16, R16, 0x1, RZ; EXIT
    let words: Vec<u64> = [0x008fe40000000000_000000000010734eu128, 0x000fe20007ffe0ff_0000000110107810, EXIT]
        .iter()
        .flat_map(|w| [*w as u64, (*w >> 64) as u64])
        .collect();
    for base in [0x1_0000_1000u64, 0x1_0000_8000, 0x1_0000_1000] {
        let p = Program::decode_sm70_based(base, 0, &mut |a| words.get(a as usize / 8).copied()).unwrap();
        let mut l = Lanes::<32>::new();
        l.start(&p, !0, 0);
        let mut fuel = 10;
        run(&p, &mut l, &mut Gpu::default(), &mut fuel);
        assert_eq!((l.gpr[16][0], l.gpr[17][0]), (base as u32 + 1, (base >> 32) as u32), "code at {base:#x}");
    }
}

/// LDSM with row addresses at the top of the 32-bit range: the half there is outside shared
/// memory (zero), the one after it wraps to address 0 (no overflow).
#[test]
fn ldsm_rows_at_the_top_of_the_address_range() {
    let mut gpu = Gpu { shared: vec![0x11; 1024], ..Default::default() };
    for trans in [false, true] {
        // LDSM.16.M88.4 R20, [R16] (.TRANS: bit 78)
        let word = 0x000e680000000200_000000001014783bu128 | (trans as u128) << 78;
        let (_, l) = exec(&[word], !0, &mut gpu, |l| l.gpr[16] = [0xffff_fffe; 32]);
        // lane 0: halves at 0xffff_fffe and 0 (rows 0xffff_fffe and 0xffff_fffe with .TRANS)
        let want = if trans { 0 } else { 0x1111_0000 };
        for j in 0..4 {
            assert_eq!(l.gpr[20 + j][0], want, "trans {trans} matrix {j}");
        }
    }
}
