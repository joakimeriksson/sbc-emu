//! The block JIT's WebAssembly backend (browser builds).
//!
//! A hot block becomes a tiny wasm module: `(func (param $cpu i32) (result i32))` that imports
//! the emulator's linear memory and function table. Guest registers live in the `Cpu` struct
//! in that memory, so generated code reads and writes them with plain loads and stores.
//! Integer data processing (with exact NZCV), moves, ADR, bitfield extracts, conditional selects,
//! multiply-add and all branches are generated; every other instruction calls the interpreter
//! for that one instruction (`h_step`, through the table), exactly like the native backend.
//! The page compiles the bytes synchronously (`new WebAssembly.Module` in a worker) and installs
//! the function in the table (`sbc_jit_compile`); Rust then calls it as a function pointer.
#![cfg(target_arch = "wasm32")]
use crate::cpu::{UT, UTLB_HASH};
use crate::cpu::Cpu;

#[link(wasm_import_module = "env")]
extern "C" {
    /// Provided by the page: compile a module, install its export "f" in the function table,
    /// return the table index (or -1). The page reuses slots freed by `sbc_jit_flushed`.
    fn sbc_jit_compile(ptr: *const u8, len: usize) -> i32;
    /// All compiled blocks were discarded: their table slots may be reused.
    fn sbc_jit_reset();
}

static RESETS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// table slots A64 blocks took since the last `reset` (those of a JIT dropped without a flush
/// included; the GPU shader JITs that share the table are not counted)
static SLOTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Function-table slots compiled blocks hold (see `SLOTS`).
pub(crate) fn slots() -> usize { SLOTS.load(std::sync::atomic::Ordering::Relaxed) }

/// Tell the page the compiled code is gone (called from `Jit::flush`).
pub(crate) fn reset() {
    RESETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    SLOTS.store(0, std::sync::atomic::Ordering::Relaxed);
    unsafe { sbc_jit_reset() }
}

/// How often the page has freed the JIT's table slots: the GPU's shader JIT, which puts its
/// code in the same table, compiles again after that.
pub fn resets() -> u32 { RESETS.load(std::sync::atomic::Ordering::Relaxed) }

/// Interpreter for the instruction at `pc` (called by generated code through the table), which
/// has not counted the `pending` instructions before it yet: `instret` is right while it runs and
/// when the block is left, and put back when it goes on (the block counts them all at its end).
/// 0 = continue, 1 = leave the block (pc set), 2 = trap stored in jit_trap.
unsafe extern "C" fn h_step(cpu: *mut Cpu, pc: u64, pending: u32) -> u32 {
    let cpu = &mut *cpu;
    cpu.pc = pc;
    cpu.instret += pending as u64;
    if super::jit::PROFILE.load(std::sync::atomic::Ordering::Relaxed) { super::jit::profile_fallback(cpu); }
    let bus = &mut *cpu.jit_bus.expect("bus");
    let r = cpu.exec_one(bus);
    // as the native h_step: system/branch-register instructions and device accesses stop chaining
    if super::jit::is_block_end(cpu.cur_insn) { cpu.chain_stop = true; }
    match r {
        Ok(()) => if cpu.pc == pc + 4 && !cpu.chain_stop { cpu.instret -= pending as u64 + 1; 0 } else { 1 },
        Err(t) => { cpu.jit_trap = Some(t); 2 }
    }
}

fn bits(x: u32, hi: u32, lo: u32) -> u32 { (x >> lo) & ((1u32 << (hi - lo + 1)) - 1) }
fn bit(x: u32, b: u32) -> bool { (x >> b) & 1 != 0 }

// ---------------------------------------------------------------------- wasm encoding
pub(crate) fn uleb(out: &mut Vec<u8>, mut v: u64) { loop { let b = (v & 0x7f) as u8; v >>= 7; if v == 0 { out.push(b); break; } out.push(b | 0x80); } }
fn sleb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
        out.push(if done { b } else { b | 0x80 });
        if done { break; }
    }
}

const L_CPU: u32 = 0; // param
const L_A: u32 = 1; // i64 temporaries
const L_B: u32 = 2;
const L_R: u32 = 3;
pub(crate) const L_ST: u32 = 4; // i32 temporary
pub(crate) const L_C: u32 = 5; // more i64 temporaries
pub(crate) const L_D: u32 = 6;
const L_E: u32 = 7;
const L_IDX: u32 = 8; // i32: the region's next basic block
const L_NZ: u32 = 9; // i32: NZCV
const L_FA: u32 = 10; // i64: the operands (or the result) the lazy flags come from
const L_FB: u32 = 11;
const L_IC: u32 = 12; // i64: the guest's instret (in `Cpu` only at calls and exits)
/// types of the locals above
const FIXED: [u8; 12] = [I64, I64, I64, I32, I64, I64, I64, I32, I32, I64, I64, I64];
pub(crate) const I32: u8 = 0x7f;
const I64: u8 = 0x7e;
pub(crate) const F32: u8 = 0x7d;
pub(crate) const F64: u8 = 0x7c;
pub(crate) const V128: u8 = 0x7b;

/// How a V register is held: all of it, or its low single or double.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Form { V, S, D }

/// The guest registers kept in wasm locals within one basic block. A local is read from `Cpu` at
/// its first use. A general register that changes is written to `Cpu` at once too, so nothing has
/// to be saved where a block is left or the interpreter runs an instruction (that code would be
/// at every load and store); changed V registers are written back there (`store_dirty`): FP code
/// has fewer such places and more values that are never needed. Each guest register has the same
/// local in the whole region.
#[derive(Clone, Copy, Default)]
struct XReg { local: u32, valid: bool }
#[derive(Clone, Copy, Default)]
struct VReg {
    /// locals of the three forms (0: none yet), and which hold the register's bits
    local: [u32; 3],
    valid: [bool; 3],
    /// the form that was written last: S and D mean the bits above are zero
    dirty: Option<Form>,
    /// under FPCR.FZ: the low single (double) is known not to be a denormal
    flushed: [bool; 3],
}

/// NZCV: in `Cpu`, in L_NZ, or still to be worked out from the last comparison's operands.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Flags { Mem, Local, Sub(bool), Logic(bool), F32, F64 }

/// Where a slow path's result has to be read back from `Cpu` into its local.
#[derive(Clone, Copy)]
pub(crate) enum Dst { X(u32), V(u32, Form) }

/// Which locals hold their guest register's value at some point of the region (a bit a register):
/// general registers, the three forms of the V registers, and those known to be flushed.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Valid { x: u32, v: [u32; 3], flushed: [u32; 3] }
impl Valid {
    const NONE: Valid = Valid { x: 0, v: [0; 3], flushed: [0; 3] };
    const ALL: Valid = Valid { x: !0, v: [!0; 3], flushed: [!0; 3] };
    fn and(self, o: Valid) -> Valid { Valid { x: self.x & o.x, v: std::array::from_fn(|k| self.v[k] & o.v[k]), flushed: std::array::from_fn(|k| self.flushed[k] & o.flushed[k]) } }
    /// valid either way: (at the end of a block that writes) what the block left, and of what was
    /// valid before it only registers it has not written
    fn after(self, end: &End) -> Valid {
        if end.forgot { return end.valid; }
        Valid { x: self.x | end.valid.x, v: std::array::from_fn(|k| end.valid.v[k] | self.v[k] & !end.wrote_v), flushed: std::array::from_fn(|k| end.valid.flushed[k] | self.flushed[k] & !end.wrote_v) }
    }
}
/// How a basic block compiled with nothing valid at its start ends.
#[derive(Clone, Copy)]
struct End { valid: Valid, wrote_v: u32, forgot: bool }

pub(crate) struct W { pub(crate) c: Vec<u8>, off_x: u32, off_sp_slot: u32, off_pc: u32, off_nzcv: u32, off_instret: u32, pending: u64, step_idx: u32,
           off_utlb: u32, ram: u64, off_excl: u32, el: u8, off_sp0: u32, off_tpidr: u32, off_v: u32, off_excl_addr: u32, off_daif: u32, off_irq: u32, off_fiq: u32, off_stop: u32, v81: bool, zva: bool,
           /** basic blocks of the region (start pcs; index = dispatch value) */ region: Vec<u64>,
           /** the basic block being emitted */ cur_bb: usize, off_chain_until: u32,
           /** types of all locals */ locals: Vec<u8>,
           x: [XReg; 32], v: [VReg; 32], flags: Flags, flags_dirty: bool, temps: Vec<(u8, u32, u32)>,
           /** region basic blocks that set NZCV before anything reads it */ flags_dead: Vec<u64>,
           pub(crate) fz: bool,
           /** the V registers written, and whether the interpreter ran, in this basic block */ wrote: u32, forgot: bool,
           /** (from, to): control flow inside the region */ edges: Vec<(usize, usize)> }

impl W {
    pub(crate) fn op(&mut self, b: u8) { self.c.push(b); }
    pub(crate) fn lget(&mut self, l: u32) { self.op(0x20); uleb(&mut self.c, l as u64); }
    pub(crate) fn lset(&mut self, l: u32) { self.op(0x21); uleb(&mut self.c, l as u64); }
    pub(crate) fn i64c(&mut self, v: i64) { self.op(0x42); sleb(&mut self.c, v); }
    pub(crate) fn i32c(&mut self, v: i32) { self.op(0x41); sleb(&mut self.c, v as i64); }
    fn load64(&mut self, off: u32) { self.lget(L_CPU); self.op(0x29); uleb(&mut self.c, 3); uleb(&mut self.c, off as u64); }
    /// value on the stack -> [cpu + off]; uses L_R
    fn store64(&mut self, off: u32) { self.lset(L_R); self.lget(L_CPU); self.lget(L_R); self.op(0x37); uleb(&mut self.c, 3); uleb(&mut self.c, off as u64); }
    fn load32(&mut self, off: u32) { self.lget(L_CPU); self.op(0x28); uleb(&mut self.c, 2); uleb(&mut self.c, off as u64); }

    fn local(&mut self, ty: u8) -> u32 { self.locals.push(ty); self.locals.len() as u32 }
    /// temporary `k` of a type (the same one for the whole region)
    pub(crate) fn tmp(&mut self, ty: u8, k: u32) -> u32 {
        if let Some(t) = self.temps.iter().find(|t| t.0 == ty && t.1 == k) { return t.2; }
        let l = self.local(ty);
        self.temps.push((ty, k, l));
        l
    }
    fn x_off(&self, r: u32) -> u32 { if r == 31 { self.off_sp_slot } else { self.off_x + 8 * r } }
    fn x_local(&mut self, r: u32) -> u32 {
        if self.x[r as usize].local == 0 { let l = self.local(I64); self.x[r as usize].local = l; }
        self.x[r as usize].local
    }
    /// guest register r (31 = SP or XZR)
    pub(crate) fn get_x(&mut self, r: u32, sp: bool) {
        if r == 31 && !sp { self.i64c(0); return; }
        let l = self.x_local(r);
        if !self.x[r as usize].valid { let o = self.x_off(r); self.load64(o); self.lset(l); self.x[r as usize].valid = true; }
        self.lget(l);
    }
    /// stack value -> guest register r (32-bit results are masked)
    pub(crate) fn set_x(&mut self, r: u32, sp: bool, sf: bool) {
        self.mask32(sf);
        if r == 31 && !sp { self.op(0x1a); return; }
        let l = self.x_local(r);
        self.lset(l);
        self.wrote_x(r);
    }
    /// the local of guest register r (31: SP) has a new value
    fn wrote_x(&mut self, r: u32) {
        let (l, o) = (self.x_local(r), self.x_off(r));
        self.lget(L_CPU); self.lget(l); self.op(0x37); uleb(&mut self.c, 3); uleb(&mut self.c, o as u64);
        self.x[r as usize].valid = true;
    }
    pub(crate) fn simd(&mut self, op: u32) { self.op(0xfd); uleb(&mut self.c, op as u64); }
    pub(crate) fn v128c(&mut self, v: u128) { self.simd(12); self.c.extend_from_slice(&v.to_le_bytes()); }
    pub(crate) fn f32c(&mut self, bits: u32) { self.op(0x43); self.c.extend_from_slice(&bits.to_le_bytes()); }
    pub(crate) fn f64c(&mut self, bits: u64) { self.op(0x44); self.c.extend_from_slice(&bits.to_le_bytes()); }
    pub(crate) fn v_local(&mut self, r: u32, f: Form) -> u32 {
        let k = f as usize;
        if self.v[r as usize].local[k] == 0 { let l = self.local([V128, F32, F64][k]); self.v[r as usize].local[k] = l; }
        self.v[r as usize].local[k]
    }
    /// [cpu + V register r] in form `f` onto the stack
    fn load_v(&mut self, r: u32, f: Form) {
        let off = (self.off_v + 16 * r) as u64;
        self.lget(L_CPU);
        match f { Form::V => { self.simd(0); uleb(&mut self.c, 3); } Form::S => { self.op(0x2a); uleb(&mut self.c, 2); } Form::D => { self.op(0x2b); uleb(&mut self.c, 3); } }
        uleb(&mut self.c, off);
    }
    /// V register r in form `f` onto the stack
    pub(crate) fn get_v(&mut self, r: u32, f: Form) {
        let l = self.v_local(r, f);
        let s = self.v[r as usize];
        if !s.valid[f as usize] {
            match (s.dirty, f) {
                (None, _) => self.load_v(r, f),
                // narrower: the low lanes of what is there
                (Some(Form::V), Form::S) => { self.lget(s.local[0]); self.simd(31); self.op(0); }
                (Some(Form::V), Form::D) => { self.lget(s.local[0]); self.simd(33); self.op(0); }
                (Some(Form::D), Form::S) => { self.lget(s.local[2]); self.op(0xbd); self.op(0xa7); self.op(0xbe); }
                // wider: zeros above
                (Some(Form::S), Form::D) => { self.lget(s.local[1]); self.op(0xbc); self.op(0xad); self.op(0xbf); }
                (Some(Form::S), Form::V) => { self.v128c(0); self.lget(s.local[1]); self.simd(32); self.op(0); }
                (Some(Form::D), Form::V) => { self.v128c(0); self.lget(s.local[2]); self.simd(34); self.op(0); }
                (Some(_), _) => unreachable!(),
            }
            self.lset(l);
            self.v[r as usize].valid[f as usize] = true;
            self.v[r as usize].flushed[f as usize] = false;
        }
        self.lget(l);
    }
    /// stack value -> V register r (the bits above a single or double become zero)
    pub(crate) fn set_v(&mut self, r: u32, f: Form) {
        let l = self.v_local(r, f);
        self.lset(l);
        self.wrote_v(r, f);
    }
    pub(crate) fn wrote_v(&mut self, r: u32, f: Form) {
        let v = &mut self.v[r as usize];
        (v.valid, v.flushed, v.dirty) = ([false; 3], [false; 3], Some(f));
        v.valid[f as usize] = true;
        self.wrote |= 1 << r;
    }
    pub(crate) fn set_flushed(&mut self, r: u32, f: Form) { self.v[r as usize].flushed[f as usize] = true; }
    pub(crate) fn is_flushed(&self, r: u32, f: Form) -> bool { self.v[r as usize].flushed[f as usize] }

    /// Emit the stores of everything changed; the state here stays as it is.
    fn store_dirty(&mut self) {
        for r in 0..32 {
            let v = self.v[r];
            let o = (self.off_v + 16 * r as u32) as u64;
            match v.dirty {
                None => {}
                Some(_) if v.valid[0] => { self.lget(L_CPU); self.lget(v.local[0]); self.simd(11); uleb(&mut self.c, 3); uleb(&mut self.c, o); }
                Some(f) => {
                    self.lget(L_CPU); self.lget(v.local[f as usize]);
                    if f == Form::S { self.op(0xbc); self.op(0xad); self.op(0x37); } else { self.op(0x39); }
                    uleb(&mut self.c, 3); uleb(&mut self.c, o);
                    self.lget(L_CPU); self.i64c(0); self.op(0x37); uleb(&mut self.c, 3); uleb(&mut self.c, o + 8);
                }
            }
        }
    }
    /// NZCV into `Cpu` if it is newer here (the state stays as it is).
    fn store_flags(&mut self) {
        if !self.flags_dirty { return; }
        self.lget(L_CPU); self.push_nzcv(); self.op(0x36); uleb(&mut self.c, 2); uleb(&mut self.c, self.off_nzcv as u64);
    }
    /// Write everything back, NZCV apart (`store_flags`).
    fn flush_regs(&mut self) {
        self.store_dirty();
        for v in self.v.iter_mut() { v.dirty = None; }
    }
    /// The interpreter may have changed anything: read it again.
    fn forget(&mut self) {
        for x in self.x.iter_mut() { x.valid = false; }
        for v in self.v.iter_mut() { (v.valid, v.flushed, v.dirty) = ([false; 3], [false; 3], None); }
        (self.flags, self.flags_dirty) = (Flags::Mem, false);
        self.forgot = true;
    }
    fn valid(&self) -> Valid {
        let m = |f: &dyn Fn(usize) -> bool| (0..32).filter(|&r| f(r)).fold(0u32, |m, r| m | 1 << r);
        Valid { x: m(&|r| self.x[r].valid), v: std::array::from_fn(|k| m(&|r| self.v[r].valid[k])), flushed: std::array::from_fn(|k| m(&|r| self.v[r].flushed[k])) }
    }
    /// The start of a basic block where the locals of `v` are valid.
    fn begin(&mut self, v: Valid) {
        for r in 0..32u32 {
            if v.x >> r & 1 != 0 { self.x_local(r); }
            self.x[r as usize].valid = v.x >> r & 1 != 0;
            for (k, f) in [Form::V, Form::S, Form::D].into_iter().enumerate() {
                if v.v[k] >> r & 1 != 0 { self.v_local(r, f); }
                self.v[r as usize].valid[k] = v.v[k] >> r & 1 != 0;
                self.v[r as usize].flushed[k] = (v.flushed[k] & v.v[k]) >> r & 1 != 0;
            }
            self.v[r as usize].dirty = None;
        }
        (self.flags, self.flags_dirty, self.wrote, self.forgot) = (Flags::Mem, false, 0, false);
    }
    /// The interpreter for the instruction at `pc`, on a path beside the generated code: what
    /// was changed is written back first, `dst` is read into its locals after, and nothing here
    /// remembers that the path ran (`pending` counts this instruction as done after it).
    pub(crate) fn slow_path(&mut self, pc: u64, dst: &[Dst]) {
        self.store_dirty();
        self.store_flags();
        self.call_step(pc);
        self.leave_unless_ok();
        for &d in dst {
            match d {
                Dst::X(r) => { let (l, o) = (self.x_local(r), self.x_off(r)); self.load64(o); self.lset(l); }
                Dst::V(r, f) => { let l = self.v_local(r, f); self.load_v(r, f); self.lset(l); }
            }
        }
    }
    fn add_instret(&mut self, n: i64) { self.lget(L_IC); self.i64c(n); self.op(0x7c); self.lset(L_IC); }
    fn store_instret(&mut self) { self.lget(L_CPU); self.lget(L_IC); self.op(0x37); uleb(&mut self.c, 3); uleb(&mut self.c, self.off_instret as u64); }
    fn call_step(&mut self, pc: u64) {
        self.store_instret();
        self.lget(L_CPU);
        self.i64c(pc as i64);
        self.i32c(self.pending as i32);
        self.i32c(self.step_idx as i32);
        self.op(0x11); uleb(&mut self.c, 1); self.op(0x00); // call_indirect (type 1) table 0
        self.lset(L_ST);
    }
    fn leave_unless_ok(&mut self) {
        self.lget(L_ST); self.op(0x04); self.op(0x40); // if st != 0
        self.lget(L_ST); self.i32c(2); self.op(0x46); self.op(0x0f); // return (st == 2)
        self.op(0x0b);
    }
    pub(crate) fn mask32(&mut self, sf: bool) { if !sf { self.op(0xa7); self.op(0xad); } }

    fn flush_instret(&mut self) {
        if self.pending == 0 { return; }
        self.add_instret(self.pending as i64);
        self.pending = 0;
    }
    fn set_pc(&mut self, pc: u64) { self.i64c(pc as i64); self.store64(self.off_pc); }
    fn ret(&mut self, status: i32) { self.i32c(status); self.op(0x0f); }
    /// Leave the region: everything is in `Cpu`.
    fn leave(&mut self) { self.store_instret(); self.ret(0); }
    /// Leave the basic block for constant `target` (V registers written back, instructions
    /// counted). In the region, forward: straight to it (nothing at all if it is `next`: the code
    /// that follows); backward: through the dispatch loop, while the budget lasts. `nest` =
    /// structured blocks opened since the basic block's start.
    fn exit_const(&mut self, target: u64, nest: u32, next: bool) {
        debug_assert!(self.v.iter().all(|v| v.dirty.is_none()));
        if !self.flags_dead.contains(&target) { self.store_flags(); }
        if let Some(k) = self.region.iter().position(|&s| s == target) {
            self.edges.push((self.cur_bb, k));
            if k > self.cur_bb {
                if !(next && k == self.cur_bb + 1) { self.op(0x0c); uleb(&mut self.c, (k - self.cur_bb - 1) as u64 + nest as u64); }
                return;
            }
            self.lget(L_IC); self.load64(self.off_chain_until); self.op(0x54); // i64.lt_u
            self.op(0x04); self.op(0x40);
            self.i32c(k as i32); self.lset(L_IDX);
            self.op(0x0c); uleb(&mut self.c, (self.region.len() - self.cur_bb) as u64 + nest as u64 + 1); // br loop
            self.op(0x0b);
        }
        self.set_pc(target);
        self.leave();
    }

    /// the last comparison's flags are worked out when something reads them
    pub(crate) fn lazy(&mut self, f: Flags) { (self.flags, self.flags_dirty) = (f, true); }
    /// stack value (i32) -> NZCV
    pub(crate) fn set_nzcv(&mut self) { self.lset(L_NZ); (self.flags, self.flags_dirty) = (Flags::Local, true); }
    /// NZCV onto the stack (i32)
    pub(crate) fn push_nzcv(&mut self) {
        match self.flags {
            Flags::Mem => self.load32(self.off_nzcv),
            Flags::Local => self.lget(L_NZ),
            Flags::Sub(sf) => { self.lget(L_FA); self.lget(L_FB); self.op(0x7d); self.mask32(sf); self.nzcv_of(sf, true); }
            Flags::Logic(sf) => {
                self.lget(L_FA); self.i64c(if sf { 63 } else { 31 }); self.op(0x88); self.op(0xa7); self.i32c(1); self.op(0x71); self.i32c(31); self.op(0x74);
                self.lget(L_FA); self.op(0x50); self.i32c(30); self.op(0x74); self.op(0x72);
            }
            Flags::F32 | Flags::F64 => {
                let (a, b, d) = self.fcmp_locals();
                let c = if d { 0x61 } else { 0x5b }; // eq; +1 ne, +2 lt, +3 gt, +4 le, +5 ge
                self.lget(a); self.lget(b); self.op(c + 2); self.i32c(31); self.op(0x74);
                self.lget(a); self.lget(b); self.op(c); self.i32c(30); self.op(0x74); self.op(0x72);
                self.lget(a); self.lget(b); self.op(c + 2); self.op(0x45); self.i32c(29); self.op(0x74); self.op(0x72);
                self.lget(a); self.lget(a); self.op(c + 1); self.lget(b); self.lget(b); self.op(c + 1); self.op(0x72); self.i32c(28); self.op(0x74); self.op(0x72);
            }
        }
    }
    fn fcmp_locals(&mut self) -> (u32, u32, bool) {
        let d = self.flags == Flags::F64;
        let ty = if d { F64 } else { F32 };
        (self.tmp(ty, 8), self.tmp(ty, 9), d)
    }
    /// NZCV (i32) of the add/sub of L_FA and L_FB whose (masked) result is on the stack.
    fn nzcv_of(&mut self, sf: bool, sub: bool) {
        self.lset(L_R);
        let top = if sf { 63 } else { 31 };
        // N
        self.lget(L_R); self.i64c(top); self.op(0x88); self.op(0xa7); self.i32c(31); self.op(0x74);
        // Z
        self.lget(L_R); self.op(0x50); self.i32c(30); self.op(0x74); self.op(0x72);
        // C
        if sub { self.lget(L_FA); self.lget(L_FB); self.op(0x5a); } // a >=u b
        else { self.lget(L_R); self.lget(L_FA); self.op(0x54); }   // r <u a (masked width)
        self.i32c(29); self.op(0x74); self.op(0x72);
        // V
        if sub { self.lget(L_FA); self.lget(L_FB); self.op(0x85); self.lget(L_FA); self.lget(L_R); self.op(0x85); self.op(0x83); }
        else { self.lget(L_FA); self.lget(L_R); self.op(0x85); self.lget(L_FB); self.lget(L_R); self.op(0x85); self.op(0x83); }
        self.i64c(top); self.op(0x88); self.op(0xa7); self.i32c(1); self.op(0x71); self.i32c(28); self.op(0x74); self.op(0x72);
    }
    /// The flags of L_A - L_B (or their sum): the operands are kept.
    fn flags_addsub(&mut self, sf: bool, sub: bool) {
        self.lget(L_A); self.lset(L_FA); self.lget(L_B); self.lset(L_FB);
        if sub { self.lazy(Flags::Sub(sf)); return; }
        self.lget(L_FA); self.lget(L_FB); self.op(0x7c); self.mask32(sf); self.nzcv_of(sf, false); self.set_nzcv();
    }
    /// NZ from L_R, C = V = 0 (logical with S)
    fn flags_nz(&mut self, sf: bool) { self.lget(L_R); self.lset(L_FA); self.lazy(Flags::Logic(sf)); }
    /// push the condition `cond` (i32 0/1)
    pub(crate) fn cond(&mut self, cond: u32) {
        let neg = cond & 1 == 1 && cond != 15;
        // (i64 comparison opcodes; the 32-bit forms compare the operands wrapped)
        let cmp = |w: &mut W, sf: bool, op64: u8, op32: u8| {
            w.lget(L_FA); if !sf { w.op(0xa7); }
            w.lget(L_FB); if !sf { w.op(0xa7); }
            w.op(if sf { op64 } else { op32 });
        };
        match (self.flags, cond >> 1) {
            (Flags::Sub(sf), 0) => { cmp(self, sf, if neg { 0x52 } else { 0x51 }, if neg { 0x47 } else { 0x46 }); return; }
            (Flags::Sub(sf), 1) => { cmp(self, sf, if neg { 0x54 } else { 0x5a }, if neg { 0x49 } else { 0x4f }); return; }
            (Flags::Sub(sf), 4) => { cmp(self, sf, if neg { 0x58 } else { 0x56 }, if neg { 0x4d } else { 0x4b }); return; }
            (Flags::Sub(sf), 5) => { cmp(self, sf, if neg { 0x53 } else { 0x59 }, if neg { 0x48 } else { 0x4e }); return; }
            (Flags::Sub(sf), 6) => { cmp(self, sf, if neg { 0x57 } else { 0x55 }, if neg { 0x4c } else { 0x4a }); return; }
            (Flags::Logic(_), 0) => { self.lget(L_FA); self.op(0x50); if neg { self.op(0x45); } return; }
            (Flags::F32 | Flags::F64, k) if k < 7 => {
                let (a, b, d) = self.fcmp_locals();
                let c = if d { 0x61 } else { 0x5b };
                // with NaNs unordered: C is "not less", HI "not less or equal"
                let (op, not) = match k { 0 => (c, false), 1 => (c + 2, true), 2 => (c + 2, false), 4 => (c + 4, true), 5 => (c + 5, false), 6 => (c + 3, false),
                    _ => { self.lget(a); self.lget(a); self.op(c + 1); self.lget(b); self.lget(b); self.op(c + 1); self.op(0x72); if neg { self.op(0x45); } return; } };
                self.lget(a); self.lget(b); self.op(op);
                if not != neg { self.op(0x45); }
                return;
            }
            (_, 7) => { self.i32c(1); return; }
            _ => {}
        }
        if self.flags != Flags::Local {
            self.push_nzcv(); self.lset(L_NZ);
            self.flags = Flags::Local; // as dirty as it was
        }
        let f = |w: &mut W, sh: i32| { w.lget(L_NZ); w.i32c(sh); w.op(0x76); w.i32c(1); w.op(0x71); };
        match cond >> 1 {
            0 => f(self, 30),
            1 => f(self, 29),
            2 => f(self, 31),
            3 => f(self, 28),
            4 => { f(self, 29); f(self, 30); self.op(0x45); self.op(0x71); }
            5 => { f(self, 31); f(self, 28); self.op(0x46); }
            _ => { f(self, 31); f(self, 28); self.op(0x46); f(self, 30); self.op(0x45); self.op(0x71); }
        }
        if neg { self.op(0x45); }
    }
    /// shift the value on the stack: type, amount, width
    fn shift(&mut self, ty: u32, amt: u32, sf: bool) {
        if amt == 0 { return; }
        if !sf {
            match ty {
                0 => { self.i64c(amt as i64); self.op(0x86); }
                1 => { self.i64c(amt as i64); self.op(0x88); }
                2 => { self.op(0xa7); self.i32c(amt as i32); self.op(0x75); self.op(0xad); }
                _ => { self.op(0xa7); self.i32c(amt as i32); self.op(0x78); self.op(0xad); }
            }
        } else {
            self.i64c(amt as i64);
            self.op(match ty { 0 => 0x86, 1 => 0x88, 2 => 0x87, _ => 0x8a });
        }
    }
}

impl W {
    /// Read the locals of `v` from `Cpu`, before the dispatch loop.
    fn preload(&mut self, v: Valid) {
        for r in 0..32u32 {
            if v.x >> r & 1 != 0 { let (l, o) = (self.x_local(r), self.x_off(r)); self.load64(o); self.lset(l); }
            for (k, f) in [Form::V, Form::S, Form::D].into_iter().enumerate() {
                if v.v[k] >> r & 1 != 0 { let l = self.v_local(r, f); self.load_v(r, f); self.lset(l); }
            }
        }
    }
}

impl Cpu {
    #[inline(never)]
    pub(crate) fn compile_wasm(&mut self, pa: u64) -> Option<crate::jit::BlockFn> {
        if self.ram.is_null() { return None; }
        let sp_slot = std::mem::offset_of!(Cpu, sp) + 8 * if self.spsel { self.el as usize } else { 0 };
        let new = |region: &[u64], dead: &[u64]| W {
            c: Vec::with_capacity(1024),
            off_x: std::mem::offset_of!(Cpu, x) as u32,
            off_sp_slot: sp_slot as u32,
            off_pc: std::mem::offset_of!(Cpu, pc) as u32,
            off_nzcv: std::mem::offset_of!(Cpu, nzcv) as u32,
            off_instret: std::mem::offset_of!(Cpu, instret) as u32,
            pending: 0,
            step_idx: h_step as *const () as usize as u32,
            off_utlb: std::mem::offset_of!(Cpu, utlb) as u32,
            ram: self.ram as usize as u64,
            off_excl: std::mem::offset_of!(Cpu, excl_armed) as u32,
            el: self.el,
            off_sp0: std::mem::offset_of!(Cpu, sp) as u32,
            off_tpidr: (std::mem::offset_of!(Cpu, sys) + std::mem::offset_of!(crate::sysreg::SysRegs, tpidr)) as u32,
            region: region.to_vec(),
            cur_bb: 0,
            off_chain_until: std::mem::offset_of!(Cpu, chain_until) as u32,
            off_v: std::mem::offset_of!(Cpu, v) as u32,
            off_excl_addr: std::mem::offset_of!(Cpu, excl_addr) as u32,
            off_daif: std::mem::offset_of!(Cpu, daif) as u32,
            off_irq: std::mem::offset_of!(Cpu, irq) as u32,
            off_fiq: std::mem::offset_of!(Cpu, fiq) as u32,
            off_stop: std::mem::offset_of!(Cpu, chain_stop) as u32,
            v81: self.profile.v81_atomics,
            zva: self.el != 0 || !self.el0_zva_prohibited(),
            locals: FIXED.to_vec(), x: Default::default(), v: Default::default(), flags: Flags::Mem, flags_dirty: false, temps: Vec::new(), flags_dead: dead.to_vec(),
            fz: self.fpcr >> 24 & 1 != 0, wrote: 0, forgot: false, edges: Vec::new(),
        };
        let vec = (self.sys.cpacr_el1 >> 20) & 3 == 3;
        let fp = vec && self.wasm_fp_mode() != 0;
        let verify = self.jit.as_ref().is_some_and(|j| j.verify);
        // ---- the region: basic blocks reachable through constant branches on this page
        let page = self.pc & !0xfff;
        let pa_page = pa & !0xfff;
        let word = |cpu: &Cpu, pc: u64| -> Option<u32> {
            let a = pa_page | (pc & 0xfff);
            // SAFETY: inside guest RAM (checked)
            (a + 4 <= cpu.ram_len).then(|| unsafe { (cpu.ram.add(a as usize) as *const u32).read_unaligned() })
        };
        let mut bbs: Vec<u64> = vec![self.pc];
        let mut q = 0;
        while q < bbs.len() {
            let mut pc = bbs[q];
            q += 1;
            for _ in 0..64 {
                let Some(i) = word(self, pc) else { break };
                if let Some(ts) = const_targets(i, pc) {
                    for t in ts { if t & !0xfff == page && bbs.len() < MAX_BBS && !bbs.contains(&t) { bbs.push(t); } }
                    break;
                }
                if super::jit::is_block_end(i) { break; }
                pc += 4;
                if pc & 0xfff == 0 { break; }
            }
        }
        // in address order: a block that runs into the next one's start goes on there
        bbs.sort_unstable();
        let n = bbs.len();
        let entry = bbs.iter().position(|&b| b == self.pc).expect("the entry is a block");
        let mut dead = Vec::new();
        if !verify {
            // where a branch may go (in the region, and the pages' other targets it leaves for)
            let mut targets = bbs.clone();
            for &start in &bbs {
                let mut pc = start;
                for _ in 0..64 {
                    let Some(i) = word(self, pc) else { break };
                    if let Some(ts) = const_targets(i, pc) { targets.extend(ts.into_iter().filter(|t| t & !0xfff == page)); break; }
                    if super::jit::is_block_end(i) { break; }
                    pc += 4;
                    if pc & 0xfff == 0 { break; }
                }
            }
            targets.sort_unstable();
            targets.dedup();
            dead = targets.into_iter().filter(|&t| flags_dead(&|pc| if pc & !0xfff == page { word(self, pc) } else { None }, t, 3)).collect();
        }
        // Twice: first with nothing assumed about the locals at the start of a block, to see what
        // each leaves valid; then with what every way into a block leaves. The region's entry
        // counts as a way that loads what the loops back to it need (before the dispatch).
        let mut starts = vec![Valid::NONE; n];
        let mut module = Vec::new();
        for pass in 0..2 {
        let mut w = new(&bbs, &dead);
        let mut ends: Vec<End> = Vec::with_capacity(n);
        w.load64(w.off_instret); w.lset(L_IC);
        if entry != 0 { w.i32c(entry as i32); w.lset(L_IDX); }
        w.preload(starts[entry]);
        w.op(0x03); w.op(0x40); // loop: the dispatch
        for _ in 0..=n { w.op(0x02); w.op(0x40); } // $exit, then one block per basic block
        w.lget(L_IDX); w.op(0x0e); uleb(&mut w.c, n as u64);
        for j in 0..n { uleb(&mut w.c, j as u64); }
        uleb(&mut w.c, n as u64); // default: $exit
        for (k, &start) in bbs.iter().enumerate() {
        w.op(0x0b); // end of the basic block's label: its code follows
        w.cur_bb = k;
        w.begin(starts[k]);
        let mut pc = start;
        let mut a = pa_page | (start & 0xfff);
        let mut ended = false;
        for _ in 0..64 {
            if a + 4 > self.ram_len { break; }
            // SAFETY: inside guest RAM (checked)
            let i = unsafe { (self.ram.add(a as usize) as *const u32).read_unaligned() };
            if self.wasm_native(&mut w, i, pc) {
                w.pending += 1;
            } else if vec && super::jit_wasm_fp::simd(&mut w, i, pc, fp) {
                w.pending += 1;
            } else if wasm_ldst(&mut w, i, pc, verify, vec) {
                // load/store with an inline micro-TLB fast path
                w.pending += 1;
            } else if let Some(end) = self.wasm_branch(&mut w, i, pc) {
                if end { ended = true; break; }
            } else {
                // interpret this instruction
                w.flush_regs();
                w.store_flags();
                w.call_step(pc);
                w.forget();
                if super::jit::is_block_end(i) {
                    // 2 -> trap (1), otherwise leave (0); the helper has counted
                    w.pending = 0;
                    w.lget(L_ST); w.i32c(2); w.op(0x46); w.op(0x0f); // return (st == 2)
                    ended = true;
                    break;
                }
                w.leave_unless_ok();
                w.pending += 1;
            }
            pc += 4;
            a += 4;
            if a & 0xfff == 0 || bbs.get(k + 1) == Some(&pc) { break; }
        }
        if !ended {
            w.flush_regs();
            w.flush_instret();
            w.exit_const(pc, 0, true);
        }
        ends.push(End { valid: w.valid(), wrote_v: w.wrote, forgot: w.forgot });
        }
        w.op(0x0b); // end of $exit (not reached: every basic block ends in a branch or return)
        w.leave();
        w.op(0x0b); // end of the loop
        w.op(0x00); // unreachable
        w.op(0x0b); // end of function
        if pass == 0 {
            // the greatest solution of: a block starts with what all ways into it have
            starts = vec![Valid::ALL; n];
            loop {
                let mut to = vec![Valid::ALL; n];
                for &(from, k) in &w.edges { to[k] = to[k].and(starts[from].after(&ends[from])); }
                // (no way in but the region's entry, or none)
                for (k, v) in to.iter_mut().enumerate() { if !w.edges.iter().any(|e| e.1 == k) { *v = Valid::NONE; } }
                to[entry].flushed = [0; 3]; // read from `Cpu` on entry
                if to == starts { break; }
                starts = to;
            }
            continue;
        }
        module = assemble(&w.c, &w.locals);
        }
        // SAFETY: the import writes nothing; it reads `len` bytes of the module
        let idx = unsafe { sbc_jit_compile(module.as_ptr(), module.len()) };
        if idx < 0 { return None; }
        SLOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // SAFETY: a wasm function pointer is its table index; the page installed a function of
        // type (i32) -> i32 there, which is the BlockFn ABI
        Some(unsafe { std::mem::transmute::<usize, crate::jit::BlockFn>(idx as usize) })
    }

    /// Integer data processing in wasm; false = not handled here.
    fn wasm_native(&self, w: &mut W, i: u32, pc: u64) -> bool {
        let sf = bit(i, 31);
        let (rd, rn, rm) = (i & 31, bits(i, 9, 5), bits(i, 20, 16));
        // NOP and the hints that are NOPs here (PAC, BTI, YIELD, ...), DSB/DMB/ISB, PRFM
        if (i & 0xffff_f01f == 0xd503_201f && !matches!((i >> 5) & 0x7f, 2..=5 | 124..=127))
            || (i & 0xffff_f01f == 0xd503_301f && matches!((i >> 5) & 7, 4..=6))
            || i & 0xffc0_0000 == 0xf980_0000 || i & 0xffe0_0c00 == 0xf880_0000 || i & 0xffe0_0c00 == 0xf8a0_0800
        {
            return true;
        }
        // MRS SP_EL0 (EL1+), TPIDR_EL0, TPIDRRO_EL0, TPIDR_EL1 (EL1+)
        let mrs = match i & 0xffff_ffe0 {
            0xd538_4100 if self.el >= 1 => Some(w.off_sp0),
            0xd53b_d040 => Some(w.off_tpidr),
            0xd53b_d060 => Some(w.off_tpidr + 8),
            0xd538_d080 if self.el >= 1 => Some(w.off_tpidr + 16),
            _ => None,
        };
        if let Some(off) = mrs {
            if rd != 31 { w.load64(off); w.set_x(rd, false, true); }
            return true;
        }
        if self.el == 1 {
            let store = |w: &mut W| { w.lset(L_ST); w.lget(L_CPU); w.lget(L_ST); w.op(0x36); uleb(&mut w.c, 2); uleb(&mut w.c, w.off_daif as u64); };
            let imm = (bits(i, 11, 8) << 6) as i32;
            let unmasks = match i {
                // MRS DAIF
                _ if i & !31 == 0xd53b_4220 => { if rd != 31 { w.load32(w.off_daif); w.op(0xad); w.set_x(rd, false, true); } return true; }
                // MSR DAIFSet, DAIFClr, DAIF
                _ if i & 0xffff_f0ff == 0xd503_40df => { w.load32(w.off_daif); w.i32c(imm); w.op(0x72); store(w); return true; }
                _ if i & 0xffff_f0ff == 0xd503_40ff => { w.load32(w.off_daif); w.i32c(!imm); w.op(0x71); store(w); true }
                _ if i & !31 == 0xd51b_4220 => { w.get_x(rd, false); w.op(0xa7); w.i32c(0x3c0); w.op(0x71); store(w); true }
                _ => false,
            };
            if unmasks {
                // an interrupt that waits is taken after this instruction: leave for it
                for o in [w.off_irq, w.off_fiq] { w.lget(L_CPU); w.op(0x2d); w.c.push(0); uleb(&mut w.c, o as u64); }
                w.op(0x72); w.op(0x04); w.op(0x40);
                w.store_dirty(); w.store_flags(); w.add_instret(w.pending as i64 + 1); w.set_pc(pc + 4);
                w.lget(L_CPU); w.i32c(1); w.op(0x3a); w.c.push(0); uleb(&mut w.c, w.off_stop as u64);
                w.leave();
                w.op(0x0b);
                return true;
            }
        }
        // ADD/SUB (extended register)
        if bits(i, 28, 24) == 0b01011 && bit(i, 21) && bits(i, 23, 22) == 0 {
            let (opt, sh) = (bits(i, 15, 13), bits(i, 12, 10));
            if sh > 4 { return false; }
            let (sub, s) = (bit(i, 30), bit(i, 29));
            w.get_x(rn, true); w.mask32(sf); w.lset(L_A);
            w.get_x(rm, false);
            match opt { 0 => { w.i64c(0xff); w.op(0x83); } 1 => { w.i64c(0xffff); w.op(0x83); } 2 => { w.i64c(0xffff_ffff); w.op(0x83); }
                        4 => w.op(0xc2), 5 => w.op(0xc3), 6 => w.op(0xc4), _ => {} }
            if sh != 0 { w.i64c(sh as i64); w.op(0x86); }
            w.mask32(sf); w.lset(L_B);
            w.lget(L_A); w.lget(L_B); w.op(if sub { 0x7d } else { 0x7c }); w.mask32(sf); w.lset(L_R);
            if s { w.flags_addsub(sf, sub); }
            w.lget(L_R); w.set_x(rd, !s, sf);
            return true;
        }
        // CCMP / CCMN (register, immediate)
        if bits(i, 29, 21) == 0b1_1101_0010 && !bit(i, 10) && !bit(i, 4) {
            let sub = bit(i, 30);
            w.cond(bits(i, 15, 12)); w.lset(L_ST);
            w.get_x(rn, false); w.mask32(sf); w.lset(L_FA);
            if bit(i, 11) { w.i64c(rm as i64); } else { w.get_x(rm, false); w.mask32(sf); }
            w.lset(L_FB);
            w.lget(L_FA); w.lget(L_FB); w.op(if sub { 0x7d } else { 0x7c }); w.mask32(sf);
            w.nzcv_of(sf, sub);
            w.i32c((bits(i, 3, 0) << 28) as i32); // else: the immediate flags
            w.lget(L_ST); w.op(0x1b);
            w.set_nzcv();
            return true;
        }
        // data processing (2 source): LSLV / LSRV / ASRV / RORV
        if bits(i, 30, 21) == 0b00_1101_0110 && matches!(bits(i, 15, 10), 0b001000..=0b001011) {
            let op = bits(i, 11, 10);
            if sf {
                w.get_x(rn, false); w.get_x(rm, false);
                w.op([0x86, 0x88, 0x87, 0x8a][op as usize]);
            } else {
                w.get_x(rn, false); w.op(0xa7); w.get_x(rm, false); w.op(0xa7);
                w.op([0x74, 0x76, 0x75, 0x78][op as usize]); w.op(0xad);
            }
            w.set_x(rd, false, sf);
            return true;
        }
        // data processing (1 source): RBIT, REV16, REV32/REV, REV, CLZ
        if bits(i, 30, 21) == 0b10_1101_0110 && bits(i, 20, 16) == 0 && bits(i, 15, 10) <= 4 {
            let op = bits(i, 15, 10);
            if op == 3 && !sf { return false; }
            w.get_x(rn, false); w.mask32(sf); w.lset(L_A);
            // swap adjacent fields of `sh` bits: x = (x >> sh & m) | (x & m) << sh
            let swap = |w: &mut W, sh: i64, m: u64| {
                w.lget(L_A); w.i64c(sh); w.op(0x88); w.i64c(m as i64); w.op(0x83);
                w.lget(L_A); w.i64c(m as i64); w.op(0x83); w.i64c(sh); w.op(0x86);
                w.op(0x84); w.lset(L_A);
            };
            let bytes = |w: &mut W, sf: bool, upto: u32| {
                // byte swap within units of 2^upto bytes (1 = halfwords, 2 = words, 3 = doublewords)
                if upto >= 1 { swap(w, 8, 0x00ff_00ff_00ff_00ff); }
                if upto >= 2 { swap(w, 16, 0x0000_ffff_0000_ffff); }
                if upto >= 3 && sf { swap(w, 32, 0x0000_0000_ffff_ffff); }
            };
            match op {
                0 => {
                    swap(w, 1, 0x5555_5555_5555_5555); swap(w, 2, 0x3333_3333_3333_3333); swap(w, 4, 0x0f0f_0f0f_0f0f_0f0f);
                    bytes(w, sf, 3);
                    w.lget(L_A);
                }
                1 => { bytes(w, sf, 1); w.lget(L_A); }
                2 => { bytes(w, sf, 2); w.lget(L_A); }
                3 => { bytes(w, sf, 3); w.lget(L_A); }
                _ => { if sf { w.lget(L_A); w.op(0x79); } else { w.lget(L_A); w.op(0xa7); w.op(0x67); w.op(0xad); } }
            }
            w.set_x(rd, false, sf);
            return true;
        }
        // ADC / ADCS / SBC / SBCS
        if bits(i, 28, 21) == 0b1101_0000 && bits(i, 15, 10) == 0 {
            let (sbc, s) = (bit(i, 30), bit(i, 29));
            let m = if sf { u64::MAX } else { 0xffff_ffff };
            w.get_x(rn, false); w.mask32(sf); w.lset(L_A);
            w.get_x(rm, false); if sbc { w.i64c(m as i64); w.op(0x85); } w.mask32(sf); w.lset(L_B); // b' = ~b for SBC
            w.push_nzcv(); w.i32c(29); w.op(0x76); w.i32c(1); w.op(0x71); w.op(0xad); w.lset(L_C); // carry in
            // t = a + b'; r = t + c (masked); carry out = t < a || r < t (64) / bit 32 (32)
            w.lget(L_A); w.lget(L_B); w.op(0x7c); w.lset(L_D);
            w.lget(L_D); w.lget(L_C); w.op(0x7c); w.lset(L_E);
            w.lget(L_E); w.mask32(sf); w.lset(L_R);
            if s {
                // N, Z
                let top = if sf { 63 } else { 31 };
                w.lget(L_R); w.i64c(top); w.op(0x88); w.i64c(1); w.op(0x83); w.i64c(31); w.op(0x86);
                w.lget(L_R); w.op(0x50); w.op(0xad); w.i64c(30); w.op(0x86); w.op(0x84);
                // C
                if sf { w.lget(L_D); w.lget(L_A); w.op(0x54); w.lget(L_E); w.lget(L_D); w.op(0x54); w.op(0x72); w.op(0xad); }
                else { w.lget(L_E); w.i64c(32); w.op(0x88); w.i64c(1); w.op(0x83); }
                w.i64c(29); w.op(0x86); w.op(0x84);
                // V = ((a ^ r) & (b' ^ r)) top bit
                w.lget(L_A); w.lget(L_R); w.op(0x85); w.lget(L_B); w.lget(L_R); w.op(0x85); w.op(0x83);
                w.i64c(top); w.op(0x88); w.i64c(1); w.op(0x83); w.i64c(28); w.op(0x86); w.op(0x84);
                w.op(0xa7); w.set_nzcv();
            }
            w.lget(L_R); w.set_x(rd, false, sf);
            return true;
        }
        // UMULH / SMULH: 64x64 -> high 64 from 32-bit partial products
        if bits(i, 31, 24) == 0b1001_1011 && bits(i, 22, 21) == 0b10 && bits(i, 15, 10) == 0b011111 {
            let signed = !bit(i, 23);
            w.get_x(rn, false); w.lset(L_A);
            w.get_x(rm, false); w.lset(L_B);
            let lo = |w: &mut W, l: u32| { w.lget(l); w.i64c(0xffff_ffff); w.op(0x83); };
            let hi = |w: &mut W, l: u32| { w.lget(l); w.i64c(32); w.op(0x88); };
            // L_C = a_lo*b_hi, L_D = a_hi*b_lo, L_E = (a_lo*b_lo >> 32) + lo(C) + lo(D)
            lo(w, L_A); hi(w, L_B); w.op(0x7e); w.lset(L_C);
            hi(w, L_A); lo(w, L_B); w.op(0x7e); w.lset(L_D);
            lo(w, L_A); lo(w, L_B); w.op(0x7e); w.i64c(32); w.op(0x88);
            lo(w, L_C); w.op(0x7c); lo(w, L_D); w.op(0x7c); w.lset(L_E);
            // high = a_hi*b_hi + hi(C) + hi(D) + hi(E)
            hi(w, L_A); hi(w, L_B); w.op(0x7e);
            hi(w, L_C); w.op(0x7c); hi(w, L_D); w.op(0x7c); hi(w, L_E); w.op(0x7c);
            if signed {
                // signed high = unsigned high - (a < 0 ? b : 0) - (b < 0 ? a : 0)
                w.lget(L_B); w.lget(L_A); w.i64c(63); w.op(0x87); w.op(0x83); w.op(0x7d);
                w.lget(L_A); w.lget(L_B); w.i64c(63); w.op(0x87); w.op(0x83); w.op(0x7d);
            }
            w.set_x(rd, false, true);
            return true;
        }
        match bits(i, 28, 23) {
            0b100010 => {
                // ADD/SUB (immediate)
                let (sub, s) = (bit(i, 30), bit(i, 29));
                let imm = (bits(i, 21, 10) as i64) << if bit(i, 22) { 12 } else { 0 };
                w.get_x(rn, true); w.mask32(sf); w.lset(L_A);
                w.i64c(imm); w.lset(L_B);
                w.lget(L_A); w.lget(L_B); w.op(if sub { 0x7d } else { 0x7c }); w.mask32(sf); w.lset(L_R);
                if s { w.flags_addsub(sf, sub); }
                w.lget(L_R); w.set_x(rd, !s, sf);
                return true;
            }
            0b100100 => {
                // logical (immediate)
                let Some(imm) = crate::exec::decode_bitmask(sf, bits(i, 22, 22), bits(i, 15, 10), bits(i, 21, 16)) else { return false };
                let opc = bits(i, 30, 29);
                w.get_x(rn, false); w.i64c(imm as i64);
                w.op(match opc { 0 | 3 => 0x83, 1 => 0x84, _ => 0x85 }); w.mask32(sf); w.lset(L_R);
                if opc == 3 { w.flags_nz(sf); }
                w.lget(L_R); w.set_x(rd, opc != 3, sf);
                return true;
            }
            0b100101 => {
                // move wide
                let hw = bits(i, 22, 21);
                if bits(i, 30, 29) == 1 || (!sf && hw > 1) { return false; }
                let imm = (bits(i, 20, 5) as u64) << (hw * 16);
                match bits(i, 30, 29) {
                    0 => w.i64c(!imm as i64),
                    2 => w.i64c(imm as i64),
                    _ => { w.get_x(rd, false); w.i64c(!(0xffffu64 << (hw * 16)) as i64); w.op(0x83); w.i64c(imm as i64); w.op(0x84); }
                }
                w.set_x(rd, false, sf);
                return true;
            }
            0b100110 => {
                // UBFM / SBFM / BFM
                let (immr, imms) = (bits(i, 21, 16), bits(i, 15, 10));
                let wd = if sf { 64 } else { 32 };
                let opc = bits(i, 30, 29);
                if bit(i, 22) != sf || immr >= wd || imms >= wd || opc == 3 { return false; }
                if opc == 1 {
                    // BFM: a field of Rn into Rd, whose other bits stay
                    let (width, to, from) = if imms >= immr { (imms - immr + 1, 0, immr) } else { (imms + 1, wd - immr, 0) };
                    let m = if width == 64 { u64::MAX } else { (1u64 << width) - 1 };
                    w.get_x(rd, false); w.i64c(!(m << to) as i64); w.op(0x83);
                    w.get_x(rn, false); w.i64c(from as i64); w.op(0x88); w.i64c(m as i64); w.op(0x83); w.i64c(to as i64); w.op(0x86);
                    w.op(0x84);
                    w.set_x(rd, false, sf);
                    return true;
                }
                w.get_x(rn, false); w.mask32(sf);
                if opc == 2 {
                    if imms >= immr {
                        let width = imms - immr + 1;
                        w.i64c(immr as i64); w.op(0x88);
                        if width < 64 { w.i64c(((1u64 << width) - 1) as i64); w.op(0x83); }
                    } else {
                        let width = imms + 1;
                        if width < 64 { w.i64c(((1u64 << width) - 1) as i64); w.op(0x83); }
                        w.i64c((wd - immr) as i64); w.op(0x86);
                    }
                } else if imms >= immr {
                    // signed extract of [imms:immr]
                    w.i64c((63 - imms) as i64); w.op(0x86); w.i64c((63 - imms + immr) as i64); w.op(0x87);
                } else {
                    // sign-extend [imms:0] then shift left to (wd - immr)
                    w.i64c((63 - imms) as i64); w.op(0x86); w.i64c((63 - imms) as i64); w.op(0x87);
                    w.i64c((wd - immr) as i64); w.op(0x86);
                }
                w.set_x(rd, false, sf);
                return true;
            }
            _ => {}
        }
        // ADR / ADRP
        if bits(i, 28, 24) == 0b10000 {
            let imm = (((((bits(i, 23, 5) << 2) | bits(i, 30, 29)) as u64) << 43) as i64 >> 43) as u64;
            let v = if bit(i, 31) { (pc & !0xfff).wrapping_add(imm << 12) } else { pc.wrapping_add(imm) };
            w.i64c(v as i64); w.set_x(rd, false, true);
            return true;
        }
        // logical (shifted register)
        if bits(i, 28, 24) == 0b01010 {
            let amt = bits(i, 15, 10);
            if !sf && amt >= 32 { return false; }
            let opc = bits(i, 30, 29);
            w.get_x(rn, false);
            w.get_x(rm, false); w.mask32(sf); w.shift(bits(i, 23, 22), amt, sf);
            if bit(i, 21) { w.i64c(-1); w.op(0x85); }
            w.op(match opc { 0 | 3 => 0x83, 1 => 0x84, _ => 0x85 }); w.mask32(sf); w.lset(L_R);
            if opc == 3 { w.flags_nz(sf); }
            w.lget(L_R); w.set_x(rd, false, sf);
            return true;
        }
        // add/sub (shifted register)
        if bits(i, 28, 24) == 0b01011 && !bit(i, 21) {
            let amt = bits(i, 15, 10);
            let ty = bits(i, 23, 22);
            if ty == 3 || (!sf && amt >= 32) { return false; }
            let (sub, s) = (bit(i, 30), bit(i, 29));
            w.get_x(rn, false); w.mask32(sf); w.lset(L_A);
            w.get_x(rm, false); w.mask32(sf); w.shift(ty, amt, sf); w.mask32(sf); w.lset(L_B);
            w.lget(L_A); w.lget(L_B); w.op(if sub { 0x7d } else { 0x7c }); w.mask32(sf); w.lset(L_R);
            if s { w.flags_addsub(sf, sub); }
            w.lget(L_R); w.set_x(rd, false, sf);
            return true;
        }
        // CSEL family
        if bits(i, 28, 21) == 0b11010100 && !bit(i, 29) && !bit(i, 11) {
            w.get_x(rn, false);
            w.get_x(rm, false);
            match (bit(i, 30), bit(i, 10)) {
                (false, false) => {}
                (false, true) => { w.i64c(1); w.op(0x7c); }
                (true, false) => { w.i64c(-1); w.op(0x85); }
                (true, true) => { w.lset(L_A); w.i64c(0); w.lget(L_A); w.op(0x7d); }
            }
            w.cond(bits(i, 15, 12));
            w.op(0x1b); // select
            w.set_x(rd, false, sf);
            return true;
        }
        // SMADDL / SMSUBL / UMADDL / UMSUBL
        if bits(i, 31, 24) == 0b1001_1011 && matches!(bits(i, 23, 21), 0b001 | 0b101) {
            let ext = if bit(i, 23) { 0xad } else { 0xac };
            w.get_x(bits(i, 14, 10), false);
            w.get_x(rn, false); w.op(0xa7); w.op(ext); w.get_x(rm, false); w.op(0xa7); w.op(ext); w.op(0x7e);
            w.op(if bit(i, 15) { 0x7d } else { 0x7c });
            w.set_x(rd, false, true);
            return true;
        }
        // UDIV / SDIV: 0 for a zero divisor, and no overflow (wasm traps on both)
        if bits(i, 30, 21) == 0b00_1101_0110 && matches!(bits(i, 15, 10), 0b000010 | 0b000011) {
            let signed = bit(i, 10);
            let ext = |w: &mut W| if !sf { w.op(0xa7); w.op(if signed { 0xac } else { 0xad }); };
            w.get_x(rn, false); ext(w); w.lset(L_A);
            w.get_x(rm, false); ext(w); w.lset(L_B);
            if signed {
                // by -1 is the negation (that of the least number wraps to itself)
                w.i64c(0); w.lget(L_A); w.op(0x7d);
                w.lget(L_A); w.lget(L_B); w.i64c(1); w.lget(L_B); w.i64c(1); w.op(0x7c); w.i64c(1); w.op(0x56); w.op(0x1b); w.op(0x7f);
                w.lget(L_B); w.i64c(-1); w.op(0x51); w.op(0x1b);
            } else {
                w.lget(L_A); w.lget(L_B); w.i64c(1); w.lget(L_B); w.op(0x50); w.op(0x45); w.op(0x1b); w.op(0x80);
            }
            w.i64c(0); w.lget(L_B); w.op(0x50); w.op(0x45); w.op(0x1b);
            w.set_x(rd, false, sf);
            return true;
        }
        // EXTR / ROR (immediate)
        if bits(i, 30, 23) == 0b0010_0111 && bit(i, 22) == sf && !bit(i, 21) && (sf || !bit(i, 15)) {
            let lsb = bits(i, 15, 10);
            if lsb == 0 { w.get_x(rm, false); }
            else {
                w.get_x(rm, false); w.mask32(sf); w.i64c(lsb as i64); w.op(0x88);
                w.get_x(rn, false); w.i64c((if sf { 64 } else { 32 } - lsb) as i64); w.op(0x86); w.op(0x84);
            }
            w.set_x(rd, false, sf);
            return true;
        }
        // MADD / MSUB
        if bits(i, 28, 21) == 0b11011000 && bits(i, 30, 29) == 0 {
            let ra = bits(i, 14, 10);
            w.get_x(ra, false);
            w.get_x(rn, false); w.get_x(rm, false); w.op(0x7e);
            w.op(if bit(i, 15) { 0x7d } else { 0x7c });
            w.set_x(rd, false, sf);
            return true;
        }
        if i == 0xd503_201f { return true; } // NOP
        false
    }

    /// Branches end the block. None = not a branch handled here.
    fn wasm_branch(&self, w: &mut W, i: u32, pc: u64) -> Option<bool> {
        let sx = |v: u64, b: u32| ((v << (64 - b)) as i64 >> (64 - b)) as u64;
        let finish = |w: &mut W| { w.pending += 1; w.flush_regs(); w.store_flags(); w.flush_instret(); w.leave(); };
        if bits(i, 30, 26) == 0b00101 {
            let t = pc.wrapping_add(sx((bits(i, 25, 0) as u64) << 2, 28));
            if bit(i, 31) { w.i64c((pc + 4) as i64); w.set_x(30, false, true); }
            w.pending += 1;
            w.flush_regs();
            w.flush_instret();
            w.exit_const(t, 0, true);
            return Some(true);
        }
        if bits(i, 31, 24) == 0b0101_0100 && !bit(i, 4) {
            let t = pc.wrapping_add(sx((bits(i, 23, 5) as u64) << 2, 21));
            w.pending += 1;
            w.flush_regs();
            w.flush_instret();
            w.cond(bits(i, 3, 0));
            w.op(0x04); w.op(0x40); // if taken
            w.exit_const(t, 1, false);
            w.op(0x0b);
            w.exit_const(pc + 4, 0, true);
            return Some(true);
        }
        let cb = bits(i, 30, 25) == 0b011010;
        let tb = bits(i, 30, 25) == 0b011011;
        if cb || tb {
            let rt = i & 31;
            let t = if cb { pc.wrapping_add(sx((bits(i, 23, 5) as u64) << 2, 21)) } else { pc.wrapping_add(sx((bits(i, 18, 5) as u64) << 2, 16)) };
            w.pending += 1;
            w.flush_regs();
            w.flush_instret();
            w.get_x(rt, false);
            if cb {
                w.mask32(bit(i, 31));
                w.op(0x50); // eqz
                if bit(i, 24) { w.op(0x45); } // CBNZ
            } else {
                let b = (bits(i, 31, 31) << 5) | bits(i, 23, 19);
                w.i64c(b as i64); w.op(0x88); w.i64c(1); w.op(0x83); w.op(0xa7);
                if !bit(i, 24) { w.op(0x45); } // TBZ: taken when the bit is 0
            }
            w.op(0x04); w.op(0x40); // if taken
            w.exit_const(t, 1, false);
            w.op(0x0b);
            w.exit_const(pc + 4, 0, true);
            return Some(true);
        }
        if bits(i, 31, 25) == 0b110_1011 && bits(i, 20, 16) == 0b11111 && bits(i, 15, 10) == 0 && bits(i, 4, 0) == 0 {
            let opc = bits(i, 24, 21);
            if opc > 2 { return None; }
            w.get_x(bits(i, 9, 5), false); w.lset(L_A);
            if opc == 1 { w.i64c((pc + 4) as i64); w.set_x(30, false, true); }
            w.lget(L_A); w.store64(w.off_pc);
            finish(w);
            return Some(true);
        }
        None
    }
}

/// Basic blocks per compiled region.
const MAX_BBS: usize = 24;

/// A branch ends a basic block: its constant successors (empty for register branches).
fn const_targets(i: u32, pc: u64) -> Option<Vec<u64>> {
    let sx = |v: u64, b: u32| ((v << (64 - b)) as i64 >> (64 - b)) as u64;
    if bits(i, 30, 26) == 0b00101 { return Some(vec![pc.wrapping_add(sx((bits(i, 25, 0) as u64) << 2, 28))]); }
    if bits(i, 31, 24) == 0b0101_0100 && !bit(i, 4) { return Some(vec![pc.wrapping_add(sx((bits(i, 23, 5) as u64) << 2, 21)), pc + 4]); }
    if bits(i, 30, 25) == 0b011010 { return Some(vec![pc.wrapping_add(sx((bits(i, 23, 5) as u64) << 2, 21)), pc + 4]); }
    if bits(i, 30, 25) == 0b011011 { return Some(vec![pc.wrapping_add(sx((bits(i, 18, 5) as u64) << 2, 16)), pc + 4]); }
    if bits(i, 31, 25) == 0b110_1011 { return Some(Vec::new()); }
    None
}

/// Whether NZCV is set again from `pc` on before anything can read it (`word`: the code of the
/// page; `depth`: branches followed). A fault in between sees old flags: nothing uses them.
fn flags_dead(word: &dyn Fn(u64) -> Option<u32>, mut pc: u64, depth: u32) -> bool {
    for _ in 0..48 {
        let Some(i) = word(pc) else { return false };
        let s = bit(i, 29);
        match bits(i, 28, 24) {
            0b10001 | 0b01011 if s => return true,
            0b01010 if bits(i, 30, 29) == 3 => return true,
            0b10010 if !bit(i, 23) && bits(i, 30, 29) == 3 => return true,
            _ => {}
        }
        if i & 0xff20_fc07 == 0x1e20_2000 { return true; } // FCMP
        if bits(i, 28, 21) == 0b1101_0000 || bits(i, 28, 21) == 0b1101_0010 || bits(i, 28, 21) == 0b1101_0100 { return false; } // ADC, CCMP, CSEL
        if matches!(i & 0xff20_0c00, 0x1e20_0400 | 0x1e20_0c00) { return false; } // FCCMP, FCSEL
        if bits(i, 28, 26) == 0b101 && !(bits(i, 31, 22) == 0b11_0101_0100 && matches!(i & 0xffff_f000, 0xd503_2000 | 0xd503_3000)) {
            // a branch, an exception or a system instruction
            if i >> 26 == 0b000101 && depth > 0 { return const_targets(i, pc).is_some_and(|t| flags_dead(word, t[0], depth - 1)); }
            if bits(i, 30, 26) == 0b01101 && depth > 0 { return const_targets(i, pc).is_some_and(|t| t.iter().all(|&t| flags_dead(word, t, depth - 1))); }
            return false;
        }
        if bits(i, 28, 25) & 0b1100 == 0 { return false; } // unallocated
        pc += 4;
    }
    false
}

/// A V-register load or store: (bytes log2 0..4, load, pair, offset, register offset, mode), as
/// `wasm_ldst` has them for the integer ones.
type Access = (u32, bool, bool, i64, Option<(u32, u32, u32)>, u8);
fn simd_access(i: u32) -> Option<Access> {
    if bits(i, 29, 27) == 0b111 && bit(i, 26) && !bit(i, 25) {
        let s = match (bits(i, 31, 30), bit(i, 23)) { (s, false) => s, (0, true) => 4, _ => return None };
        let ld = bit(i, 22);
        if bit(i, 24) { return Some((s, ld, false, (bits(i, 21, 10) as i64) << s, None, 0)); }
        if bit(i, 21) {
            if bits(i, 11, 10) != 0b10 || bits(i, 15, 13) & 2 == 0 { return None; }
            return Some((s, ld, false, 0, Some((bits(i, 20, 16), bits(i, 15, 13), if bit(i, 12) { s } else { 0 })), 0));
        }
        let mode = match bits(i, 11, 10) { 0 => 0, 1 => 1, 3 => 2, _ => return None };
        return Some((s, ld, false, ((bits(i, 20, 12) as i64) << 55) >> 55, None, mode));
    }
    if bits(i, 29, 27) == 0b101 && bit(i, 26) && !bit(i, 25) {
        let s = match bits(i, 31, 30) { 0 => 2, 1 => 3, 2 => 4, _ => return None };
        let ld = bit(i, 22);
        if ld && i & 31 == bits(i, 14, 10) { return None; }
        let mode = match bits(i, 24, 23) { 1 => 1, 3 => 2, _ => 0 };
        return Some((s, ld, true, (((bits(i, 21, 15) as i64) << 57) >> 57) << s, None, mode));
    }
    None
}

/// Loads and stores with an inline micro-TLB probe and direct RAM access, the interpreter
/// otherwise: integer LDR/STR (unsigned offset, unscaled, pre/post-index, register offset),
/// LDP/STP/LDPSW, the same for the V registers, LD1/ST1 of one whole register or one lane, LD1R.
fn wasm_ldst(w: &mut W, i: u32, pc: u64, verify: bool, vec: bool) -> bool {
    // LD1/ST1 {Vt} is LDR/STR of the register
    let i = if vec && bits(i, 29, 24) & 0b111110 == 0b001100 { super::jit::ld1_as_ldr(i).unwrap_or(i) } else { i };
    let rt = i & 31;
    let rn = bits(i, 9, 5);
    // (size log2, load, sign: 0 none / 32 / 64, pair, rt2, offset or register, mode 0 off / 1 post / 2 pre)
    let (sz, load, sign, pair, rt2, imm, regoff, mode): (u32, bool, u32, bool, u32, i64, Option<(u32, u32, u32)>, u8);
    // the lane (or 255: all, LD1R) of a single-structure access
    let mut lane = None;
    let mut simd = false;
    // LDXR/STXR (with the status register), and accesses that must be aligned
    let (mut excl, mut aligned, mut zva) = (None, false, false);
    if bits(i, 29, 27) == 0b111 && !bit(i, 26) && !bit(i, 25) {
        let s = bits(i, 31, 30);
        let (ld, sg) = match (s, bits(i, 23, 22)) { (_, 0) => (false, 0), (_, 1) => (true, 0), (3, _) => return false, (2, 3) => return false, (_, 2) => (true, 64), _ => (true, 32) };
        sz = s; load = ld; sign = sg; pair = false; rt2 = 0;
        if bit(i, 24) { imm = (bits(i, 21, 10) as i64) << s; regoff = None; mode = 0; }
        else if bit(i, 21) {
            if bits(i, 11, 10) != 0b10 || bits(i, 15, 13) & 2 == 0 { return false; }
            imm = 0; regoff = Some((bits(i, 20, 16), bits(i, 15, 13), if bit(i, 12) { s } else { 0 })); mode = 0;
        } else {
            imm = ((bits(i, 20, 12) as i64) << 55) >> 55; regoff = None;
            mode = match bits(i, 11, 10) { 0 => 0, 1 => 1, 3 => 2, _ => return false };
        }
    } else if bits(i, 29, 27) == 0b101 && !bit(i, 26) && !bit(i, 25) && bits(i, 24, 23) != 0 {
        let ld = bit(i, 22);
        let (s, sg) = match (bits(i, 31, 30), ld) { (0, _) => (2, 0), (1, true) => (2, 64), (2, _) => (3, 0), _ => return false };
        sz = s; load = ld; sign = sg; pair = true; rt2 = bits(i, 14, 10);
        imm = (((bits(i, 21, 15) as i64) << 57) >> 57) << s; regoff = None;
        mode = match bits(i, 24, 23) { 1 => 1, 3 => 2, _ => 0 };
        if load && rt == rt2 { return false; }
    } else if vec && simd_access(i).is_some() {
        (sz, load, pair, imm, regoff, mode) = simd_access(i).unwrap();
        (sign, rt2, simd) = (0, bits(i, 14, 10), true);
    } else if vec && !bit(i, 31) && bits(i, 29, 24) == 0b001101 && !bit(i, 21) && (bit(i, 23) || bits(i, 20, 16) == 0) {
        // LD1/ST1 {Vt.<T>}[lane] and LD1R, no offset or after the access by the size
        if bit(i, 23) && bits(i, 20, 16) != 31 { return false; }
        let (q, s, size) = (bits(i, 30, 30), bits(i, 12, 12), bits(i, 11, 10));
        let (sc, ln) = match (bits(i, 15, 13), size) {
            (0, _) => (0, q << 3 | s << 2 | size),
            (2, 0 | 2) => (1, q << 2 | s << 1 | size >> 1),
            (4, 0) => (2, q << 1 | s),
            (4, 1) if s == 0 => (3, q),
            (6, _) if s == 0 && bit(i, 22) => (size, 255),
            _ => return false,
        };
        lane = Some(ln);
        (sz, load, pair, imm, regoff, mode) = (sc, bit(i, 22), false, if bit(i, 23) { 1 << sc } else { 0 }, None, bit(i, 23) as u8);
        (sign, rt2, simd) = (0, 0, true);
    } else if bits(i, 29, 24) == 0b001000 && !bit(i, 21) && bits(i, 14, 10) == 31 && (bit(i, 23) || !bit(i, 22) || bits(i, 20, 16) == 31) && (!bit(i, 23) || bits(i, 20, 16) == 31) {
        // LDXR, LDAXR, STXR, STLXR; LDAR, STLR and the LO forms (bit 23): on one core plain accesses
        if !bit(i, 23) { excl = Some(bits(i, 20, 16)); }
        (sz, load, sign, pair, rt2, imm, regoff, mode) = (bits(i, 31, 30), bit(i, 22), 0, false, 0, 0, None, 0);
        aligned = true;
    } else if w.v81 && i & 0x3fff_fc00 == 0x38bf_c000 {
        // LDAPR
        (sz, load, sign, pair, rt2, imm, regoff, mode) = (bits(i, 31, 30), true, 0, false, 0, 0, None, 0);
        aligned = true;
    } else if w.zva && i & 0xffff_ffe0 == 0xd50b_7420 {
        // DC ZVA, Xt: a store of 64 zero bytes to the block that holds the address
        let rt = i & 31;
        if verify || rt == 31 { return false; }
        zva = true;
        (sz, load, sign, pair, rt2, imm, regoff, mode) = (0, false, 0, false, 0, 0, None, 0);
        w.get_x(rt, false); w.i64c(!63); w.op(0x83); w.lset(L_B);
    } else { return false; }
    let rt = if zva { 31 } else { rt };
    if excl.is_some_and(|s| !load && s != 31 && (s == rn || s == rt)) { return false; }
    if !simd && mode != 0 && rn != 31 && (rn == rt || (pair && rn == rt2)) { return false; }
    if verify && !load { return false; } // verify mode logs every store in the interpreter
    let size = 1u64 << sz;
    let span = if pair { 2 * size } else { size };
    let form = if lane.is_some() { Form::V } else { match sz { 2 => Form::S, 3 => Form::D, _ => Form::V } };
    let regs: Vec<(u32, u64)> = if pair { vec![(rt, 0), (rt2, size)] } else { vec![(rt, 0)] };
    // what the access reads is in its locals before the paths part
    for &(r, _) in &regs {
        if simd { if !load || lane.is_some_and(|l| l != 255) { w.get_v(r, form); w.op(0x1a); } }
        else if !load { w.get_x(r, false); w.op(0x1a); }
    }
    // L_A = base, L_B = address of the access
    if !zva {
    w.get_x(rn, true); w.lset(L_A);
    w.lget(L_A);
    if let Some((rm, opt, sh)) = regoff {
        w.get_x(rm, false);
        match opt { 2 => w.mask32(false), 6 => { w.op(0xa7); w.op(0xac); } _ => {} } // UXTW / SXTW / LSL,SXTX
        if sh != 0 { w.i64c(sh as i64); w.op(0x86); }
        w.op(0x7c);
    } else if mode != 1 && imm != 0 { w.i64c(imm); w.op(0x7c); }
    w.lset(L_B);
    }
    // tag check and page-crossing check -> i32 condition
    let k = if load { 1 } else { 2 };
    // L_ST = &utlb[k][uti(va)] - cpu offset (an i32 address)
    let ent = w.off_utlb + (16 * UT * k) as u32;
    w.lget(L_CPU);
    if UTLB_HASH { w.lget(L_B); w.lget(L_B); w.i64c(8); w.op(0x88); w.op(0x85); } else { w.lget(L_B); }
    w.i64c(7); w.op(0x88); w.op(0xa7); w.i32c((UT as i32 / 2 - 1) << 5); w.op(0x71); w.op(0x6a); w.lset(L_ST); // way 0 of the set
    // the tag is that of the access's last byte: the next page's entry is never in this set
    // (where the set is a hash it may be, and the crossing is checked apart)
    w.lget(L_B); if span > 1 && !aligned && !UTLB_HASH { w.i64c(span as i64 - 1); w.op(0x7c); }
    w.i64c(12); w.op(0x88); if w.el != 0 { w.i64c(((w.el as u64) << 60) as i64); w.op(0x84); }
    w.lget(L_ST); w.op(0x29); uleb(&mut w.c, 3); uleb(&mut w.c, ent as u64); w.op(0x51); // eq
    if aligned { if sz > 0 { w.lget(L_B); w.op(0xa7); w.i32c(size as i32 - 1); w.op(0x71); w.op(0x45); w.op(0x71); } }
    else if span > 1 && UTLB_HASH { w.lget(L_B); w.op(0xa7); w.i32c(0xfff); w.op(0x71); w.i32c(0x1000 - span as i32); w.op(0x4d); w.op(0x71); } // no crossing
    match excl {
        // the monitor is armed for this block of 64 bytes
        Some(_) if !load => { w.load64(w.off_excl); w.load64(w.off_excl_addr); w.lget(L_B); w.op(0x85); w.i64c(6); w.op(0x88); w.op(0x50); w.op(0xad); w.op(0x83); w.op(0xa7); w.op(0x71); }
        _ if !load => { w.load64(w.off_excl); w.op(0x50); w.op(0x71); }
        _ => {}
    }
    w.op(0x04); w.op(0x40); // if fast
    // the offset in guest RAM in L_ST: (PA - VA of the page) + va; RAM's address is a constant
    w.lget(L_ST); w.op(0x29); uleb(&mut w.c, 3); uleb(&mut w.c, ent as u64 + 8); w.lget(L_B); w.op(0x7c); w.op(0xa7); w.lset(L_ST);
    let ram = w.ram;
    if zva { for k in 0..4u64 { w.lget(L_ST); w.v128c(0); w.simd(11); uleb(&mut w.c, 0); uleb(&mut w.c, ram + 16 * k); } }
    let regs = if zva { Vec::new() } else { regs };
    let mem = |w: &mut W, off: u64| { uleb(&mut w.c, 0); uleb(&mut w.c, ram + off); };
    let mut dst = Vec::new();
    for &(r, off) in &regs {
        match (simd, load) {
            (true, true) => {
                let l = w.v_local(r, form);
                match (lane, sz) {
                    (Some(255), _) => { w.lget(L_ST); w.simd(7 + sz); mem(w, off); if !bit(i, 30) { w.low_half(); } } // v128.loadN_splat
                    (Some(n), _) => { w.lget(L_ST); w.lget(l); w.simd(84 + sz); mem(w, off); w.op(n as u8); }
                    (_, 4) => { w.lget(L_ST); w.simd(0); mem(w, off); }
                    (_, 3) => { w.lget(L_ST); w.op(0x2b); mem(w, off); }
                    (_, 2) => { w.lget(L_ST); w.op(0x2a); mem(w, off); }
                    _ => { w.lget(L_ST); w.v128c(0); w.simd(84 + sz); mem(w, off); w.op(0); }
                }
                w.lset(l);
                dst.push(Dst::V(r, form));
            }
            (true, false) => {
                w.lget(L_ST);
                let l = w.v_local(r, form);
                w.lget(l);
                match (lane, sz) {
                    (Some(n), _) => { w.simd(88 + sz); mem(w, off); w.op(n as u8); }
                    (_, 4) => { w.simd(11); mem(w, off); }
                    (_, 3) => { w.op(0x39); mem(w, off); }
                    (_, 2) => { w.op(0x38); mem(w, off); }
                    _ => { w.simd(88 + sz); mem(w, off); w.op(0); }
                }
            }
            (false, true) => {
                w.lget(L_ST);
                w.op(match (sz, sign != 0) { (0, false) => 0x31, (0, true) => 0x30, (1, false) => 0x33, (1, true) => 0x32, (2, false) => 0x35, (2, true) => 0x34, _ => 0x29 });
                mem(w, off);
                if sign == 32 { w.mask32(false); }
                if r != 31 { let l = w.x_local(r); w.lset(l); w.wrote_x(r); dst.push(Dst::X(r)); } else { w.op(0x1a); }
            }
            (false, false) => {
                w.lget(L_ST);
                if r == 31 { w.i64c(0); } else { let l = w.x_local(r); w.lget(l); }
                w.op(match sz { 0 => 0x3c, 1 => 0x3d, 2 => 0x3e, _ => 0x37 });
                mem(w, off);
            }
        }
    }
    if let Some(s) = excl {
        if load { w.lget(L_B); w.store64(w.off_excl_addr); w.i64c(1); w.store64(w.off_excl); }
        else {
            w.i64c(0); w.store64(w.off_excl);
            if s != 31 { let l = w.x_local(s); w.i64c(0); w.lset(l); w.wrote_x(s); dst.push(Dst::X(s)); }
        }
    }
    // base writeback
    if mode != 0 {
        let l = w.x_local(rn);
        if mode == 1 { w.lget(L_A); w.i64c(imm); w.op(0x7c); } else { w.lget(L_B); }
        w.lset(l);
        w.wrote_x(rn);
        dst.push(Dst::X(rn));
    }
    w.op(0x05); // else: the interpreter
    w.slow_path(pc, &dst);
    w.op(0x0b);
    for d in dst {
        match d {
            Dst::X(r) => w.x[r as usize].valid = true,
            Dst::V(r, f) => w.wrote_v(r, f),
        }
    }
    true
}

/// Wrap a function body into a module importing env.memory and env.table.
fn assemble(body: &[u8], locals: &[u8]) -> Vec<u8> {
    let mut m = b"\0asm\x01\0\0\0".to_vec();
    let section = |m: &mut Vec<u8>, id: u8, payload: &[u8]| { m.push(id); uleb(m, payload.len() as u64); m.extend_from_slice(payload); };
    // types: 0 = (i32) -> i32 (the block), 1 = (i32, i64, i32) -> i32 (h_step)
    section(&mut m, 1, &[2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 3, 0x7f, 0x7e, 0x7f, 1, 0x7f]);
    // imports: env.memory (min 0), env.table (funcref, min 0)
    let mut imp = vec![2];
    for (name, desc) in [("memory", &[0x02u8, 0x00, 0x00][..]), ("table", &[0x01u8, 0x70, 0x00, 0x00][..])] {
        imp.push(3); imp.extend_from_slice(b"env");
        imp.push(name.len() as u8); imp.extend_from_slice(name.as_bytes());
        imp.extend_from_slice(desc);
    }
    section(&mut m, 2, &imp);
    section(&mut m, 3, &[1, 0]); // one function of type 0
    section(&mut m, 7, &[1, 1, b'f', 0x00, 0]); // export "f" = function 0
    // code: the locals in runs of one type
    let mut runs: Vec<(u64, u8)> = Vec::new();
    for &ty in locals { match runs.last_mut() { Some(r) if r.1 == ty => r.0 += 1, _ => runs.push((1, ty)) } }
    let mut f = Vec::new();
    uleb(&mut f, runs.len() as u64);
    for (n, ty) in runs { uleb(&mut f, n); f.push(ty); }
    f.extend_from_slice(body);
    let mut code = vec![1];
    uleb(&mut code, f.len() as u64);
    code.extend_from_slice(&f);
    section(&mut m, 10, &code);
    m
}
