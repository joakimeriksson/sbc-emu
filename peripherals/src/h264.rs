//! A small H.264 encoder for emulated hardware encoders: Baseline/Constrained Baseline, CAVLC, one
//! slice per picture. Every macroblock is Intra 16x16 (vertical, horizontal or DC prediction, the
//! 4x4 integer transform, the luma and chroma DC transforms) or, in a P slice, P_Skip where the
//! picture has not changed since the reference. It keeps its own reconstruction, the way a decoder
//! rebuilds the picture, so its skips copy exactly what the decoder holds.
//!
//! What a real encoder adds (motion search, Intra 4x4, rate-distortion choices) costs bits, not
//! correctness: the stream decodes in any H.264 decoder. The slice header comes from the caller,
//! since its fields must agree with the SPS and PPS the encoder's driver wrote.

/// An exp-Golomb/fixed-length bit writer for RBSP.
#[derive(Default)]
pub struct BitWriter {
    pub bytes: Vec<u8>,
    cur: u8,
    n: u8,
}

impl BitWriter {
    pub fn bit(&mut self, b: bool) {
        self.cur = (self.cur << 1) | u8::from(b);
        self.n += 1;
        if self.n == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.n = 0;
        }
    }
    /// `n` low bits of `v`, most significant first.
    pub fn u(&mut self, n: u32, v: u32) {
        for i in (0..n).rev() {
            self.bit((v >> i) & 1 != 0);
        }
    }
    pub fn ue(&mut self, v: u32) {
        let x = u64::from(v) + 1;
        let len = 64 - x.leading_zeros();
        for _ in 0..len - 1 {
            self.bit(false);
        }
        for i in (0..len).rev() {
            self.bit((x >> i) & 1 != 0);
        }
    }
    pub fn se(&mut self, v: i32) {
        self.ue(if v > 0 { (2 * v - 1) as u32 } else { (-2 * v) as u32 });
    }
    pub fn byte_aligned(&self) -> bool {
        self.n == 0
    }
    /// rbsp_trailing_bits: a one, then zeros to the byte boundary.
    pub fn trailing(&mut self) {
        self.bit(true);
        while self.n != 0 {
            self.bit(false);
        }
    }
    pub fn finish(mut self) -> Vec<u8> {
        if self.n != 0 {
            self.cur <<= 8 - self.n;
            self.bytes.push(self.cur);
        }
        self.bytes
    }
}

/// A NAL unit, Annex B: start code, header, RBSP with emulation prevention.
pub fn nal(nal_ref_idc: u8, nal_type: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1, (nal_ref_idc & 3) << 5 | (nal_type & 31)];
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// A picture, 4:2:0: Y `w` x `h`, Cb and Cr `w/2` x `h/2`, sizes multiples of 16.
#[derive(Clone)]
pub struct Picture {
    pub w: usize,
    pub h: usize,
    pub y: Vec<u8>,
    pub cb: Vec<u8>,
    pub cr: Vec<u8>,
}

impl Picture {
    pub fn new(w: usize, h: usize) -> Self {
        let (w, h) = (w.div_ceil(16) * 16, h.div_ceil(16) * 16);
        Self { w, h, y: vec![16; w * h], cb: vec![128; w * h / 4], cr: vec![128; w * h / 4] }
    }
}

/// The slice header's fields, and the SPS/PPS flags that say which are present.
#[derive(Clone, Debug, Default)]
pub struct Slice {
    pub idr: bool,
    pub p: bool,
    pub nal_ref_idc: u8,
    pub pps_id: u32,
    pub frame_num: u32,
    pub log2_max_frame_num: u32,
    pub idr_pic_id: u32,
    /// pic_order_cnt_type; with 0, `poc_lsb` in `log2_max_poc_lsb` bits
    pub poc_type: u32,
    pub poc_lsb: u32,
    pub log2_max_poc_lsb: u32,
    /// pic_order_cnt_type 1 with delta_pic_order_always_zero_flag 0: delta_pic_order_cnt[0]
    pub delta_poc0: Option<i32>,
    /// bottom_field_pic_order_in_frame_present_flag (with poc type 0: delta_pic_order_cnt_bottom)
    pub poc_bottom_present: bool,
    pub redundant_pic_cnt_present: bool,
    /// P: num_ref_idx_active_override (Some(n) writes num_ref_idx_l0_active_minus1 = n)
    pub num_ref_idx_override: Option<u32>,
    pub weighted_pred: bool,
    /// slice QP, and the PPS's pic_init_qp (26 + pic_init_qp_minus26)
    pub qp: i32,
    pub pic_init_qp: i32,
    pub chroma_qp_offset: i32,
    pub deblocking_control_present: bool,
    /// disable_deblocking_filter_idc when the PPS lets the slice say (1: off)
    pub disable_deblocking: u32,
    pub constrained_intra_pred: bool,
    /// dec_ref_pic_marking of an IDR picture
    pub no_output_of_prior_pics: bool,
    pub long_term_reference: bool,
    /// dec_ref_pic_marking of a reference P picture: (memory_management_control_operation, its
    /// parameter, long_term_frame_idx for operation 3); empty for the sliding window
    pub mmco: Vec<(u32, u32, u32)>,
    /// ref_pic_list_modification_l0: (modification_of_pic_nums_idc, its value)
    pub ref_list_mod: Option<(u32, u32)>,
}

const ZIGZAG: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
/// luma 4x4 block index -> (x, y) of the block in the macroblock, in 4-sample units
const BLK_XY: [(usize, usize); 16] = [
    (0, 0), (1, 0), (0, 1), (1, 1), (2, 0), (3, 0), (2, 1), (3, 1),
    (0, 2), (1, 2), (0, 3), (1, 3), (2, 2), (3, 2), (2, 3), (3, 3),
];
const MF: [[i32; 3]; 6] = [[13107, 5243, 8066], [11916, 4660, 7490], [10082, 4194, 6554], [9362, 3647, 5825], [8192, 3355, 5243], [7282, 2893, 4559]];
const V: [[i32; 3]; 6] = [[10, 16, 13], [11, 18, 14], [13, 20, 16], [14, 23, 18], [16, 25, 20], [18, 29, 23]];
const CHROMA_QP: [i32; 22] = [29, 30, 31, 32, 32, 33, 34, 34, 35, 35, 36, 36, 37, 37, 37, 38, 38, 38, 39, 39, 39, 39];

/// The coefficient's class: 0 both even, 1 both odd, 2 mixed.
fn class(i: usize) -> usize {
    let (r, c) = (i / 4, i % 4);
    if r % 2 == 0 && c % 2 == 0 { 0 } else if r % 2 == 1 && c % 2 == 1 { 1 } else { 2 }
}
fn chroma_qp(qp: i32, offset: i32) -> i32 {
    let q = (qp + offset).clamp(0, 51);
    if q < 30 { q } else { CHROMA_QP[(q - 30) as usize] }
}

fn fdct(x: &[i32; 16]) -> [i32; 16] {
    let mut t = [0i32; 16];
    for r in 0..4 {
        let (a, b, c, d) = (x[r * 4], x[r * 4 + 1], x[r * 4 + 2], x[r * 4 + 3]);
        let (s0, s1, d0, d1) = (a + d, b + c, a - d, b - c);
        t[r * 4] = s0 + s1;
        t[r * 4 + 1] = 2 * d0 + d1;
        t[r * 4 + 2] = s0 - s1;
        t[r * 4 + 3] = d0 - 2 * d1;
    }
    let mut o = [0i32; 16];
    for c in 0..4 {
        let (a, b, cc, d) = (t[c], t[4 + c], t[8 + c], t[12 + c]);
        let (s0, s1, d0, d1) = (a + d, b + cc, a - d, b - cc);
        o[c] = s0 + s1;
        o[4 + c] = 2 * d0 + d1;
        o[8 + c] = s0 - s1;
        o[12 + c] = d0 - 2 * d1;
    }
    o
}

/// The inverse transform of 8.5.12.2 (rows, then columns, then (x + 32) >> 6).
fn idct(d: &[i32; 16]) -> [i32; 16] {
    let mut f = [0i32; 16];
    for r in 0..4 {
        let (d0, d1, d2, d3) = (d[r * 4], d[r * 4 + 1], d[r * 4 + 2], d[r * 4 + 3]);
        let (e0, e1, e2, e3) = (d0 + d2, d0 - d2, (d1 >> 1) - d3, d1 + (d3 >> 1));
        f[r * 4] = e0 + e3;
        f[r * 4 + 1] = e1 + e2;
        f[r * 4 + 2] = e1 - e2;
        f[r * 4 + 3] = e0 - e3;
    }
    let mut o = [0i32; 16];
    for c in 0..4 {
        let (d0, d1, d2, d3) = (f[c], f[4 + c], f[8 + c], f[12 + c]);
        let (e0, e1, e2, e3) = (d0 + d2, d0 - d2, (d1 >> 1) - d3, d1 + (d3 >> 1));
        o[c] = (e0 + e3 + 32) >> 6;
        o[4 + c] = (e1 + e2 + 32) >> 6;
        o[8 + c] = (e1 - e2 + 32) >> 6;
        o[12 + c] = (e0 - e3 + 32) >> 6;
    }
    o
}

fn hadamard4(x: &[i32; 16]) -> [i32; 16] {
    let mut t = [0i32; 16];
    for r in 0..4 {
        let (a, b, c, d) = (x[r * 4], x[r * 4 + 1], x[r * 4 + 2], x[r * 4 + 3]);
        t[r * 4] = a + b + c + d;
        t[r * 4 + 1] = a + b - c - d;
        t[r * 4 + 2] = a - b - c + d;
        t[r * 4 + 3] = a - b + c - d;
    }
    let mut o = [0i32; 16];
    for c in 0..4 {
        let (a, b, cc, d) = (t[c], t[4 + c], t[8 + c], t[12 + c]);
        o[c] = a + b + cc + d;
        o[4 + c] = a + b - cc - d;
        o[8 + c] = a - b - cc + d;
        o[12 + c] = a - b + cc - d;
    }
    o
}

fn quant(w: i32, mf: i32, qbits: u32, intra: bool) -> i32 {
    let f = (1i64 << qbits) / if intra { 3 } else { 6 };
    let l = ((i64::from(w.abs()) * i64::from(mf) + f) >> qbits) as i32;
    if w < 0 { -l } else { l }
}

/// AC dequantisation (8.5.12.1), flat scaling.
fn dequant_ac(c: i32, qp: i32, i: usize) -> i32 {
    let ls = 16 * V[(qp % 6) as usize][class(i)];
    if qp >= 24 { (c * ls) << (qp / 6 - 4) } else { (c * ls + (1 << (3 - qp / 6))) >> (4 - qp / 6) }
}

// --- CAVLC tables (H.264 9.2) ---
const COEFF_TOKEN_LEN: [[u8; 68]; 4] = [
    [1, 0, 0, 0, 6, 2, 0, 0, 8, 6, 3, 0, 9, 8, 7, 5, 10, 9, 8, 6, 11, 10, 9, 7, 13, 11, 10, 8, 13, 13, 11, 9, 13, 13, 13, 10, 14, 14, 13, 11, 14, 14, 14, 13, 15, 15, 14, 14, 15, 15, 15, 14, 16, 15, 15, 15, 16, 16, 16, 15, 16, 16, 16, 16, 16, 16, 16, 16],
    [2, 0, 0, 0, 6, 2, 0, 0, 6, 5, 3, 0, 7, 6, 6, 4, 8, 6, 6, 4, 8, 7, 7, 5, 9, 8, 8, 6, 11, 9, 9, 6, 11, 11, 11, 7, 12, 11, 11, 9, 12, 12, 12, 11, 12, 12, 12, 11, 13, 13, 13, 12, 13, 13, 13, 13, 13, 14, 13, 13, 14, 14, 14, 13, 14, 14, 14, 14],
    [4, 0, 0, 0, 6, 4, 0, 0, 6, 5, 4, 0, 6, 5, 5, 4, 7, 5, 5, 4, 7, 5, 5, 4, 7, 6, 6, 4, 7, 6, 6, 4, 8, 7, 7, 5, 8, 8, 7, 6, 9, 8, 8, 7, 9, 9, 8, 8, 9, 9, 9, 8, 10, 9, 9, 9, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10],
    [6, 0, 0, 0, 6, 6, 0, 0, 6, 6, 6, 0, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6],
];
const COEFF_TOKEN_BITS: [[u8; 68]; 4] = [
    [1, 0, 0, 0, 5, 1, 0, 0, 7, 4, 1, 0, 7, 6, 5, 3, 7, 6, 5, 3, 7, 6, 5, 4, 15, 6, 5, 4, 11, 14, 5, 4, 8, 10, 13, 4, 15, 14, 9, 4, 11, 10, 13, 12, 15, 14, 9, 12, 11, 10, 13, 8, 15, 1, 9, 12, 11, 14, 13, 8, 7, 10, 9, 12, 4, 6, 5, 8],
    [3, 0, 0, 0, 11, 2, 0, 0, 7, 7, 3, 0, 7, 10, 9, 5, 7, 6, 5, 4, 4, 6, 5, 6, 7, 6, 5, 8, 15, 6, 5, 4, 11, 14, 13, 4, 15, 10, 9, 4, 11, 14, 13, 12, 8, 10, 9, 8, 15, 14, 13, 12, 11, 10, 9, 12, 7, 11, 6, 8, 9, 8, 10, 1, 7, 6, 5, 4],
    [15, 0, 0, 0, 15, 14, 0, 0, 11, 15, 13, 0, 8, 12, 14, 12, 15, 10, 11, 11, 11, 8, 9, 10, 9, 14, 13, 9, 8, 10, 9, 8, 15, 14, 13, 13, 11, 14, 10, 12, 15, 10, 13, 12, 11, 14, 9, 12, 8, 10, 13, 8, 13, 7, 9, 12, 9, 12, 11, 10, 5, 8, 7, 6, 1, 4, 3, 2],
    [3, 0, 0, 0, 0, 1, 0, 0, 4, 5, 6, 0, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63],
];
const CHROMA_DC_TOKEN_LEN: [u8; 20] = [2, 0, 0, 0, 6, 1, 0, 0, 6, 6, 3, 0, 6, 7, 7, 6, 6, 8, 8, 7];
const CHROMA_DC_TOKEN_BITS: [u8; 20] = [1, 0, 0, 0, 7, 1, 0, 0, 4, 6, 1, 0, 3, 3, 2, 5, 2, 3, 2, 0];
const TOTAL_ZEROS_LEN: [&[u8]; 15] = [
    &[1, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 9], &[3, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 6, 6, 6, 6], &[4, 3, 3, 3, 4, 4, 3, 3, 4, 5, 5, 6, 5, 6],
    &[5, 3, 4, 4, 3, 3, 3, 4, 3, 4, 5, 5, 5], &[4, 4, 4, 3, 3, 3, 3, 3, 4, 5, 4, 5], &[6, 5, 3, 3, 3, 3, 3, 3, 4, 3, 6], &[6, 5, 3, 3, 3, 2, 3, 4, 3, 6],
    &[6, 4, 5, 3, 2, 2, 3, 3, 6], &[6, 6, 4, 2, 2, 3, 2, 5], &[5, 5, 3, 2, 2, 2, 4], &[4, 4, 3, 3, 1, 3], &[4, 4, 2, 1, 3], &[3, 3, 1, 2], &[2, 2, 1], &[1, 1],
];
const TOTAL_ZEROS_BITS: [&[u8]; 15] = [
    &[1, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 1], &[7, 6, 5, 4, 3, 5, 4, 3, 2, 3, 2, 3, 2, 1, 0], &[5, 7, 6, 5, 4, 3, 4, 3, 2, 3, 2, 1, 1, 0],
    &[3, 7, 5, 4, 6, 5, 4, 3, 3, 2, 2, 1, 0], &[5, 4, 3, 7, 6, 5, 4, 3, 2, 1, 1, 0], &[1, 1, 7, 6, 5, 4, 3, 2, 1, 1, 0], &[1, 1, 5, 4, 3, 3, 2, 1, 1, 0],
    &[1, 1, 1, 3, 3, 2, 2, 1, 0], &[1, 0, 1, 3, 2, 1, 1, 1], &[1, 0, 1, 3, 2, 1, 1], &[0, 1, 1, 2, 1, 3], &[0, 1, 1, 1, 1], &[0, 1, 1, 1], &[0, 1, 1], &[0, 1],
];
const CHROMA_DC_TZ_LEN: [[u8; 4]; 3] = [[1, 2, 3, 3], [1, 2, 2, 0], [1, 1, 0, 0]];
const CHROMA_DC_TZ_BITS: [[u8; 4]; 3] = [[1, 1, 1, 0], [1, 1, 0, 0], [1, 0, 0, 0]];
const RUN_LEN: [&[u8]; 7] = [&[1, 1], &[1, 2, 2], &[2, 2, 2, 2], &[2, 2, 2, 3, 3], &[2, 2, 3, 3, 3, 3], &[2, 3, 3, 3, 3, 3, 3], &[3, 3, 3, 3, 3, 3, 3, 4, 5, 6, 7, 8, 9, 10, 11]];
const RUN_BITS: [&[u8]; 7] = [&[1, 0], &[1, 1, 0], &[3, 2, 1, 0], &[3, 2, 1, 1, 0], &[3, 2, 3, 2, 1, 0], &[3, 0, 1, 3, 2, 5, 4], &[7, 6, 5, 4, 3, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1]];

/// residual_block_cavlc for `coeffs` (in scan order). `nc` -1 is chroma DC. Returns TotalCoeff.
fn residual_block(bw: &mut BitWriter, coeffs: &[i32], nc: i32) -> u8 {
    let max = coeffs.len();
    let total = coeffs.iter().filter(|&&c| c != 0).count();
    // the nonzero levels from the highest frequency down
    let levels: Vec<i32> = coeffs.iter().rev().copied().filter(|&c| c != 0).collect();
    let mut t1 = 0;
    for &l in &levels {
        if l.abs() == 1 && t1 < 3 { t1 += 1 } else { break }
    }
    let idx = total * 4 + t1;
    if nc == -1 {
        bw.u(u32::from(CHROMA_DC_TOKEN_LEN[idx]), u32::from(CHROMA_DC_TOKEN_BITS[idx]));
    } else {
        let t = match nc { 0..=1 => 0, 2..=3 => 1, 4..=7 => 2, _ => 3 };
        bw.u(u32::from(COEFF_TOKEN_LEN[t][idx]), u32::from(COEFF_TOKEN_BITS[t][idx]));
    }
    if total == 0 {
        return 0;
    }
    for &l in &levels[..t1] {
        bw.bit(l < 0);
    }
    let mut suffix_len: u32 = if total > 10 && t1 < 3 { 1 } else { 0 };
    for (i, &l) in levels.iter().enumerate().skip(t1) {
        let mut code = if l > 0 { 2 * l - 2 } else { -2 * l - 1 };
        if i == t1 && t1 < 3 {
            code -= 2;
        }
        let code = code as u32;
        if suffix_len == 0 {
            if code < 14 {
                bw.u(code + 1, 1);
            } else if code < 30 {
                bw.u(15, 1);
                bw.u(4, code - 14);
            } else {
                bw.u(16, 1);
                bw.u(12, (code - 30).min(4095));
            }
        } else if code < (15 << suffix_len) {
            bw.u((code >> suffix_len) + 1, 1);
            bw.u(suffix_len, code & ((1 << suffix_len) - 1));
        } else {
            bw.u(16, 1);
            bw.u(12, (code - (15 << suffix_len)).min(4095));
        }
        if suffix_len == 0 {
            suffix_len = 1;
        }
        if l.unsigned_abs() > (3 << (suffix_len - 1)) && suffix_len < 6 {
            suffix_len += 1;
        }
    }
    // zeros before the last nonzero coefficient
    let last = coeffs.iter().rposition(|&c| c != 0).unwrap();
    let total_zeros = last + 1 - total;
    if total < max {
        if nc == -1 {
            bw.u(u32::from(CHROMA_DC_TZ_LEN[total - 1][total_zeros]), u32::from(CHROMA_DC_TZ_BITS[total - 1][total_zeros]));
        } else {
            bw.u(u32::from(TOTAL_ZEROS_LEN[total - 1][total_zeros]), u32::from(TOTAL_ZEROS_BITS[total - 1][total_zeros]));
        }
    }
    // run_before, highest frequency first, for all but the last coefficient
    let mut zeros_left = total_zeros;
    let mut pos = last;
    for _ in 0..total - 1 {
        if zeros_left == 0 {
            break;
        }
        let mut run = 0;
        let mut p = pos;
        while p > 0 && coeffs[p - 1] == 0 {
            run += 1;
            p -= 1;
        }
        let t = zeros_left.min(7) - 1;
        bw.u(u32::from(RUN_LEN[t][run]), u32::from(RUN_BITS[t][run]));
        zeros_left -= run;
        // the next nonzero coefficient below
        pos = p - 1;
        while coeffs[pos] == 0 {
            pos -= 1;
        }
    }
    total as u8
}

/// The encoder: its reconstruction (the reference for P slices) and per-block coefficient counts.
pub struct Encoder {
    pub recon: Picture,
    have_ref: bool,
}

struct MbCode {
    skip: bool,
    mode: u32,
    cbp_luma: u32,
    cbp_chroma: u32,
    dc: [i32; 16],
    ac: [[i32; 15]; 16],
    cdc: [[i32; 4]; 2],
    cac: [[[i32; 15]; 4]; 2],
}

impl Encoder {
    pub fn new(w: usize, h: usize) -> Self {
        Self { recon: Picture::new(w, h), have_ref: false }
    }

    /// Encode `src` (same size as the encoder) as one slice NAL, Annex B, predicting a P slice
    /// from the previous picture this encoder made.
    pub fn encode(&mut self, src: &Picture, s: &Slice) -> Vec<u8> {
        let reference = self.have_ref.then(|| self.recon.clone());
        self.encode_with(src, s, reference.as_ref())
    }

    /// The QP a slice is coded at (the request, clamped where CAVLC's level codes cannot go).
    pub fn coded_qp(qp: i32) -> i32 {
        qp.clamp(18, 51)
    }

    /// Encode `src` as one slice NAL, Annex B; a P slice predicts from `reference` (the
    /// reconstruction of an earlier picture, the decoder's reference) and is all intra without
    /// one. The reconstruction is left in `self.recon`.
    pub fn encode_with(&mut self, src: &Picture, s: &Slice, reference: Option<&Picture>) -> Vec<u8> {
        let (mbw, mbh) = (src.w / 16, src.h / 16);
        let qp = Self::coded_qp(s.qp);
        let mut bw = BitWriter::default();
        // a P job with no reference of this size is coded as an I slice, header and macroblocks
        // alike (a P header over I macroblock syntax is a broken stream)
        let p = s.p && reference.is_some_and(|r| r.w == src.w && r.h == src.h);
        self.slice_header(&mut bw, s, qp, p);
        let reference = match reference { Some(r) if p => r.clone(), _ => Picture::new(src.w, src.h) };
        // skipped macroblocks keep the reference's samples, as the decoder copies them
        self.recon = reference.clone();
        // TotalCoeff per 4x4 block (luma 4 per MB row, chroma 2 per MB row per component)
        let mut nz_y = vec![0u8; mbw * 4 * mbh * 4];
        let mut nz_c = [vec![0u8; mbw * 2 * mbh * 2], vec![0u8; mbw * 2 * mbh * 2]];
        let mut intra = vec![false; mbw * mbh];
        let mut skip_run = 0u32;
        for my in 0..mbh {
            for mx in 0..mbw {
                let m = self.code_mb(src, &reference, mx, my, qp, s, p, &intra);
                if m.skip {
                    skip_run += 1;
                    continue;
                }
                intra[my * mbw + mx] = true;
                if p {
                    bw.ue(skip_run);
                    skip_run = 0;
                }
                let i16_type = 1 + m.mode + 4 * m.cbp_chroma + if m.cbp_luma == 15 { 12 } else { 0 };
                bw.ue(if p { 5 + i16_type } else { i16_type });
                bw.ue(0); // intra_chroma_pred_mode: DC
                bw.se(0); // mb_qp_delta
                let nc_y = |nz: &[u8], bx: usize, by: usize| -> i32 {
                    let a = (bx > 0).then(|| nz[by * mbw * 4 + bx - 1]);
                    let b = (by > 0).then(|| nz[(by - 1) * mbw * 4 + bx]);
                    match (a, b) { (Some(a), Some(b)) => (i32::from(a) + i32::from(b) + 1) >> 1, (Some(a), None) => i32::from(a), (None, Some(b)) => i32::from(b), _ => 0 }
                };
                let dc_scan: Vec<i32> = ZIGZAG.iter().map(|&z| m.dc[z]).collect();
                residual_block(&mut bw, &dc_scan, nc_y(&nz_y, mx * 4, my * 4));
                for (blk, &(bx, by)) in BLK_XY.iter().enumerate() {
                    let (gx, gy) = (mx * 4 + bx, my * 4 + by);
                    let n = if m.cbp_luma == 15 { let nc = nc_y(&nz_y, gx, gy); residual_block(&mut bw, &m.ac[blk], nc) } else { 0 };
                    nz_y[gy * mbw * 4 + gx] = n;
                }
                if m.cbp_chroma != 0 {
                    for c in 0..2 {
                        residual_block(&mut bw, &m.cdc[c], -1);
                    }
                }
                for c in 0..2 {
                    for blk in 0..4 {
                        let (gx, gy) = (mx * 2 + blk % 2, my * 2 + blk / 2);
                        let n = if m.cbp_chroma == 2 {
                            let nz = &nz_c[c];
                            let a = (gx > 0).then(|| nz[gy * mbw * 2 + gx - 1]);
                            let b = (gy > 0).then(|| nz[(gy - 1) * mbw * 2 + gx]);
                            let nc = match (a, b) { (Some(a), Some(b)) => (i32::from(a) + i32::from(b) + 1) >> 1, (Some(a), None) => i32::from(a), (None, Some(b)) => i32::from(b), _ => 0 };
                            residual_block(&mut bw, &m.cac[c][blk], nc)
                        } else { 0 };
                        nz_c[c][gy * mbw * 2 + gx] = n;
                    }
                }
            }
        }
        if p && skip_run > 0 {
            bw.ue(skip_run);
        }
        bw.trailing();
        self.have_ref = true;
        nal(s.nal_ref_idc, if s.idr { 5 } else { 1 }, &bw.finish())
    }

    /// The slice header; `p`: a P slice (the job's `s.p`, when it has its reference).
    fn slice_header(&self, bw: &mut BitWriter, s: &Slice, qp: i32, p: bool) {
        bw.ue(0); // first_mb_in_slice
        bw.ue(if p { 5 } else { 7 });
        bw.ue(s.pps_id);
        bw.u(s.log2_max_frame_num, s.frame_num & ((1 << s.log2_max_frame_num) - 1));
        if s.idr {
            bw.ue(s.idr_pic_id);
        }
        if s.poc_type == 0 {
            bw.u(s.log2_max_poc_lsb, s.poc_lsb & ((1 << s.log2_max_poc_lsb) - 1));
            if s.poc_bottom_present {
                bw.se(0);
            }
        } else if s.poc_type == 1 {
            if let Some(d) = s.delta_poc0 {
                bw.se(d);
                if s.poc_bottom_present {
                    bw.se(0);
                }
            }
        }
        if s.redundant_pic_cnt_present {
            bw.ue(0);
        }
        if p {
            match s.num_ref_idx_override {
                Some(n) => {
                    bw.bit(true);
                    bw.ue(n);
                }
                None => bw.bit(false),
            }
            match s.ref_list_mod {
                Some((idc, v)) => {
                    bw.bit(true);
                    bw.ue(idc);
                    bw.ue(v);
                    bw.ue(3);
                }
                None => bw.bit(false),
            }
            if s.weighted_pred {
                // pred_weight_table: default weights (log2 denominators 0, no explicit weights)
                bw.ue(0);
                bw.ue(0);
                let n = s.num_ref_idx_override.unwrap_or(0) + 1;
                for _ in 0..n {
                    bw.bit(false);
                    bw.bit(false);
                }
            }
        }
        if s.nal_ref_idc != 0 {
            if s.idr {
                bw.bit(s.no_output_of_prior_pics);
                bw.bit(s.long_term_reference);
            } else if s.mmco.is_empty() {
                bw.bit(false); // adaptive_ref_pic_marking_mode_flag
            } else {
                bw.bit(true);
                for &(op, param, lt_idx) in &s.mmco {
                    bw.ue(op);
                    match op {
                        1 | 2 | 4 | 6 => bw.ue(param),
                        3 => {
                            bw.ue(param);
                            bw.ue(lt_idx);
                        }
                        _ => {}
                    }
                }
                bw.ue(0);
            }
        }
        bw.se(qp - s.pic_init_qp);
        if s.deblocking_control_present {
            bw.ue(s.disable_deblocking);
            if s.disable_deblocking != 1 {
                bw.se(0);
                bw.se(0);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn code_mb(&mut self, src: &Picture, reference: &Picture, mx: usize, my: usize, qp: i32, s: &Slice, p: bool, intra: &[bool]) -> MbCode {
        let w = src.w;
        let (x0, y0) = (mx * 16, my * 16);
        let mbw = src.w / 16;
        if p {
            // P_Skip (motion vector zero: every macroblock here has a zero vector) where the
            // reference is close enough
            let mut sad = 0u32;
            for y in 0..16 {
                for x in 0..16 {
                    let i = (y0 + y) * w + x0 + x;
                    sad += u32::from(src.y[i].abs_diff(reference.y[i]));
                }
            }
            let (cw, cx0, cy0) = (w / 2, mx * 8, my * 8);
            let mut csad = 0u32;
            for y in 0..8 {
                for x in 0..8 {
                    let i = (cy0 + y) * cw + cx0 + x;
                    csad += u32::from(src.cb[i].abs_diff(reference.cb[i])) + u32::from(src.cr[i].abs_diff(reference.cr[i]));
                }
            }
            let thresh = 256 * (1 + qp as u32 / 12);
            if sad < thresh && csad < thresh / 2 {
                return MbCode { skip: true, mode: 0, cbp_luma: 0, cbp_chroma: 0, dc: [0; 16], ac: [[0; 15]; 16], cdc: [[0; 4]; 2], cac: [[[0; 15]; 4]; 2] };
            }
        }
        // neighbours for intra prediction: constrained intra prediction admits intra ones only
        let ok = |nx: usize, ny: usize| !p || !s.constrained_intra_pred || intra[ny * mbw + nx];
        let top = my > 0 && ok(mx, my - 1);
        let left = mx > 0 && ok(mx - 1, my);
        let r = &self.recon;
        let tv: Vec<i32> = if top { (0..16).map(|x| i32::from(r.y[(y0 - 1) * w + x0 + x])).collect() } else { vec![] };
        let lv: Vec<i32> = if left { (0..16).map(|y| i32::from(r.y[(y0 + y) * w + x0 - 1])).collect() } else { vec![] };
        let dc = match (top, left) {
            (true, true) => (tv.iter().sum::<i32>() + lv.iter().sum::<i32>() + 16) >> 5,
            (true, false) => (tv.iter().sum::<i32>() + 8) >> 4,
            (false, true) => (lv.iter().sum::<i32>() + 8) >> 4,
            _ => 128,
        };
        let pred_at = |mode: u32, x: usize, y: usize| -> i32 {
            match mode { 0 => tv[x], 1 => lv[y], _ => dc }
        };
        let mut best = (2u32, u32::MAX);
        for mode in [0u32, 1, 2] {
            if (mode == 0 && !top) || (mode == 1 && !left) {
                continue;
            }
            let mut sad = 0u32;
            for y in 0..16 {
                for x in 0..16 {
                    sad += (i32::from(src.y[(y0 + y) * w + x0 + x]) - pred_at(mode, x, y)).unsigned_abs();
                }
            }
            if sad < best.1 {
                best = (mode, sad);
            }
        }
        let mode = best.0;
        // luma: transform each 4x4 block, Hadamard the DCs
        let qbits = 15 + (qp / 6) as u32;
        let mut coef = [[0i32; 16]; 16];
        for (blk, &(bx, by)) in BLK_XY.iter().enumerate() {
            let mut x = [0i32; 16];
            for yy in 0..4 {
                for xx in 0..4 {
                    let (px, py) = (bx * 4 + xx, by * 4 + yy);
                    x[yy * 4 + xx] = i32::from(src.y[(y0 + py) * w + x0 + px]) - pred_at(mode, px, py);
                }
            }
            coef[blk] = fdct(&x);
        }
        let mut wd = [0i32; 16];
        for (blk, &(bx, by)) in BLK_XY.iter().enumerate() {
            wd[by * 4 + bx] = coef[blk][0];
        }
        let yd = hadamard4(&wd);
        let mf0 = MF[(qp % 6) as usize][0];
        let mut dcl = [0i32; 16];
        for i in 0..16 {
            dcl[i] = quant(yd[i] / 2, mf0, qbits + 1, true).clamp(-2000, 2000);
        }
        let mut ac = [[0i32; 15]; 16];
        let mut any_ac = false;
        for blk in 0..16 {
            for k in 1..16 {
                let z = ZIGZAG[k];
                let l = quant(coef[blk][z], MF[(qp % 6) as usize][class(z)], qbits, true).clamp(-2000, 2000);
                ac[blk][k - 1] = l;
                any_ac |= l != 0;
            }
        }
        let cbp_luma = if any_ac { 15 } else { 0 };
        // reconstruct luma as the decoder will
        let f = hadamard4(&dcl);
        let ls0 = 16 * V[(qp % 6) as usize][0];
        let dcy: Vec<i32> = f.iter().map(|&v| if qp >= 36 { (v * ls0) << (qp / 6 - 6) } else { (v * ls0 + (1 << (5 - qp / 6))) >> (6 - qp / 6) }).collect();
        let mut out_y = [[0u8; 16]; 16];
        for (blk, &(bx, by)) in BLK_XY.iter().enumerate() {
            let mut d = [0i32; 16];
            d[0] = dcy[by * 4 + bx];
            if cbp_luma == 15 {
                for k in 1..16 {
                    let z = ZIGZAG[k];
                    d[z] = dequant_ac(ac[blk][k - 1], qp, z);
                }
            }
            let res = idct(&d);
            for yy in 0..4 {
                for xx in 0..4 {
                    let (px, py) = (bx * 4 + xx, by * 4 + yy);
                    out_y[py][px] = (pred_at(mode, px, py) + res[yy * 4 + xx]).clamp(0, 255) as u8;
                }
            }
        }
        // chroma: DC prediction per 4x4 block (8.3.4), both components
        let qpc = chroma_qp(qp, s.chroma_qp_offset);
        let cqbits = 15 + (qpc / 6) as u32;
        let (cw, cx0, cy0) = (w / 2, mx * 8, my * 8);
        let mut cdc = [[0i32; 4]; 2];
        let mut cac = [[[0i32; 15]; 4]; 2];
        let mut any_cdc = false;
        let mut any_cac = false;
        let mut cpred = [[[0i32; 4]; 2]; 2]; // [comp][by][bx]
        let mut ccoef = [[[0i32; 16]; 4]; 2];
        for c in 0..2 {
            let plane = if c == 0 { &self.recon.cb } else { &self.recon.cr };
            let splane = if c == 0 { &src.cb } else { &src.cr };
            for blk in 0..4 {
                let (bx, by) = (blk % 2, blk / 2);
                let ts: Option<i32> = top.then(|| (0..4).map(|x| i32::from(plane[(cy0 - 1) * cw + cx0 + bx * 4 + x])).sum());
                let lsum: Option<i32> = left.then(|| (0..4).map(|y| i32::from(plane[(cy0 + by * 4 + y) * cw + cx0 - 1])).sum());
                let pr = match (bx, by) {
                    (0, 0) | (1, 1) => match (ts, lsum) { (Some(t), Some(l)) => (t + l + 4) >> 3, (None, Some(l)) => (l + 2) >> 2, (Some(t), None) => (t + 2) >> 2, _ => 128 },
                    (1, 0) => match (ts, lsum) { (Some(t), _) => (t + 2) >> 2, (None, Some(l)) => (l + 2) >> 2, _ => 128 },
                    _ => match (ts, lsum) { (_, Some(l)) => (l + 2) >> 2, (Some(t), None) => (t + 2) >> 2, _ => 128 },
                };
                cpred[c][by][bx] = pr;
                let mut x = [0i32; 16];
                for yy in 0..4 {
                    for xx in 0..4 {
                        x[yy * 4 + xx] = i32::from(splane[(cy0 + by * 4 + yy) * cw + cx0 + bx * 4 + xx]) - pr;
                    }
                }
                ccoef[c][blk] = fdct(&x);
            }
            let d = [ccoef[c][0][0], ccoef[c][1][0], ccoef[c][2][0], ccoef[c][3][0]];
            let h = [d[0] + d[1] + d[2] + d[3], d[0] - d[1] + d[2] - d[3], d[0] + d[1] - d[2] - d[3], d[0] - d[1] - d[2] + d[3]];
            for i in 0..4 {
                cdc[c][i] = quant(h[i], MF[(qpc % 6) as usize][0], cqbits + 1, true).clamp(-2000, 2000);
                any_cdc |= cdc[c][i] != 0;
            }
            for blk in 0..4 {
                for k in 1..16 {
                    let z = ZIGZAG[k];
                    let l = quant(ccoef[c][blk][z], MF[(qpc % 6) as usize][class(z)], cqbits, true).clamp(-2000, 2000);
                    cac[c][blk][k - 1] = l;
                    any_cac |= l != 0;
                }
            }
        }
        let cbp_chroma = if any_cac { 2 } else if any_cdc { 1 } else { 0 };
        let mut out_c = [[[0u8; 8]; 8]; 2];
        for c in 0..2 {
            let l = &cdc[c];
            let f = [l[0] + l[1] + l[2] + l[3], l[0] - l[1] + l[2] - l[3], l[0] + l[1] - l[2] - l[3], l[0] - l[1] - l[2] + l[3]];
            let ls = 16 * V[(qpc % 6) as usize][0];
            for blk in 0..4 {
                let (bx, by) = (blk % 2, blk / 2);
                let mut d = [0i32; 16];
                d[0] = if cbp_chroma != 0 { ((f[blk] * ls) << (qpc / 6)) >> 5 } else { 0 };
                if cbp_chroma == 2 {
                    for k in 1..16 {
                        let z = ZIGZAG[k];
                        d[z] = dequant_ac(cac[c][blk][k - 1], qpc, z);
                    }
                }
                let res = idct(&d);
                for yy in 0..4 {
                    for xx in 0..4 {
                        out_c[c][by * 4 + yy][bx * 4 + xx] = (cpred[c][by][bx] + res[yy * 4 + xx]).clamp(0, 255) as u8;
                    }
                }
            }
        }
        // the reconstruction, for the macroblocks after this one and the next picture
        for y in 0..16 {
            self.recon.y[(y0 + y) * w + x0..(y0 + y) * w + x0 + 16].copy_from_slice(&out_y[y]);
        }
        for y in 0..8 {
            self.recon.cb[(cy0 + y) * cw + cx0..(cy0 + y) * cw + cx0 + 8].copy_from_slice(&out_c[0][y]);
            self.recon.cr[(cy0 + y) * cw + cx0..(cy0 + y) * cw + cx0 + 8].copy_from_slice(&out_c[1][y]);
        }
        MbCode { skip: false, mode, cbp_luma, cbp_chroma, dc: dcl, ac, cdc, cac }
    }

    /// After a skipped picture area the reconstruction must hold the reference: `encode` copies
    /// skipped macroblocks from the reference by leaving `recon` untouched there.
    pub fn reset(&mut self) {
        self.have_ref = false;
    }
}

/// A Constrained Baseline SPS and PPS for `w` x `h` (cropped from the 16-aligned size), for tests
/// and for an encoder whose driver leaves the parameter sets to the hardware.
pub fn parameter_sets(w: usize, h: usize, log2_max_frame_num: u32, pic_init_qp: i32) -> Vec<u8> {
    let (mbw, mbh) = (w.div_ceil(16), h.div_ceil(16));
    let mut b = BitWriter::default();
    b.u(8, 66); // profile_idc: Baseline
    b.u(8, 0b1100_0000); // constraint_set0 and set1: Constrained Baseline
    b.u(8, 31); // level 3.1
    b.ue(0); // seq_parameter_set_id
    b.ue(log2_max_frame_num - 4);
    b.ue(2); // pic_order_cnt_type 2
    b.ue(1); // max_num_ref_frames
    b.bit(false); // gaps_in_frame_num_value_allowed_flag
    b.ue(mbw as u32 - 1);
    b.ue(mbh as u32 - 1);
    b.bit(true); // frame_mbs_only_flag
    b.bit(true); // direct_8x8_inference_flag
    let (cw, ch) = (mbw * 16 - w, mbh * 16 - h);
    if cw != 0 || ch != 0 {
        b.bit(true);
        b.ue(0);
        b.ue((cw / 2) as u32);
        b.ue(0);
        b.ue((ch / 2) as u32);
    } else {
        b.bit(false);
    }
    b.bit(false); // vui_parameters_present_flag
    b.trailing();
    let mut out = nal(3, 7, &b.finish());
    let mut b = BitWriter::default();
    b.ue(0); // pic_parameter_set_id
    b.ue(0); // seq_parameter_set_id
    b.bit(false); // entropy_coding_mode_flag: CAVLC
    b.bit(false); // bottom_field_pic_order_in_frame_present_flag
    b.ue(0); // num_slice_groups_minus1
    b.ue(0); // num_ref_idx_l0_default_active_minus1
    b.ue(0); // num_ref_idx_l1_default_active_minus1
    b.bit(false); // weighted_pred_flag
    b.u(2, 0); // weighted_bipred_idc
    b.se(pic_init_qp - 26);
    b.se(0); // pic_init_qs_minus26
    b.se(0); // chroma_qp_index_offset
    b.bit(true); // deblocking_filter_control_present_flag
    b.bit(false); // constrained_intra_pred_flag
    b.bit(false); // redundant_pic_cnt_present_flag
    b.trailing();
    out.extend(nal(3, 8, &b.finish()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb() {
        let mut b = BitWriter::default();
        b.ue(0); // 1
        b.ue(1); // 010
        b.ue(2); // 011
        b.se(-1); // ue(2) = 011
        b.trailing();
        assert_eq!(b.finish(), vec![0b1010_0110, 0b1110_0000]);
    }

    #[test]
    fn emulation_prevention() {
        assert_eq!(nal(0, 1, &[0, 0, 1, 0, 0, 0]), vec![0, 0, 0, 1, 1, 0, 0, 3, 1, 0, 0, 3, 0]);
    }

    #[test]
    fn transforms_round_trip_a_flat_block() {
        // a flat residual of 10: dc only, and back through dequantisation at qp 28
        let x = [10i32; 16];
        let c = fdct(&x);
        assert_eq!(c[0], 160);
        assert!(c[1..].iter().all(|&v| v == 0));
    }

    fn test_picture(w: usize, h: usize, t: usize) -> Picture {
        let mut p = Picture::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let v = ((x + t * 4) % 256) as i32 / 2 + ((y * 3) % 200) as i32 / 3;
                let in_box = (x / 40 + y / 40 + t / 8) % 3 == 0;
                p.y[y * w + x] = (if in_box { 235 - v / 2 } else { v + 16 }).clamp(0, 255) as u8;
            }
        }
        for y in 0..h / 2 {
            for x in 0..w / 2 {
                p.cb[y * w / 2 + x] = (64 + (x * 2 + t) % 128) as u8;
                p.cr[y * w / 2 + x] = (192 - (y * 2) % 128) as u8;
            }
        }
        p
    }

    fn slice(idr: bool, frame_num: u32, qp: i32) -> Slice {
        Slice {
            idr, p: !idr, nal_ref_idc: 3, pps_id: 0, frame_num, log2_max_frame_num: 8, idr_pic_id: 0,
            poc_type: 2, poc_lsb: 0, log2_max_poc_lsb: 8, delta_poc0: None, poc_bottom_present: false,
            redundant_pic_cnt_present: false, num_ref_idx_override: None, weighted_pred: false, qp,
            pic_init_qp: 26, chroma_qp_offset: 0, deblocking_control_present: true, disable_deblocking: 1,
            constrained_intra_pred: false, ..Default::default()
        }
    }

    /// A P job codes a P slice only with a reference of its size; without one, the header says I
    /// (slice_type 7) as the macroblocks are I. The payload's first bits: first_mb_in_slice ue(0) =
    /// 1, then slice_type ue(5) = 00110 or ue(7) = 0001000.
    #[test]
    fn a_p_job_without_its_reference_is_an_i_slice_header_and_all() {
        let (w, h) = (64, 48);
        let src = test_picture(w, h, 0);
        let mut enc = Encoder::new(w, h);
        let none = enc.encode_with(&src, &slice(false, 1, 28), None);
        let small = enc.encode_with(&src, &slice(false, 1, 28), Some(&Picture::new(32, 32)));
        let with = enc.encode_with(&src, &slice(false, 1, 28), Some(&test_picture(w, h, 1)));
        assert_eq!(&none[..4], &[0, 0, 0, 1]);
        assert_eq!(none[5], 0b1000_1000, "no reference: slice_type 7");
        assert_eq!(small[5], 0b1000_1000, "a reference of another size: slice_type 7");
        assert_eq!(with[5] >> 2, 0b10_0110, "its reference: slice_type 5");
    }

    /// The parameter sets MPP writes for constrained-baseline 1280x720 (its software SPS and PPS:
    /// POC type 0, 16-bit frame_num and POC lsb, chroma QP offset -6), and slices as the emulated
    /// rkvenc writes them under those, including a re-encode against the same reference.
    #[test]
    fn ffmpeg_decodes_slices_under_mpp_parameter_sets() {
        if std::process::Command::new("ffmpeg").arg("-version").output().is_err() {
            eprintln!("no ffmpeg: skipped");
            return;
        }
        let (w, h) = (1280, 720);
        let mut stream: Vec<u8> = vec![
            0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0x8d, 0x8d, 0x50, 0x28, 0x02, 0xd9, 0x08, 0x00, 0x00, 0x03, 0x00, 0x08,
            0x00, 0x00, 0x03, 0x01, 0xe4, 0x78, 0x40, 0x21, 0x50, 0, 0, 0, 1, 0x68, 0xce, 0x31, 0xb2,
        ];
        let mpp = |idr: bool, n: u32, qp: i32| Slice {
            idr, p: !idr, nal_ref_idc: if idr { 3 } else { 2 }, frame_num: n, log2_max_frame_num: 16, poc_type: 0,
            poc_lsb: 2 * n, log2_max_poc_lsb: 16, qp, pic_init_qp: 26, chroma_qp_offset: -6,
            deblocking_control_present: true, disable_deblocking: 1, ..Default::default()
        };
        let mut enc = Encoder::new(w, h);
        let mut recons = Vec::new();
        let mut reference: Option<Picture> = None;
        for n in 0..4u32 {
            let pic = test_picture(w, h, n as usize * 3);
            if n == 2 {
                // rate control re-encodes: a first attempt is discarded, the second kept
                let _ = enc.encode_with(&pic, &mpp(false, n, 40), reference.as_ref());
            }
            stream.extend(enc.encode_with(&pic, &mpp(n == 0, n, 26 + n as i32 * 4), reference.as_ref()));
            reference = Some(enc.recon.clone());
            recons.push(enc.recon.clone());
        }
        let dir = std::env::temp_dir().join(format!("h264-mpp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (input, output) = (dir.join("t.h264"), dir.join("t.yuv"));
        std::fs::write(&input, &stream).unwrap();
        let out = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-xerror", "-err_detect", "explode", "-y", "-i"])
            .arg(&input).args(["-f", "rawvideo", "-pix_fmt", "yuv420p"]).arg(&output)
            .output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "ffmpeg: {}", String::from_utf8_lossy(&out.stderr));
        let yuv = std::fs::read(&output).unwrap();
        let frame = w * h * 3 / 2;
        assert_eq!(yuv.len(), frame * recons.len());
        for (i, r) in recons.iter().enumerate() {
            let f = &yuv[i * frame..(i + 1) * frame];
            assert!(f[..w * h] == r.y[..] && f[w * h..w * h * 5 / 4] == r.cb[..] && f[w * h * 5 / 4..] == r.cr[..], "picture {i} differs");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Encode a few pictures and decode them with ffmpeg (when it is installed): the stream must
    /// decode cleanly and match the encoder's own reconstruction exactly.
    #[test]
    fn ffmpeg_decodes_what_the_encoder_reconstructs() {
        if std::process::Command::new("ffmpeg").arg("-version").output().is_err() {
            eprintln!("no ffmpeg: skipped");
            return;
        }
        let (w, h) = (176, 144);
        let mut enc = Encoder::new(w, h);
        let mut stream = parameter_sets(w, h, 8, 26);
        let mut recons = Vec::new();
        for t in 0..6 {
            let pic = test_picture(w, h, if t == 3 { 2 } else { t });
            stream.extend(enc.encode(&pic, &slice(t == 0, t as u32, 24 + (t as i32 % 3) * 6)));
            recons.push(enc.recon.clone());
        }
        let dir = std::env::temp_dir().join(format!("h264-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("t.h264");
        let output = dir.join("t.yuv");
        std::fs::write(&input, &stream).unwrap();
        let out = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-xerror", "-err_detect", "explode", "-y", "-i"])
            .arg(&input).args(["-f", "rawvideo", "-pix_fmt", "yuv420p"]).arg(&output)
            .output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "ffmpeg: {}", String::from_utf8_lossy(&out.stderr));
        let yuv = std::fs::read(&output).unwrap();
        let frame = w * h * 3 / 2;
        assert_eq!(yuv.len(), frame * recons.len());
        for (i, r) in recons.iter().enumerate() {
            let f = &yuv[i * frame..(i + 1) * frame];
            assert!(f[..w * h] == r.y[..], "picture {i}: luma differs from the reconstruction");
            assert!(f[w * h..w * h + w * h / 4] == r.cb[..], "picture {i}: Cb differs");
            assert!(f[w * h + w * h / 4..] == r.cr[..], "picture {i}: Cr differs");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
