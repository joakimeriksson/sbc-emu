use emu_core::{Bus, Core, Trap};

/// Exception classes we raise (ESR_ELx.EC).
pub struct Exc;
impl Exc {
    pub const UNKNOWN: u32 = 0x00;
    pub const WFX: u32 = 0x01;
    pub const FP: u32 = 0x07;
    pub const ILLEGAL: u32 = 0x0e;
    pub const SVC: u32 = 0x15;
    pub const HVC: u32 = 0x16;
    pub const SMC: u32 = 0x17;
    pub const SYSREG: u32 = 0x18;
    pub const IABT_LOWER: u32 = 0x20;
    pub const IABT_SAME: u32 = 0x21;
    pub const PC_ALIGN: u32 = 0x22;
    pub const DABT_LOWER: u32 = 0x24;
    pub const DABT_SAME: u32 = 0x25;
    pub const SP_ALIGN: u32 = 0x26;
    pub const BRK: u32 = 0x3c;
}

/// FPSR's AArch32-only bits (FPSCR N, Z, C, V): `Cpu::fpsr_nzcv`.
pub(crate) const FPSR_NZCV: u64 = 0xf000_0000;

/// A `chain_until` that never runs out (the largest the generated code's signed test allows).
pub const UNBOUNDED: u64 = i64::MAX as u64;

/// Entries per micro-TLB (a power of two). At most 256: compiled code reaches the `Cpu`
/// fields laid out after the tables with short immediate offsets (512 breaks that).
pub(crate) const UT: usize = if cfg!(target_arch = "wasm32") { 512 } else { 256 };
/// The micro-TLBs are 2-way set associative: set `s` is entries `2s` (way 0, most recently
/// used) and `2s + 1`. Set of virtual address `va`, as its way-0 entry index: natively the
/// page number's low bits (`ubfx x, va, #12, #log2(UT / 2)` in generated code, entries 32
/// bytes apart). Pages P and P + 1 then never share a set, so a page-crossing access, whose
/// tag is that of its last byte, cannot hit the first page's set and needs no separate check.
/// Pages that differ only in high bits (a program's data and its mmap heap) do share one; the
/// native JIT refills a missing entry cheaply (`jit::h_tlb`). The browser's JIT has no such
/// refill (a miss runs the instruction in the interpreter), so there `UTLB_HASH` XOR-folds
/// the page number with itself shifted by 8, and its generated code checks page crossings.
pub(crate) const UTLB_HASH: bool = false;
#[inline(always)]
pub(crate) fn uti(va: u64) -> usize { ((if UTLB_HASH { va ^ (va >> 8) } else { va } >> 12) as usize & (UT / 2 - 1)) * 2 }
/// Micro-TLB tag of `va`'s page at exception level `el` (an entry's first word).
#[inline(always)]
pub(crate) fn utag(va: u64, el: u64) -> u64 { (va >> 12) | (el << 60) }
/// An empty micro-TLB entry: no tag has bits 52..59 set.
pub(crate) const UTLB_EMPTY: (u64, u64) = (u64::MAX, 0);

/// Snapshot key (beside `SNAP_AARCH32_CPSR`, not a system register encoding) of the event
/// register, present while it is set.
const SNAP_EVENT: u32 = 0x1_0001;
/// `code_pages`: lanes (cores) per page, a power of two dividing 64. The boards have up to 8
/// cores; the rest leaves room for cores that claim a new lane (a core rebuilt by PSCI CPU_ON
/// or a snapshot load keeps the old core's).
const CODE_LANES: usize = 16;
/// the lane every core past the others shares: never cleared
const LANE_SHARED: u8 = CODE_LANES as u8 - 1;
/// `Cpu::code_lane` before the core claimed one
const LANE_NONE: u8 = u8::MAX;

/// Board-selected CPU identity. ISA feature registers still advertise implemented features only.
#[derive(Clone, Copy, Debug)]
pub struct CpuProfile {
    pub midr: u64,
    pub gic_sysregs: bool,
    /// ID_AA64PFR0_EL1.CSV3: the core is not affected by Meltdown, so Linux has no Meltdown reason
    /// for kernel page-table isolation (KPTI). KASLR can still force KPTI on (cores without E0PD).
    /// An identity bit of the silicon, not an ISA feature: nothing to emulate.
    pub csv3: bool,
    /// ID_AA64MMFR0_EL1.TGran16: the 16 KiB translation granule is advertised. Only where a
    /// board's kernel needs it (the Raspberry Pi 5's `kernel_2712.img`); the A53, A57 and A72 do
    /// not have it, and the other profiles keep the 4 KiB-only view their boards were tested with.
    pub granule16: bool,
    /// The Armv8.1 LSE atomics (CAS, CASP, SWP, LDADD and the other LD<op>s) and Armv8.3 RCpc's
    /// LDAPR execute; without it they are UNDEFINED, as on an Armv8.0 core. Not advertised in
    /// ID_AA64ISAR0/1 (a guest kernel then keeps its LL/SC atomics, which the JIT compiles; the
    /// interpreter runs these): what a userland built for the core (`-mcpu=cortex-a55`) uses
    /// unconditionally, Pollen's Yocto image for one.
    pub v81_atomics: bool,
    /// FEAT_DotProd's SDOT and UDOT execute (Armv8.2; otherwise UNDEFINED). Not advertised in
    /// ID_AA64ISAR0, like the atomics: for programs built for the core.
    pub dotprod: bool,
}
impl CpuProfile {
    pub const CORTEX_A72: Self = Self { midr: 0x410f_d083, gic_sysregs: false, csv3: false, granule16: false, v81_atomics: false, dotprod: false };
    /// Cortex-A53 r0p4 (the BCM2837's cores): ARMv8.0 like the A72, no GIC system registers.
    pub const CORTEX_A53: Self = Self { midr: 0x410f_d034, gic_sysregs: false, csv3: false, granule16: false, v81_atomics: false, dotprod: false };
    /// Reduced A55 profile: no LSE/FP16/RAS advertised until those features exist.
    pub const CORTEX_A55: Self = Self { midr: 0x412f_d050, gic_sysregs: true, csv3: false, granule16: false, v81_atomics: false, dotprod: false };
    /// Cortex-A55 r2p0 as the RK3566 has it: the reduced A55 with the LSE atomics, LDAPR and
    /// the dot products, which programs built for the A55 (Pollen's Microduck image) use.
    pub const CORTEX_A55_RK3566: Self = Self { midr: 0x412f_d050, gic_sysregs: true, csv3: false, granule16: false, v81_atomics: true, dotprod: true };
    /// Cortex-A76 r4p0 (the RK3588's big cores), with the same reduced feature set as the A55.
    pub const CORTEX_A76: Self = Self { midr: 0x414f_d0b0, gic_sysregs: true, csv3: false, granule16: false, v81_atomics: false, dotprod: false };
    /// Cortex-A76 r4p1 as the BCM2712 (Raspberry Pi 5) has it: the board's MIDR (`/proc/cpuinfo`
    /// on a Pi 5: variant 0x4, part 0xd0b, revision 1), a GIC-400 (GICv2) beside it, so no GIC
    /// system registers (ID_AA64PFR0_EL1.GIC = 0, as for the A72 and A53 profiles); CSV3 as on the
    /// silicon (the A76 TRM's ID_AA64PFR0_EL1.CSV3 = 1: not affected by Meltdown).
    pub const CORTEX_A76_GIC400: Self = Self { midr: 0x414f_d0b1, gic_sysregs: false, csv3: true, granule16: true, v81_atomics: false, dotprod: false };
    /// Cortex-A78AE identity with the core's implemented ISA feature set. CSV3 as on the silicon
    /// (TRM: ID_AA64PFR0_EL1.CSV3 = 1): Meltdown reads "Not affected", as on the board. The direct
    /// boot passes no KASLR seed, so the kernel then also skips KPTI; a board booted through UEFI
    /// gets a seed, and KASLR forces KPTI on there (the A78AE has no E0PD).
    pub const CORTEX_A78AE: Self = Self { midr: 0x410f_d421, gic_sysregs: true, csv3: true, granule16: false, v81_atomics: false, dotprod: false };
}

pub struct Cpu {
    pub x: [u64; 31],
    /// SP_EL0..SP_EL3
    pub sp: [u64; 4],
    pub pc: u64,
    /// N Z C V in bits 31..28, as in the NZCV register
    pub nzcv: u32,
    /// D A I F in bits 9..6, as in the DAIF register
    pub daif: u32,
    pub el: u8,
    /// SPSel: true = SP_ELx, false = SP_EL0
    pub spsel: bool,
    pub elr: [u64; 4],
    pub spsr: [u64; 4],
    pub esr: [u64; 4],
    pub far: [u64; 4],
    pub vbar: [u64; 4],
    pub sctlr: [u64; 4],
    pub v: [u128; 32],
    pub fpcr: u64,
    /// FPSR without bits 31:28. The JIT keeps it in the host's FPSR while compiled code runs.
    pub fpsr: u64,
    /// FPSR bits 31:28: an AArch32 program's FPSCR N, Z, C, V, kept while AArch64 code runs
    /// (which never changes them). Apart from `fpsr`, because a host without AArch32 treats
    /// them as RES0 and would drop them.
    pub fpsr_nzcv: u64,
    pub sys: crate::sysreg::SysRegs,
    pub irq: bool,
    pub fiq: bool,
    pub instret: u64,
    /// exclusive monitor: the address of the last LDXR while `excl_armed` is 1 (plain fields,
    /// so JIT-generated code can read and write the reservation; see `excl()`)
    pub(crate) excl_addr: u64,
    /// 1 while the monitor holds a reservation (read by JIT-generated stores)
    pub excl_armed: u64,
    /// `brk` returns Trap::Brk instead of taking an exception (bare-metal tests)
    pub brk_to_host: bool,
    /// `smc` (and `hvc`) go to the host as firmware calls instead of EL3/EL2 vectors
    pub firmware_calls_to_host: bool,
    pub(crate) cur_insn: u32,
    pub(crate) tlb: Option<Box<[crate::mmu::TlbEntry]>>,
    /// Host pointer to guest RAM at physical address `ram_base` (and its length): set by the
    /// machine so RAM accesses can bypass the bus. The machine guarantees the buffer outlives
    /// the core and is never moved or resized. The micro-TLBs, the JITs and `code_pages` work in
    /// RAM offsets (physical address - `ram_base`); the bus always sees physical addresses.
    pub ram: *mut u8,
    pub ram_len: u64,
    /// Physical address of RAM's first byte: 0 on the Pi 4 and RK3588, 0x8000_0000 on Tegra.
    pub ram_base: u64,
    /// micro-TLBs for the RAM fast path: [fetch, read, write] = (tag, physical page)
    /// micro-TLBs for fetch, read and write: direct-mapped on the VA page, (tag, physical page)
    pub(crate) utlb: [[(u64, u64); UT]; 3],
    /// the ASID the micro-TLBs' EL0 lower-half entries belong to (see `utlb_ttbr_written`)
    pub(crate) utlb_asid: u16,
    /// 0 while the micro-TLBs' EL0 entries belong to the current ASID, else a bit that makes
    /// unprivileged (LDTR/STTR) probes miss: Linux's software PAN parks the reserved ASID 0
    pub(crate) utlb_unpriv: u64,
    /// Kinds of lower-half (VA bit 55 clear, TTBR0) micro-TLB entries that may be present, a
    /// superset of what is there: bit 0 EL0-tagged entries (EL0 accesses and EL1's LDTR/STTR),
    /// bit 1 entries of EL1 and up (EL1's own accesses to user memory, its code and data in
    /// the lower half). Set by `utlb_fill`, the only way an entry gets in (the generated code
    /// only reads the tables); cleared by the scans and flushes that drop every entry of a
    /// kind. A TTBR write skips its scan when none of the kinds it drops can be there.
    pub(crate) utlb_low: u8,
    /// TTBR0/TTBR1_EL1 writes that kept the ASID-tagged TLB, and how many of them scanned the
    /// micro-TLBs (`utlb_ttbr_stats`)
    pub(crate) ttbr_writes: u64,
    pub(crate) utlb_scans: u64,
    /// per address half (VA bit 55): the range [lo, hi) covered by translations cached from
    /// block descriptors since the last full flush. A block is cached as separate 4 KiB
    /// entries but invalidated with one TLBI (Linux does that for huge pages), so a by-VA
    /// TLBI inside this range flushes everything.
    pub(crate) tlb_blocks: [(u64, u64); 2],
    /// block JIT (AArch64 hosts, x86-64 Linux, WebAssembly); None = interpreter only
    pub jit: Option<Box<crate::jit::Jit>>,
    /// Physical pages the cores of this machine may hold compiled code from: per page one bit
    /// per core (`CODE_LANES` lanes, `code_lane`), shared by the cores (`code_page_map`). IC
    /// IVAU on a page without any bit drops nothing anywhere, so it skips the cross-core
    /// broadcast. None: every IC IVAU is broadcast.
    pub code_pages: Option<std::sync::Arc<[std::sync::atomic::AtomicU64]>>,
    /// This core's lane in `code_pages` (claimed at its first compile; `LANE_NONE` until then)
    pub(crate) code_lane: u8,
    pub(crate) jit_bus: Option<*mut dyn emu_core::Bus>,
    pub(crate) jit_trap: Option<Trap>,
    /// JIT verify mode: (RAM offset, previous bytes) of every store, for rollback
    pub(crate) store_log: Option<Vec<(usize, Vec<u8>)>>,
    /// Block chaining (native JIT): compiled blocks jump straight into their successors while
    /// `instret < chain_until` (0, the default, never chains); the caller sets it to the next
    /// instant it must look at the machine (budget end, device deadline). Generated code tests
    /// `instret - chain_until` for its sign, so a budget is at most `UNBOUNDED`.
    pub chain_until: u64,
    /// set when an instruction run inside a block may need the machine's attention (device
    /// access, system register, exception level change, ...): the chain stops after the block
    pub(crate) chain_stop: bool,
    /// the native JIT's block dispatcher, exit stub and the stubs that call the interpreter and
    /// refill a micro-TLB (code addresses)
    pub(crate) jit_disp: u64,
    pub(crate) jit_exit: u64,
    pub(crate) jit_interp: u64,
    pub(crate) jit_refill: u64,
    /// the last `Trap::Wait` came from `wfe` (true) or `wfi` (false)
    pub last_wfe: bool,
    /// the event register: set by SEV/SEVL, consumed by the next WFE (which then does not wait)
    pub event: bool,
    /// multi-threaded run: cores execute in parallel on shared memory, so barriers and
    /// acquire/release become host fences and store-exclusive a compare-and-swap
    pub mt: bool,
    /// multi-threaded run: virtual time is the host's monotonic clock since `.0` plus `.1` ns,
    /// the same for every core (instruction counts would let a fast core's clock run ahead)
    pub wall_clock: Option<(std::time::Instant, i64)>,
    /// value and size the last load-exclusive read (the compare value for `mt` store-exclusive)
    pub(crate) excl_val: u128,
    /// an instruction-cache invalidation ran (a physical page, or u64::MAX for all): other
    /// cores with their own JIT must drop that code too (the machine takes it)
    pub ic_bcast: Option<u64>,
    /// the optional Cryptographic Extension (AES, SHA-1, SHA-256, PMULL): off on a Pi 4
    pub crypto: bool,
    /// debugging: run the interpreter only (breakpoints and single steps see every instruction)
    pub jit_off: bool,
    /// the interpreter is running a block that is not hot yet, up to its end
    pub(crate) interp_run: bool,
    /// debugger watchpoints: (address, length, kind: 1 write, 2 read, 3 access); interpreter
    /// only (`jit_off`)
    pub watch: Vec<(u64, u64, u8)>,
    /// the access that hit a watchpoint: (address, kind of the access)
    pub watch_hit: Option<(u64, u8)>,
    /// an inner-shareable TLBI ran: the other cores must do the same (`Cpu::tlb_invalidate`
    /// operand: a VA, or u64::MAX for everything); the machine takes it
    pub tlbi_bcast: Option<u64>,
    /// Immutable board configuration; existing Pi snapshots retain their original format.
    /// Boards must reconstruct this profile before loading architectural state.
    pub profile: CpuProfile,
    /// PSTATE.nRW: a 32-bit program runs at EL0 (its state is in `a32`, see `aarch32.rs`)
    pub aarch32: bool,
    /// the AArch32 EL0 core, created at the first return to a 32-bit program
    pub(crate) a32: Option<Box<arm_a32::Cpu>>,
    /// a cycle-approximate timing model (`timing.rs`): when set, the interpreter runs every
    /// instruction (no JIT) and `instret` advances by modelled virtual time, not by one per
    /// instruction
    pub timing: Option<Box<crate::timing::Core>>,
    /// the descriptor addresses of the last table walk (for the timing model's TLB misses)
    pub(crate) walk_trace: [u64; 4],
    pub(crate) walk_n: u8,
    /// a timing marker the guest just executed (`timing::MARK_ON` ..), for the machine to take
    pub timing_mark: Option<u8>,
}

// SAFETY: `ram` is only dereferenced by the core that owns it; see the field documentation.
unsafe impl Send for Cpu {}

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Cpu {
    /// A core out of reset at EL3, MMU off, all interrupts masked.
    pub fn new() -> Self {
        Cpu {
            profile: CpuProfile::CORTEX_A72,
            x: [0; 31],
            sp: [0; 4],
            pc: 0,
            nzcv: 0,
            daif: 0xf << 6,
            el: 3,
            spsel: true,
            elr: [0; 4],
            spsr: [0; 4],
            esr: [0; 4],
            far: [0; 4],
            vbar: [0; 4],
            sctlr: [0x30c5_0838; 4],
            v: [0; 32],
            fpcr: 0,
            fpsr: 0,
            fpsr_nzcv: 0,
            sys: crate::sysreg::SysRegs::default(),
            irq: false,
            fiq: false,
            instret: 0,
            excl_addr: 0,
            excl_armed: 0,
            brk_to_host: false,
            firmware_calls_to_host: false,
            cur_insn: 0,
            tlb: None, ram: std::ptr::null_mut(), ram_len: 0, ram_base: 0, utlb: [[UTLB_EMPTY; UT]; 3], utlb_asid: 0, utlb_unpriv: 0, utlb_low: 0, ttbr_writes: 0, utlb_scans: 0, tlb_blocks: [(u64::MAX, 0); 2], jit: None, code_pages: None, code_lane: LANE_NONE, jit_bus: None, jit_trap: None, store_log: None, chain_until: 0, chain_stop: false, jit_disp: 0, jit_exit: 0, jit_interp: 0, jit_refill: 0, last_wfe: false, event: false, tlbi_bcast: None, jit_off: false, interp_run: false, watch: Vec::new(), watch_hit: None, crypto: false, mt: false, wall_clock: None, excl_val: 0, ic_bcast: None, aarch32: false, a32: None, timing: None, walk_trace: [0; 4], walk_n: 0, timing_mark: None,
        }
    }

    #[inline]
    pub fn xr(&self, r: u32) -> u64 {
        if r == 31 {
            0
        } else {
            self.x[r as usize]
        }
    }
    #[inline]
    pub fn set_x(&mut self, r: u32, v: u64) {
        if r != 31 {
            self.x[r as usize] = v;
        }
    }
    #[inline]
    fn sp_index(&self) -> usize {
        if self.spsel {
            self.el as usize
        } else {
            0
        }
    }
    #[inline]
    pub fn cur_sp(&self) -> u64 {
        self.sp[self.sp_index()]
    }
    #[inline]
    pub fn set_cur_sp(&mut self, v: u64) {
        let i = self.sp_index();
        self.sp[i] = v;
    }
    /// register-or-SP read (r = 31 means SP)
    #[inline]
    pub fn xsp(&self, r: u32) -> u64 {
        if r == 31 {
            self.cur_sp()
        } else {
            self.x[r as usize]
        }
    }
    #[inline]
    pub fn set_xsp(&mut self, r: u32, v: u64) {
        if r == 31 {
            self.set_cur_sp(v)
        } else {
            self.x[r as usize] = v
        }
    }

    /// PSTATE packed as SPSR (AArch64 state).
    pub fn pstate(&self) -> u64 {
        (self.nzcv as u64) | (self.daif as u64) | ((self.el as u64) << 2) | (self.spsel as u64)
    }
    pub fn set_pstate(&mut self, v: u64) {
        self.nzcv = (v as u32) & 0xf000_0000;
        self.daif = (v as u32) & 0x3c0;
        self.el = ((v >> 2) & 3) as u8;
        self.spsel = v & 1 != 0;
    }

    pub fn mmu_on(&self) -> bool {
        self.sctlr[self.el.max(1) as usize] & 1 != 0
    }

    /// Highest implemented EL that an exception from `el` may target for a lower-EL routing.
    /// Take an exception to `target` EL. `ret` is the preferred return address; `vec` is the
    /// vector offset within a group (0 sync, 0x80 IRQ, 0x100 FIQ, 0x180 SError).
    pub fn take_exception(&mut self, target: u8, vec: u64, ret: u64) {
        let t = target as usize;
        // from a 32-bit program: its registers return to their AArch64 places first
        let (pstate, lower) = if self.aarch32 { (self.leave_aarch32(), 0x600) } else { (self.pstate(), 0x400) };
        let group = if target > self.el {
            lower
        } else if self.spsel {
            0x200
        } else {
            0
        };
        self.spsr[t] = pstate;
        self.elr[t] = ret;
        self.el = target;
        self.spsel = true;
        self.daif = 0xf << 6;
        self.set_excl(None);
        self.pc = self.vbar[t].wrapping_add(group + vec);
    }

    /// Synchronous exception with syndrome. Routes EL0 exceptions to EL1.
    pub fn sync_exception(&mut self, ec: u32, iss: u32, ret: u64, far: Option<u64>) -> Trap {
        self.sync_exception_to(self.el.max(1), ec, iss, ret, far)
    }
    pub fn sync_exception_to(
        &mut self,
        target: u8,
        ec: u32,
        iss: u32,
        ret: u64,
        far: Option<u64>,
    ) -> Trap {
        let t = target as usize;
        // IL = 1: 32-bit instruction
        self.esr[t] = ((ec as u64) << 26) | (1 << 25) | (iss as u64 & 0x1ff_ffff);
        if let Some(f) = far {
            self.far[t] = f;
        }
        self.take_exception(target, 0, ret);
        Trap::Exception(ec, target)
    }

    pub fn undefined(&mut self) -> Trap {
        if undef_log() { eprintln!("[a64] UNDEFINED {:08x} at {:#x} (EL{})", self.cur_insn, self.pc, self.el); }
        self.sync_exception(Exc::UNKNOWN, 0, self.pc, None)
    }

    fn check_interrupts(&mut self) -> Option<Trap> {
        // FIQ first, then IRQ. Without SCR routing interrupts go to EL1 (or stay at EL2/EL3).
        let scr = self.sys.scr_el3;
        for (kind, pending, mask_bit, route) in [
            (1u8, self.fiq, 6, scr & 4 != 0),
            (0u8, self.irq, 7, scr & 2 != 0),
        ] {
            if !pending {
                continue;
            }
            let target = if route { 3 } else { self.el.max(1) };
            let masked = target == self.el && self.daif & (1 << mask_bit) != 0;
            if target < self.el || masked {
                continue;
            }
            let vec = if kind == 1 { 0x100 } else { 0x80 };
            self.take_exception(target, vec, self.pc);
            return Some(Trap::Interrupt(kind, target));
        }
        None
    }
}

impl Core for Cpu {
    fn step(&mut self, bus: &mut dyn Bus) -> Result<(), Trap> {
        if self.irq || self.fiq {
            if let Some(t) = self.check_interrupts() {
                self.interp_run = false;
                if self.timing.is_some() { self.timing_exception(); }
                return Err(t);
            }
        }
        if self.aarch32 {
            return self.step_aarch32(bus);
        }
        if self.jit.is_some() && !self.jit_off && self.timing.is_none() {
            if !self.interp_run {
                if let Some(r) = self.jit_step(bus) {
                    return r;
                }
            }
            // interpreting a cold block: until a branch (or an exception) leaves the straight line
            let pc = self.pc;
            let r = self.exec_one(bus);
            if self.pc != pc.wrapping_add(4) || r.is_err() { self.interp_run = false; }
            return r;
        }
        self.exec_one(bus)
    }
    fn pc(&self) -> u64 {
        self.pc
    }
    fn instret(&self) -> u64 {
        self.instret
    }
    fn set_irq(&mut self, irq: bool, fiq: bool) {
        self.irq = irq;
        self.fiq = fiq;
    }
}

impl Cpu {
    /// Architectural state for a snapshot (TLBs are rebuilt on demand and not saved).
    pub fn save_state(&self, w: &mut emu_core::snap::W) {
        w.tag("cpu-v1");
        // a 32-bit program running: its registers in their AArch64 places, its CPSR in `other`
        let (mut x, mut v, mut fpsr, mut fpcr, mut pc) = (self.x, self.v, self.fpsr | self.fpsr_nzcv, self.fpcr, self.pc);
        let mut cpsr = None;
        if let (true, Some(a)) = (self.aarch32, self.a32.as_ref()) {
            for (x, r) in x.iter_mut().zip(a.r.iter()).take(15) { *x = *r as u64; }
            for n in 0..16 { v[n] = a.vfp.d[2 * n] as u128 | (a.vfp.d[2 * n + 1] as u128) << 64; }
            fpsr = a.vfp.fpscr as u64 & 0xf800_009f;
            fpcr = a.vfp.fpscr as u64 & 0x07ff_9f00;
            pc = a.r[15] as u64;
            cpsr = Some(a.cpsr as u64);
        }
        for v in x { w.u64(v); }
        for v in self.sp { w.u64(v); }
        w.u64(pc); w.u32(self.nzcv); w.u32(self.daif); w.u8(self.el); w.bool(self.spsel);
        for a in [&self.elr, &self.spsr, &self.esr, &self.far, &self.vbar, &self.sctlr] { for v in a { w.u64(*v); } }
        for v in v { w.u128(v); }
        w.u64(fpcr); w.u64(fpsr);
        w.bool(self.irq); w.bool(self.fiq); w.u64(self.instret); w.opt_u64(self.excl());
        w.bool(self.brk_to_host); w.bool(self.firmware_calls_to_host);
        let s = &self.sys;
        for v in [s.mpidr, s.cpacr_el1, s.hcr_el2, s.scr_el3, s.ttbr1_el1, s.par_el1, s.cntfrq, s.cnt, s.time_base_ns, s.time_base_instret, s.cntvoff,
                  s.ptimer.ctl, s.ptimer.cval, s.vtimer.ctl, s.vtimer.cval] { w.u64(v); }
        for v in s.ttbr0 { w.u64(v); }
        for v in s.tcr { w.u64(v); }
        let mut other = s.other.clone();
        for (k, v) in [crate::sysreg::TPIDR_EL0, crate::sysreg::TPIDRRO_EL0, crate::sysreg::TPIDR_EL1].into_iter().zip(s.tpidr) { other.insert(k, v); }
        if let Some(c) = cpsr { other.insert(crate::aarch32::SNAP_AARCH32_CPSR, c); }
        if self.event { other.insert(SNAP_EVENT, 1); }
        w.u64(other.len() as u64);
        for (k, v) in &other { w.u32(*k); w.u64(*v); }
    }

    pub fn load_state(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        r.tag("cpu-v1")?;
        for v in self.x.iter_mut() { *v = r.u64()?; }
        for v in self.sp.iter_mut() { *v = r.u64()?; }
        self.pc = r.u64()?; self.nzcv = r.u32()?; self.daif = r.u32()?; self.el = r.u8()?; self.spsel = r.bool()?;
        for a in [&mut self.elr, &mut self.spsr, &mut self.esr, &mut self.far, &mut self.vbar, &mut self.sctlr] { for v in a.iter_mut() { *v = r.u64()?; } }
        for v in self.v.iter_mut() { *v = r.u128()?; }
        self.fpcr = r.u64()?; { let f = r.u64()?; self.fpsr = f & !FPSR_NZCV; self.fpsr_nzcv = f & FPSR_NZCV; }
        self.irq = r.bool()?; self.fiq = r.bool()?; self.instret = r.u64()?; { let e = r.opt_u64()?; self.set_excl(e); }
        self.brk_to_host = r.bool()?; self.firmware_calls_to_host = r.bool()?;
        let s = &mut self.sys;
        for v in [&mut s.mpidr, &mut s.cpacr_el1, &mut s.hcr_el2, &mut s.scr_el3, &mut s.ttbr1_el1, &mut s.par_el1, &mut s.cntfrq, &mut s.cnt,
                  &mut s.time_base_ns, &mut s.time_base_instret, &mut s.cntvoff, &mut s.ptimer.ctl, &mut s.ptimer.cval, &mut s.vtimer.ctl, &mut s.vtimer.cval] { *v = r.u64()?; }
        for v in s.ttbr0.iter_mut() { *v = r.u64()?; }
        for v in s.tcr.iter_mut() { *v = r.u64()?; }
        s.other.clear();
        for _ in 0..r.u64()? { let k = r.u32()?; let v = r.u64()?; s.other.insert(k, v); }
        for (n, k) in [crate::sysreg::TPIDR_EL0, crate::sysreg::TPIDRRO_EL0, crate::sysreg::TPIDR_EL1].into_iter().enumerate() { s.tpidr[n] = s.other.remove(&k).unwrap_or(0); }
        s.timers_changed = true;
        self.aarch32 = false;
        if let Some(cpsr) = self.sys.other.remove(&crate::aarch32::SNAP_AARCH32_CPSR) {
            let pc = self.pc;
            self.enter_aarch32(cpsr, pc);
        }
        self.tlb_flush();
        if let Some(j) = self.jit.as_mut() { j.flush(); }
        self.event = self.sys.other.remove(&SNAP_EVENT).is_some();
        Ok(())
    }
}

/// Every field of the core, so that a new one does not compile until someone has decided here
/// whether `save_state` and `load_state` need it.
#[allow(dead_code)]
fn snapshot_fields(c: &Cpu) {
    let Cpu {
        // saved
        x: _, sp: _, pc: _, nzcv: _, daif: _, el: _, spsel: _, elr: _, spsr: _, esr: _, far: _, vbar: _,
        sctlr: _, v: _, fpcr: _, fpsr: _, fpsr_nzcv: _, sys: _, irq: _, fiq: _, instret: _, excl_addr: _,
        excl_armed: _, brk_to_host: _, firmware_calls_to_host: _, aarch32: _, a32: _,
        // in `other` while set
        event: _,
        // rebuilt (TLBs, compiled code), the machine's (RAM, profile, threads, debugger), or within a
        // step; `aarch32` and `a32` are entered again from the saved CPSR
        cur_insn: _, tlb: _, ram: _, ram_len: _, ram_base: _, utlb: _, utlb_asid: _, utlb_unpriv: _,
        utlb_low: _, ttbr_writes: _, utlb_scans: _,
        tlb_blocks: _, jit: _, code_pages: _, code_lane: _, jit_bus: _, jit_trap: _, store_log: _, chain_until: _,
        chain_stop: _, jit_disp: _, jit_exit: _, jit_interp: _, jit_refill: _, last_wfe: _, mt: _,
        wall_clock: _, excl_val: _, ic_bcast: _, crypto: _, jit_off: _, interp_run: _, watch: _,
        watch_hit: _, tlbi_bcast: _, profile: _,
        // the machine's (`--timing`): started cold after a restore
        timing: _, walk_trace: _, walk_n: _, timing_mark: _,
    } = c;
    let crate::sysreg::SysRegs {
        // saved
        mpidr: _, cpacr_el1: _, hcr_el2: _, scr_el3: _, ttbr0: _, ttbr1_el1: _, tcr: _, par_el1: _,
        cntfrq: _, cnt: _, time_base_ns: _, time_base_instret: _, cntvoff: _, ptimer: _, vtimer: _, tpidr: _,
        other: _,
        // set by the load; diagnostics; set by the machine before each turn (counter_floor_ns)
        timers_changed: _, unknown: _, counter_floor_ns: _, counter_read_ns: _,
    } = &c.sys;
}

impl Cpu {
    /// Turn on the block JIT where the host supports it; returns whether it is active.
    pub fn enable_jit(&mut self) -> bool {
        if self.jit.is_none() { self.jit = crate::jit::Jit::new(); }
        self.jit.is_some()
    }

    /// Tests: a small code buffer and compile-on-first-use, when `SBC_JIT=1` is set.
    pub fn enable_test_jit_from_env(&mut self) {
        if std::env::var("SBC_JIT").is_ok_and(|v| v == "1") { self.jit = crate::jit::Jit::with(1 << 20, 1); self.chain_until = UNBOUNDED; }
    }
}

impl Cpu {
    /// Drop the exclusive monitor's reservation (another core may have written the location).
    pub fn clear_exclusive(&mut self) {
        self.set_excl(None);
        if let Some(a) = self.a32.as_mut() { a.exclusive_addr = None; }
    }

    /// Hand the JIT (code cache and dispatcher) to another core of the same machine: compiled
    /// code only reaches core state through the pointer it is called with, so one cache serves
    /// all cores.
    pub fn hand_jit_to(&mut self, other: &mut Cpu) {
        if other.jit.is_some() { return; } // it has its own (multi-threaded runs)
        if let Some(j) = self.jit.take() { other.jit = Some(j); other.jit_disp = self.jit_disp; other.jit_exit = self.jit_exit; other.jit_interp = self.jit_interp; other.jit_refill = self.jit_refill; }
    }

    /// PSCI CPU_ON (the boards' `reset_core`): core `self`, just built, replaces `old` and
    /// keeps its JIT (`hand_jit_to`), so it also takes `old`'s `code_pages` and its lane, whose
    /// bits stand for that code. A snapshot load (the Raspberry Pis' loaders) does the same for
    /// each rebuilt core, whose old code is gone: the lane's bits are then only too high, and
    /// loads do not use up the lanes. `old` must not run again.
    pub fn take_code_pages_from(&mut self, old: &Cpu) {
        self.code_pages = old.code_pages.clone();
        self.code_lane = old.code_lane;
    }

    /// The cores go onto their own threads (each board's `run_threaded`), each with its own JIT
    /// from now on. Code compiled on one thread is dropped: the backends leave out the host
    /// barriers of DSB/DMB and the acquire/release of LDAR/STLR unless `mt` is set when they
    /// compile, and the JIT one thread passed from core to core holds code the other cores
    /// compiled under their lanes. So the core that keeps that JIT flushes it (the bits of those
    /// lanes are then only too high, and clear on the next IC IVAU of each page), and every core
    /// flushes its 32-bit JIT. Then `mt` is set.
    pub fn enter_threaded(&mut self) {
        if !self.mt { self.jit_invalidate(u64::MAX); }
        self.mt = true;
    }

    /// Address of `chain_until`: another thread may store 0 there (atomically) to make this core
    /// leave its compiled chain at the next block boundary.
    pub fn chain_until_ptr(&mut self) -> *mut u64 { &mut self.chain_until }

    /// A map for `code_pages` covering `ram_len` bytes of RAM: `CODE_LANES` bits per page,
    /// then one word that hands out the lanes.
    pub fn code_page_map(ram_len: u64) -> std::sync::Arc<[std::sync::atomic::AtomicU64]> {
        (0..(ram_len >> 12).div_ceil(64 / CODE_LANES as u64) + 1).map(|_| std::sync::atomic::AtomicU64::new(0)).collect()
    }

    /// This core's lane in `map`, claimed on first use. Lanes are never given back: a core
    /// rebuilt by PSCI CPU_ON or a snapshot load takes the old core's lane
    /// (`take_code_pages_from`; after a load the old lane's bits are only too high, which only
    /// costs broadcasts); past the last one, cores share `LANE_SHARED`, whose bits are never
    /// cleared.
    fn claim_code_lane(&mut self) -> u8 {
        if self.code_lane == LANE_NONE {
            if let Some(m) = self.code_pages.as_ref().and_then(|m| m.last()) {
                self.code_lane = m.fetch_add(1, std::sync::atomic::Ordering::SeqCst).min(LANE_SHARED as u64) as u8;
            }
        }
        self.code_lane
    }

    /// This core's lane in `code_pages`, once it has claimed one (tests).
    #[doc(hidden)]
    pub fn code_lane(&self) -> Option<u8> { (self.code_lane != LANE_NONE).then_some(self.code_lane) }

    /// Lanes of `code_pages` the cores have claimed (statistics: CPU_ON keeps a core's lane).
    pub fn code_lanes_claimed(&self) -> u64 {
        self.code_pages.as_ref().and_then(|m| m.last()).map_or(0, |w| w.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// The word of `code_pages` holding page `page`'s lanes, and the shift to them.
    fn code_page_word(m: &[std::sync::atomic::AtomicU64], page: u64) -> Option<(&std::sync::atomic::AtomicU64, u32)> {
        let i = page / (64 / CODE_LANES) as u64;
        // (the last word is the lane counter)
        if i >= m.len().saturating_sub(1) as u64 { return None; }
        Some((&m[i as usize], (page % (64 / CODE_LANES) as u64) as u32 * CODE_LANES as u32))
    }

    /// Record that this core is about to compile code from physical page `page` (both JITs
    /// call this before they read the bytes: an IC IVAU that finds the page's bits clear came
    /// before that read, see `code_page_used`).
    pub(crate) fn mark_code_page(&mut self, page: u64) {
        let lane = self.claim_code_lane();
        if let Some((w, sh)) = self.code_pages.as_deref().and_then(|m| Self::code_page_word(m, page)) {
            w.fetch_or(1 << (sh + lane as u32), std::sync::atomic::Ordering::SeqCst);
            // the code is read with plain loads after this: on a host without LSE atomics
            // (ARMv8.0: LDAXR/STLXR) they could pass the store of the bit, which another core's
            // IC IVAU (after its store and DSB) would then miss
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Could any core hold code compiled from physical page `page`?
    pub(crate) fn code_page_used(&self, page: u64) -> bool {
        match self.code_pages.as_deref() {
            Some(m) => Self::code_page_word(m, page).map_or(true, |(w, sh)| (w.load(std::sync::atomic::Ordering::SeqCst) >> sh) & ((1 << CODE_LANES) - 1) != 0),
            None => true,
        }
    }

    /// This core dropped all its code from physical page `page` (both JITs): its bit goes.
    ///
    /// A core's lane covers the code of the JIT it holds and of its 32-bit JIT. Its bit for a
    /// page is set before either JIT reads bytes from the page to compile them, by the core
    /// itself, and cleared only here, by the core itself, right after it dropped every block
    /// it had from the page (one thread does both, so never during a compile). So a set bit
    /// is all that can stand for this core's blocks, and an IC IVAU that finds every lane
    /// clear has nothing to drop on any core: a core compiling from the page at that moment
    /// set its bit before reading the bytes, which then come after the store the IC IVAU is
    /// for. One bit for all cores would not do: a core clearing it after its own drop could
    /// erase another core's mark for code that core still runs.
    ///
    /// Where the JIT changes hands the lane follows the code: single-threaded, one JIT serves
    /// all cores, each compiling under its own lane, and the core running IC IVAU holds it
    /// and drops the page there before the other cores get the broadcast and clear their
    /// lanes; going onto threads, the core that keeps that JIT flushes it (`enter_threaded`),
    /// leaving the other lanes' bits too high; after PSCI CPU_ON the new core takes the old
    /// one's lane with its JIT (`take_code_pages_from`).
    fn unmark_code_page(&mut self, page: u64) {
        if self.code_lane >= LANE_SHARED { return; }
        if let Some((w, sh)) = self.code_pages.as_deref().and_then(|m| Self::code_page_word(m, page)) {
            w.fetch_and(!(1 << (sh + self.code_lane as u32)), std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Instruction cache invalidated (here or by another core): `page` (physical page number)
    /// or u64::MAX.
    pub fn jit_invalidate(&mut self, page: u64) {
        if let Some(j) = self.jit.as_mut() { if page == u64::MAX { j.flush() } else { j.invalidate_page(page) } }
        // both JITs are keyed by RAM offset (`ram_base`; the 32-bit core's `ram_key`)
        if let Some(a) = self.a32.as_mut() { a.code_changed((page != u64::MAX).then_some(page)); }
        if page != u64::MAX { self.unmark_code_page(page); }
    }

    #[inline]
    pub(crate) fn set_excl(&mut self, e: Option<u64>) { self.excl_addr = e.unwrap_or(0); self.excl_armed = e.is_some() as u64; }
    /// The exclusive monitor's reservation: Some(address) after LDXR.
    #[inline]
    pub fn excl(&self) -> Option<u64> { (self.excl_armed != 0).then_some(self.excl_addr) }
}

/// `SBC_A64_UNDEF=1`: print every UNDEFINED instruction (a gap in the core shows up as SIGILL
/// in the guest otherwise; a guest's own feature probes land here too).
fn undef_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SBC_A64_UNDEF").is_ok_and(|v| v == "1"))
}
