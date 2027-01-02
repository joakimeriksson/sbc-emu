//! System registers. Identity registers describe a Cortex-A72 (BCM2711) reduced to what this
//! emulator implements; everything else that software may write is stored and read back.
use crate::cpu::Cpu;
use std::collections::BTreeMap;

/// Register key: op0:op1:CRn:CRm:op2, the same 16 bits as instruction bits 20..5.
pub const fn key(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    (op0 << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2
}

macro_rules! regs { ($($name:ident = $a:literal,$b:literal,$c:literal,$d:literal,$e:literal;)*) => {
    $(pub const $name: u32 = key($a, $b, $c, $d, $e);)*
} }
regs! {
    MIDR_EL1 = 3,0,0,0,0; MPIDR_EL1 = 3,0,0,0,5; REVIDR_EL1 = 3,0,0,0,6;
    ID_AA64PFR0_EL1 = 3,0,0,4,0; ID_AA64DFR0_EL1 = 3,0,0,5,0; ID_AA64ISAR0_EL1 = 3,0,0,6,0;
    ID_AA64MMFR0_EL1 = 3,0,0,7,0; CCSIDR_EL1 = 3,1,0,0,0; CLIDR_EL1 = 3,1,0,0,1;
    CSSELR_EL1 = 3,2,0,0,0; CTR_EL0 = 3,3,0,0,1; DCZID_EL0 = 3,3,0,0,7;
    SCTLR_EL1 = 3,0,1,0,0; CPACR_EL1 = 3,0,1,0,2; SCTLR_EL2 = 3,4,1,0,0; SCTLR_EL3 = 3,6,1,0,0;
    HCR_EL2 = 3,4,1,1,0; SCR_EL3 = 3,6,1,1,0;
    TTBR0_EL1 = 3,0,2,0,0; TTBR1_EL1 = 3,0,2,0,1; TCR_EL1 = 3,0,2,0,2;
    TTBR0_EL2 = 3,4,2,0,0; TCR_EL2 = 3,4,2,0,2; TTBR0_EL3 = 3,6,2,0,0; TCR_EL3 = 3,6,2,0,2;
    SPSR_EL1 = 3,0,4,0,0; ELR_EL1 = 3,0,4,0,1; SP_EL0 = 3,0,4,1,0; SPSEL = 3,0,4,2,0;
    CURRENTEL = 3,0,4,2,2; NZCV = 3,3,4,2,0; DAIF = 3,3,4,2,1; FPCR = 3,3,4,4,0; FPSR = 3,3,4,4,1;
    SPSR_EL2 = 3,4,4,0,0; ELR_EL2 = 3,4,4,0,1; SP_EL1 = 3,4,4,1,0;
    SPSR_EL3 = 3,6,4,0,0; ELR_EL3 = 3,6,4,0,1; SP_EL2 = 3,6,4,1,0;
    ESR_EL1 = 3,0,5,2,0; ESR_EL2 = 3,4,5,2,0; ESR_EL3 = 3,6,5,2,0;
    FAR_EL1 = 3,0,6,0,0; FAR_EL2 = 3,4,6,0,0; FAR_EL3 = 3,6,6,0,0; PAR_EL1 = 3,0,7,4,0;
    MAIR_EL1 = 3,0,10,2,0;
    TPIDR_EL0 = 3,3,13,0,2; TPIDRRO_EL0 = 3,3,13,0,3; TPIDR_EL1 = 3,0,13,0,4;
    VBAR_EL1 = 3,0,12,0,0; VBAR_EL2 = 3,4,12,0,0; VBAR_EL3 = 3,6,12,0,0;
    CNTFRQ_EL0 = 3,3,14,0,0; CNTPCT_EL0 = 3,3,14,0,1; CNTVCT_EL0 = 3,3,14,0,2;
    CNTP_TVAL_EL0 = 3,3,14,2,0; CNTP_CTL_EL0 = 3,3,14,2,1; CNTP_CVAL_EL0 = 3,3,14,2,2;
    CNTV_TVAL_EL0 = 3,3,14,3,0; CNTV_CTL_EL0 = 3,3,14,3,1; CNTV_CVAL_EL0 = 3,3,14,3,2;
    CNTVOFF_EL2 = 3,4,14,0,3;
}

/// One generic timer (EL1 physical or virtual).
#[derive(Clone, Copy, Debug, Default)]
pub struct Timer {
    pub ctl: u64,
    pub cval: u64,
}
impl Timer {
    /// Level of the timer's interrupt output at counter value `now`.
    #[inline]
    pub fn firing(&self, now: u64) -> bool {
        self.ctl & 1 != 0 && self.ctl & 2 == 0 && now >= self.cval
    }
}

#[derive(Default)]
pub struct SysRegs {
    pub mpidr: u64,
    pub cpacr_el1: u64,
    pub hcr_el2: u64,
    pub scr_el3: u64,
    pub ttbr0: [u64; 4],
    pub ttbr1_el1: u64,
    pub tcr: [u64; 4],
    pub par_el1: u64,
    pub cntfrq: u64,
    /// physical counter value at the last refresh (see `refresh_counter`)
    pub cnt: u64,
    /// virtual time: `time_base_ns` at retired-instruction count `time_base_instret`, then one
    /// nanosecond per retired instruction (the machine moves the base when it skips idle time)
    pub time_base_ns: u64,
    pub time_base_instret: u64,
    /// The latest time (ns) another core has read from the counter, for machines whose cores take
    /// turns on one host thread, each on its own clock (a core runs its turn from the round's
    /// start, so its clock can be behind a time another core already read). This core reads the
    /// counter as at least that: the system counter is one clock for all cores and must not run
    /// backwards between them (Linux's arm64 vDSO has no guard against it: a counter one cycle
    /// behind the timekeeper's makes `clock_gettime` jump (mult mod 256) x 2^32 ns ahead, 365 s
    /// at 19.2 MHz before NTP adjusts mult). The core's own clock (its turn, its timers) is not
    /// moved: its counter reads stand still until it passes the floor. CNTx_CTL.ISTATUS and TVAL
    /// come from the floored counter while the timer's interrupt line follows the core's own
    /// clock, so ISTATUS can read 1 up to about one turn before the interrupt is raised. 0: no
    /// floor. Not saved; a machine sets it before each turn with `set_counter_floor`. A floor set
    /// in one-thread turns (under a debugger, say) stays after a switch to a thread per core, but
    /// does nothing there: the threaded clock starts at or after it (`threaded_start_ns`).
    pub counter_floor_ns: u64,
    /// The latest time (ns) this core accessed a counter or timer register at (any CRn 14
    /// register: CNTFRQ and CNTKCTL too, which only makes the other cores' floors a little later
    /// than needed). See `counter_reads_after_restore` for a restored machine.
    pub counter_read_ns: u64,
    /// a timer register was written: the machine must re-evaluate interrupt lines
    pub timers_changed: bool,
    pub cntvoff: u64,
    pub ptimer: Timer,
    pub vtimer: Timer,
    /// TPIDR_EL0, TPIDRRO_EL0, TPIDR_EL1 (thread pointers: hot, read natively by the JIT)
    pub tpidr: [u64; 3],
    pub other: BTreeMap<u32, u64>,
    /// registers read or written that have no model (first access order), for diagnostics
    pub unknown: Vec<u32>,
}

/// The AArch32 identification registers (ID_PFR0_EL1 .. MVFR2_EL1: op0 3, op1 0, CRn 0,
/// CRm 1-3), as EL1 reads them to describe AArch32 EL0. They describe the Cortex-A72's AArch32
/// state reduced to what `arm-a32` implements: ARMv7-A with the virtualization extensions'
/// integer divide, VFPv4-D32 and Advanced SIMD, and of ARMv8's AArch32 additions the
/// load-acquire/store-release family and SEVL (not VSEL/VRINT/VMAXNM or CRC32); no SWP, no
/// ThumbEE.
fn aarch32_id(k: u32) -> Option<u64> {
    // CRm (bits 6:3) 1..3 and op2 (bits 2:0): 0x08..0x1f
    if k & !0x7f != key(3, 0, 0, 0, 0) || !(0x08..0x20).contains(&(k & 0x7f)) {
        return None;
    }
    Some(match k & 0x7f {
        0x08 => 0x0000_0131, // ID_PFR0: A32, T32 (Thumb-2), trivial Jazelle
        0x09 => 0x0001_1011, // ID_PFR1: Security, generic timer, ...
        0x0a => 0x0000_0066, // ID_DFR0: ARMv8 debug (CP14), no PMU, no trace
        0x0c => 0x1020_1105, // ID_MMFR0..3 (as the A72)
        0x0d => 0x4000_0000,
        0x0e => 0x0126_0000,
        0x0f => 0x0210_2211,
        0x10 => 0x0210_1110, // ID_ISAR0: SDIV/UDIV in A32 and T32, no SWP
        0x11 => 0x1311_2111,
        0x12 => 0x2123_2042, // ID_ISAR2: LoadStore 2 (LDA/STL and the acquire/release exclusives)
        0x13 => 0x0111_2131,
        0x14 => 0x0001_1142,
        0x15 => 0x0000_0001, // ID_ISAR5: SEVL (no CRC32, no crypto)
        0x18 => 0x1011_0222, // MVFR0: VFPv4 double, D32, Advanced SIMD registers
        0x19 => 0x1111_1111, // MVFR1: Advanced SIMD integer/float/FMA, VFP FMA, FTZ, DN
        _ => 0,              // ID_AFR0, ID_MMFR4, MVFR2, reserved
    })
}

/// Before core `k`'s turn on a machine whose cores take turns on one host thread, each on its own
/// clock: its counter floor becomes the latest time any other core has read the counter at, so
/// the counter never runs backwards between cores (see `SysRegs::counter_floor_ns`).
pub fn set_counter_floor(cpus: &mut [Cpu], k: usize) {
    let floor = cpus.iter().enumerate().filter(|&(j, _)| j != k).map(|(_, c)| c.sys.counter_read_ns).max().unwrap_or(0);
    cpus[k].sys.counter_floor_ns = floor;
}

/// After a snapshot is loaded (machine time `now`): what the cores read from the counter before
/// it is not in it, but no core read it later than its own clock had reached, nor than `now`.
/// That bound becomes every core's last read and its floor, so no core reads the counter behind a
/// value read before the snapshot (a core that finished its turn before the snapshot is up to a
/// turn ahead of `now`), and no floor from before the load (a machine that restores into its
/// existing cores) is left behind.
pub fn counter_reads_after_restore(cpus: &mut [Cpu], now: u64) {
    let latest = cpus.iter().map(|c| c.now_ns()).fold(now, u64::max);
    for c in cpus.iter_mut() { (c.sys.counter_read_ns, c.sys.counter_floor_ns) = (latest, latest); }
}

/// Where the clock of a threaded run starts, on a machine whose cores took turns on one thread
/// until now (machine time `now`): at the furthest any core's own clock has reached. A core that
/// finished its turn is up to a turn ahead of `now` and may have read the counter there, and its
/// own reads are not in its floor; no read is later than that bound (see
/// `counter_reads_after_restore`), so started there, no core reads the counter behind a read made
/// before the switch, its own included, and no core's clock runs backwards.
pub fn threaded_start_ns(cpus: &[Cpu], now: u64) -> u64 { cpus.iter().map(|c| c.now_ns()).fold(now, u64::max) }

/// Tests of the boards' counter floor: a loop for two cores, entered with x0 = this core's
/// 8-byte slot, 16-byte aligned for core 0 and 8 past that for core 1 (the other's slot is
/// `x0 ^ 8`, and the count is at the pair's base + 16). Each pass loads the other core's last
/// counter read from its slot, reads CNTVCT_EL0, counts a read below that at base + 16, and
/// stores its own read in its slot.
#[doc(hidden)]
pub const COUNTER_TEST_LOOP: [u32; 12] = [
    0xaa00_03e6, // mov x6, x0: this core's slot
    0xd27d_0007, // eor x7, x0, #8: the other's
    0x927c_ec02, // and x2, x0, #~0xf: the pair's base
    0xf940_00e3, // loop: ldr x3, [x7]
    0xd53b_e041, // mrs x1, cntvct_el0
    0xeb03_003f, // cmp x1, x3
    0x5400_0082, // b.hs ok
    0xf940_0844, // ldr x4, [x2, #16]
    0x9100_0484, // add x4, x4, #1
    0xf900_0844, // str x4, [x2, #16]
    0xf900_00c1, // ok: str x1, [x6]
    0x17ff_fff8, // b loop
];

/// Counter ticks at `ns` nanoseconds for frequency `frq` (exact; 54 MHz avoids 128-bit math).
#[inline]
pub fn count_at(ns: u64, frq: u64) -> u64 {
    // the common frequencies without a 128-bit division (the same value: ns = q * 500 + r, so
    // ns * 27 / 500 = q * 27 + r * 27 / 500, and likewise 24 MHz is 3 / 125 of a ns)
    match frq {
        54_000_000 => ns / 500 * 27 + ns % 500 * 27 / 500,
        24_000_000 => ns / 125 * 3 + ns % 125 * 3 / 125,
        _ => (ns as u128 * frq as u128 / 1_000_000_000) as u64,
    }
}

impl Cpu {
    /// Virtual time now, in ns.
    #[inline]
    pub fn now_ns(&self) -> u64 {
        if let Some((t0, off)) = self.wall_clock { return (t0.elapsed().as_nanos() as i64 + off).max(0) as u64; }
        self.sys.time_base_ns + (self.instret - self.sys.time_base_instret)
    }

    /// Bring `sys.cnt` up to the current virtual time.
    #[inline]
    pub fn refresh_counter(&mut self) { self.sys.cnt = count_at(self.now_ns(), self.sys.cntfrq); }

    /// The guest reads or writes a counter or timer register: the counter as of now, or as of
    /// `counter_floor_ns` if that is later (see there).
    fn counter_access(&mut self) {
        let now = self.now_ns().max(self.sys.counter_floor_ns);
        self.sys.cnt = count_at(now, self.sys.cntfrq);
        self.sys.counter_read_ns = self.sys.counter_read_ns.max(now);
    }

    pub(crate) fn read_sysreg(&mut self, k: u32) -> u64 {
        #[cfg(target_arch = "wasm32")]
        if k == FPSR && self.el == 0 { crate::jit_wasm_fp::flags_wanted(); }
        if (k >> 7) & 15 == 14 { self.counter_access(); }
        let s = &self.sys;
        match k {
            MIDR_EL1 => self.profile.midr,
            MPIDR_EL1 => 0x8000_0000 | s.mpidr,
            REVIDR_EL1 => 0,
            // EL0 AArch64 and AArch32 (32-bit programs, see aarch32.rs), EL1..EL3 AArch64 only,
            // FP and AdvSIMD implemented, no GIC system registers
            ID_AA64PFR0_EL1 => 0x1112 | if self.profile.gic_sysregs { 1 << 24 } else { 0 }
                | if self.profile.csv3 { 1 << 60 } else { 0 },
            ID_AA64DFR0_EL1 => 0x0000_0006,
            // no AES/SHA/CRC32/atomics
            // CRC32 (as the Pi 4's Cortex-A72; no crypto extension on the BCM2711)
            ID_AA64ISAR0_EL1 => (1 << 16) | if self.crypto { (1 << 12) | (1 << 8) | (2 << 4) } else { 0 },
            // 40-bit PA, 16-bit ASID; the 4 KiB granule, and the 16 KiB one where the profile has
            // it (TGran16 = 1: the Raspberry Pi 5's kernel_2712.img uses 16 KiB pages); no 64 KiB
            // granule (TGran64 = 0xf)
            ID_AA64MMFR0_EL1 => 0x0f00_0022 | if self.profile.granule16 { 1 << 20 } else { 0 },
            CTR_EL0 => 0x8444_c004,
            // block size 64 bytes; DZP = 1 where DC ZVA traps (SCTLR_EL1.DZE = 0 at EL0)
            DCZID_EL0 => 4 | (self.el0_zva_prohibited() as u64) << 4,
            CLIDR_EL1 => 0x0a20_0023,
            CCSIDR_EL1 => 0x701f_e01a,
            SCTLR_EL1 => self.sctlr[1],
            SCTLR_EL2 => self.sctlr[2],
            SCTLR_EL3 => self.sctlr[3],
            CPACR_EL1 => s.cpacr_el1,
            HCR_EL2 => s.hcr_el2,
            SCR_EL3 => s.scr_el3,
            TTBR0_EL1 => s.ttbr0[1],
            TTBR0_EL2 => s.ttbr0[2],
            TTBR0_EL3 => s.ttbr0[3],
            TTBR1_EL1 => s.ttbr1_el1,
            TCR_EL1 => s.tcr[1],
            TCR_EL2 => s.tcr[2],
            TCR_EL3 => s.tcr[3],
            PAR_EL1 => s.par_el1,
            SPSR_EL1 => self.spsr[1],
            SPSR_EL2 => self.spsr[2],
            SPSR_EL3 => self.spsr[3],
            ELR_EL1 => self.elr[1],
            ELR_EL2 => self.elr[2],
            ELR_EL3 => self.elr[3],
            SP_EL0 => self.sp[0],
            TPIDR_EL0 => s.tpidr[0],
            TPIDRRO_EL0 => s.tpidr[1],
            TPIDR_EL1 => s.tpidr[2],
            SP_EL1 => self.sp[1],
            SP_EL2 => self.sp[2],
            SPSEL => self.spsel as u64,
            CURRENTEL => (self.el as u64) << 2,
            NZCV => self.nzcv as u64,
            DAIF => self.daif as u64,
            FPCR => self.fpcr,
            FPSR => self.fpsr | self.fpsr_nzcv,
            ESR_EL1 => self.esr[1],
            ESR_EL2 => self.esr[2],
            ESR_EL3 => self.esr[3],
            FAR_EL1 => self.far[1],
            FAR_EL2 => self.far[2],
            FAR_EL3 => self.far[3],
            VBAR_EL1 => self.vbar[1],
            VBAR_EL2 => self.vbar[2],
            VBAR_EL3 => self.vbar[3],
            CNTFRQ_EL0 => s.cntfrq,
            CNTPCT_EL0 => s.cnt,
            CNTVCT_EL0 => s.cnt.wrapping_sub(s.cntvoff),
            CNTVOFF_EL2 => s.cntvoff,
            CNTP_CTL_EL0 => timer_ctl(s.ptimer, s.cnt),
            CNTP_CVAL_EL0 => s.ptimer.cval,
            CNTP_TVAL_EL0 => s.ptimer.cval.wrapping_sub(s.cnt) as u32 as u64,
            CNTV_CTL_EL0 => timer_ctl(s.vtimer, s.cnt.wrapping_sub(s.cntvoff)),
            CNTV_CVAL_EL0 => s.vtimer.cval,
            CNTV_TVAL_EL0 => {
                s.vtimer.cval.wrapping_sub(s.cnt.wrapping_sub(s.cntvoff)) as u32 as u64
            }
            _ if aarch32_id(k).is_some() => aarch32_id(k).unwrap_or(0),
            _ => {
                if !self.sys.other.contains_key(&k) && !self.sys.unknown.contains(&k) {
                    self.sys.unknown.push(k);
                }
                self.sys.other.get(&k).copied().unwrap_or(0)
            }
        }
    }

    pub(crate) fn write_sysreg(&mut self, k: u32, v: u64) {
        #[cfg(target_arch = "wasm32")]
        if k == FPSR && self.el == 0 { crate::jit_wasm_fp::flags_wanted(); }
        if (k >> 7) & 15 == 14 { self.counter_access(); self.sys.timers_changed = true; }
        let flush = matches!(
            k,
            SCTLR_EL1
                | SCTLR_EL2
                | SCTLR_EL3
                | TTBR0_EL2
                | TTBR0_EL3
                | TCR_EL1
                | TCR_EL2
                | TCR_EL3
        );
        let s = &mut self.sys;
        match k {
            MIDR_EL1 | MPIDR_EL1 | REVIDR_EL1 | ID_AA64PFR0_EL1 | ID_AA64DFR0_EL1
            | ID_AA64ISAR0_EL1 | ID_AA64MMFR0_EL1 | CTR_EL0 | DCZID_EL0 | CLIDR_EL1
            | CCSIDR_EL1 | CURRENTEL | CNTPCT_EL0 | CNTVCT_EL0 => {}
            SCTLR_EL1 => self.sctlr[1] = v,
            SCTLR_EL2 => self.sctlr[2] = v,
            SCTLR_EL3 => self.sctlr[3] = v,
            CPACR_EL1 => s.cpacr_el1 = v,
            HCR_EL2 => s.hcr_el2 = v,
            SCR_EL3 => s.scr_el3 = v,
            TTBR0_EL1 => s.ttbr0[1] = v,
            TTBR0_EL2 => s.ttbr0[2] = v,
            TTBR0_EL3 => s.ttbr0[3] = v,
            TTBR1_EL1 => s.ttbr1_el1 = v,
            TCR_EL1 => s.tcr[1] = v,
            TCR_EL2 => s.tcr[2] = v,
            TCR_EL3 => s.tcr[3] = v,
            PAR_EL1 => s.par_el1 = v,
            SPSR_EL1 => self.spsr[1] = v,
            SPSR_EL2 => self.spsr[2] = v,
            SPSR_EL3 => self.spsr[3] = v,
            ELR_EL1 => self.elr[1] = v,
            ELR_EL2 => self.elr[2] = v,
            ELR_EL3 => self.elr[3] = v,
            SP_EL0 => self.sp[0] = v,
            TPIDR_EL0 => s.tpidr[0] = v,
            TPIDRRO_EL0 => s.tpidr[1] = v,
            TPIDR_EL1 => s.tpidr[2] = v,
            SP_EL1 => self.sp[1] = v,
            SP_EL2 => self.sp[2] = v,
            SPSEL => self.spsel = v & 1 != 0,
            NZCV => self.nzcv = (v as u32) & 0xf000_0000,
            DAIF => self.daif = (v as u32) & 0x3c0,
            FPCR => self.fpcr = v,
            FPSR => {
                self.fpsr = v & !crate::cpu::FPSR_NZCV;
                self.fpsr_nzcv = v & crate::cpu::FPSR_NZCV;
            }
            ESR_EL1 => self.esr[1] = v,
            ESR_EL2 => self.esr[2] = v,
            ESR_EL3 => self.esr[3] = v,
            FAR_EL1 => self.far[1] = v,
            FAR_EL2 => self.far[2] = v,
            FAR_EL3 => self.far[3] = v,
            VBAR_EL1 => self.vbar[1] = v & !0x7ff,
            VBAR_EL2 => self.vbar[2] = v & !0x7ff,
            VBAR_EL3 => self.vbar[3] = v & !0x7ff,
            CNTFRQ_EL0 => s.cntfrq = v & 0xffff_ffff,
            CNTVOFF_EL2 => s.cntvoff = v,
            CNTP_CTL_EL0 => s.ptimer.ctl = v & 3,
            CNTP_CVAL_EL0 => s.ptimer.cval = v,
            CNTP_TVAL_EL0 => s.ptimer.cval = s.cnt.wrapping_add(v as u32 as i32 as i64 as u64),
            CNTV_CTL_EL0 => s.vtimer.ctl = v & 3,
            CNTV_CVAL_EL0 => s.vtimer.cval = v,
            CNTV_TVAL_EL0 => {
                s.vtimer.cval = s
                    .cnt
                    .wrapping_sub(s.cntvoff)
                    .wrapping_add(v as u32 as i32 as i64 as u64)
            }
            _ => {
                if !s.other.contains_key(&k) && !s.unknown.contains(&k) {
                    s.unknown.push(k);
                }
                s.other.insert(k, v);
            }
        }
        if flush || (matches!(k, TTBR0_EL1 | TTBR1_EL1) && !crate::mmu::asid_tlb()) {
            self.tlb_flush();
        } else if matches!(k, TTBR0_EL1 | TTBR1_EL1) {
            // the TLB is ASID-tagged (mmu.rs); only the untagged micro-TLBs drop user pages
            self.utlb_ttbr_written();
        }
    }
}

fn timer_ctl(t: Timer, now: u64) -> u64 {
    t.ctl
        | if t.ctl & 1 != 0 && now >= t.cval {
            4
        } else {
            0
        }
}
