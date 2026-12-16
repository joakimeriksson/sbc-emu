//! Stage-1 address translation, 4 KiB and 16 KiB granules, for the EL1&0, EL2 and EL3 regimes
//! (no stage 2, no VHE, no hardware Access-flag/dirty management — as on ARMv8.0; no 64 KiB
//! granule, no 52-bit addresses). A small direct-mapped software TLB caches walks, always in
//! 4 KiB pieces: a 16 KiB page is four entries, which a TLBI of the page drops together. As on hardware, EL1&0 entries from non-global (nG) descriptors
//! are tagged with their ASID, so TTBR writes (Linux's context switches, and its software PAN
//! on every kernel entry and user access) keep the cache; TLBI and SCTLR/TCR writes flush it.
use crate::cpu::Cpu;
use emu_core::Bus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Exec,
    ReadUnpriv,
    WriteUnpriv,
}
impl Access {
    pub fn is_write(self) -> bool {
        matches!(self, Access::Write | Access::WriteUnpriv)
    }
}

pub const TLB_SIZE: usize = 1024;

/// `SBC_TLB_ASID=0`: flush on every TTBR write instead of keeping ASID-tagged entries (A/B tests)
pub(crate) fn asid_tlb() -> bool {
    static A: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *A.get_or_init(|| std::env::var("SBC_TLB_ASID").map_or(true, |v| v != "0"))
}

/// Cached translation of one 4 KiB page.
#[derive(Clone, Copy, Default)]
pub struct TlbEntry {
    /// VA page number + 1 (0 = empty), tagged with the regime in the top bits
    tag: u64,
    pa_page: u64,
    /// permission bits: 1 EL0 read, 2 EL0 write, 4 EL0 exec, 8 priv read, 16 priv write, 32 priv exec
    perm: u8,
    /// a global translation (nG clear, or a regime without ASIDs): valid for every ASID
    global: bool,
    /// the ASID a non-global translation belongs to
    asid: u16,
}

const PA_MASK: u64 = 0x0000_ffff_ffff_f000;

/// Fault status codes (ESR DFSC/IFSC).
fn translation_fault(level: u32) -> u32 {
    0b000100 | level
}
fn access_flag_fault(level: u32) -> u32 {
    0b001000 | level
}
fn permission_fault(level: u32) -> u32 {
    0b001100 | level
}
const SEA_ON_WALK: u32 = 0b010100;

use crate::cpu::UT;

/// `Cpu::utlb_low` bits: lower-half micro-TLB entries tagged EL0, and tagged EL1 and up.
const LOW_EL0: u8 = 1;
const LOW_EL1: u8 = 2;

/// The `utlb_low` bit of micro-TLB tag `tag` (`utag`): none for an upper-half page (bit 43 is
/// VA bit 55), which no TTBR write drops.
#[inline(always)]
fn utlb_low_kind(tag: u64) -> u8 {
    if tag & (1 << 43) != 0 { 0 } else if tag >> 60 == 0 { LOW_EL0 } else { LOW_EL1 }
}

impl Cpu {
    /// Micro-TLB `k` (0 fetch, 1 load, 2 store) entry holding `tag` for `va`, moved to way 0
    /// on a way-1 hit: its index, or None.
    #[inline(always)]
    pub(crate) fn utlb_hit(&mut self, k: usize, va: u64, tag: u64) -> Option<usize> {
        let s = crate::cpu::uti(va);
        let t = &mut self.utlb[k];
        if t[s].0 == tag { return Some(s); }
        if t[s + 1].0 == tag { t.swap(s, s + 1); return Some(s); }
        None
    }
    /// Install physical `page` for `tag` in way 0 of `va`'s set (way 0's entry moves to way
    /// 1). The fetch table (0) keeps the page (blocks are keyed by PA); the load and store
    /// tables keep PA - VA, so an access's PA is one add (`va + entry`) in generated code too.
    /// Every entry gets in here: `utlb_low` notes the kind of a lower-half one.
    #[inline(always)]
    pub(crate) fn utlb_fill(&mut self, k: usize, va: u64, tag: u64, page: u64) -> usize {
        let s = crate::cpu::uti(va);
        self.utlb_low |= utlb_low_kind(tag);
        let t = &mut self.utlb[k];
        t[s + 1] = t[s];
        t[s] = (tag, if k == 0 { page } else { page.wrapping_sub(va & !0xfff) });
        s
    }

    pub fn tlb_flush(&mut self) {
        if let Some(t) = self.timing.as_deref_mut() { t.tlb_invalidate(u64::MAX); }
        self.utlb = [[crate::cpu::UTLB_EMPTY; UT]; 3];
        self.utlb_low = 0;
        self.tlb_blocks = [(u64::MAX, 0); 2];
        self.utlb_asid = self.asid();
        self.utlb_unpriv = 0;
        if let Some(a) = self.a32.as_mut() { a.utlb_invalidate_all(); }
        if let Some(t) = self.tlb.as_mut() {
            t.iter_mut().for_each(|e| e.tag = 0);
        }
    }

    /// TLBI: `va` = u64::MAX drops every cached translation, otherwise those of `va`'s page.
    /// With a 16 KiB granule in use the page is 16 KiB (the operand's bits 13:12 are ignored,
    /// as the architecture says): its four 4 KiB entries go.
    pub fn tlb_invalidate(&mut self, va: u64) {
        if va == u64::MAX { return self.tlb_flush(); }
        if let Some(t) = self.timing.as_deref_mut() { t.tlb_invalidate(va); }
        // inside a block that was cached page by page: the TLBI covers all of its pages
        let (lo, hi) = self.tlb_blocks[(va >> 55 & 1) as usize];
        if va >= lo && va < hi { return self.tlb_flush(); }
        if self.granule16_in_use() {
            let base = va & !0x3fff;
            for k in 0..4 { self.tlb_invalidate_4k(base | k << 12); }
        } else {
            self.tlb_invalidate_4k(va);
        }
    }

    /// Whether a translation regime uses the 16 KiB granule (TCR_EL1's TG0 or TG1, or TCR_EL2's
    /// or TCR_EL3's TG0): a TLBI by VA then means a 16 KiB page.
    fn granule16_in_use(&self) -> bool {
        let t = &self.sys.tcr;
        (t[1] >> 14 & 3) == 2 || (t[1] >> 30 & 3) == 1 || (t[2] >> 14 & 3) == 2 || (t[3] >> 14 & 3) == 2
    }

    /// Drop the cached translations of one 4 KiB page.
    fn tlb_invalidate_4k(&mut self, va: u64) {
        let u = crate::cpu::uti(va);
        for t in self.utlb.iter_mut() { t[u] = crate::cpu::UTLB_EMPTY; t[u + 1] = crate::cpu::UTLB_EMPTY; }
        if let Some(a) = self.a32.as_mut() { a.utlb_invalidate(va & ((1 << 56) - 1)); }
        if let Some(t) = self.tlb.as_mut() { t[(va >> 12) as usize & (TLB_SIZE - 1)].tag = 0; }
    }

    /// Debugger view of virtual address `va`: its physical address in the current translation
    /// regime, ignoring permissions (EL0 contexts are looked up with EL1 privilege).
    pub fn debug_translate(&mut self, bus: &mut dyn Bus, va: u64) -> Option<u64> {
        let el = self.el;
        if el == 0 { self.el = 1; }
        let r = self.translate(bus, va, Access::Read).or_else(|_| self.translate(bus, va, Access::Exec)).ok();
        self.el = el;
        r
    }

    pub(crate) fn translate(
        &mut self,
        bus: &mut dyn Bus,
        va: u64,
        acc: Access,
    ) -> Result<u64, u32> {
        let regime = self.el.max(1);
        if self.sctlr[regime as usize] & 1 == 0 {
            return Ok(va);
        }
        let unpriv = self.el == 0 || matches!(acc, Access::ReadUnpriv | Access::WriteUnpriv);
        let need: u8 = match (acc, unpriv) {
            (Access::Exec, true) => 4,
            (Access::Exec, false) => 32,
            (a, true) if a.is_write() => 2,
            (_, true) => 1,
            (a, false) if a.is_write() => 16,
            _ => 8,
        };
        self.translate_need(bus, va, regime, need)
    }

    /// The physical address of `va` in the current regime whatever access its mapping allows
    /// (cache maintenance by VA). Err: a translation, access flag or walk fault, never a
    /// permission fault.
    pub(crate) fn translate_any(&mut self, bus: &mut dyn Bus, va: u64) -> Result<u64, u32> {
        let regime = self.el.max(1);
        if self.sctlr[regime as usize] & 1 == 0 {
            return Ok(va);
        }
        self.translate_need(bus, va, regime, 0)
    }

    /// `translate` with the MMU on: `need` = the permission bit the access needs (0: none).
    #[inline(always)]
    fn translate_need(&mut self, bus: &mut dyn Bus, va: u64, regime: u8, need: u8) -> Result<u64, u32> {
        let tag = ((va >> 12) + 1) | ((regime as u64) << 62);
        let idx = ((va >> 12) as usize) & (TLB_SIZE - 1);
        let asid = if regime == 1 { self.asid() } else { 0 };
        if let Some(t) = self.tlb.as_ref() {
            let e = t[idx];
            if e.tag == tag && e.perm & need == need && (e.global || e.asid == asid) {
                return Ok(e.pa_page | (va & 0xfff));
            }
        }
        let (pa_page, perm, level, ng, shift) = self.walk(bus, va, regime)?;
        if perm & need != need {
            return Err(permission_fault(level));
        }
        if level < 3 {
            // a block (4 KiB granule: 1 GiB at level 1, 2 MiB at level 2; 16 KiB granule:
            // 32 MiB at level 2): remember the range it covers
            let size = 1u64 << shift;
            let base = va & !(size - 1);
            let b = &mut self.tlb_blocks[(va >> 55 & 1) as usize];
            *b = (b.0.min(base), b.1.max(base.saturating_add(size)));
        }
        let tlb = self
            .tlb
            .get_or_insert_with(|| vec![TlbEntry::default(); TLB_SIZE].into_boxed_slice());
        tlb[idx] = TlbEntry { tag, pa_page, perm, global: regime != 1 || !ng, asid };
        Ok(pa_page | (va & 0xfff))
    }

    /// The current EL1&0 ASID: from TTBR1 or TTBR0 as TCR_EL1.A1 says, 8 or 16 bits (TCR.AS).
    pub(crate) fn asid(&self) -> u16 {
        let tcr = self.sys.tcr[1];
        let ttbr = if tcr >> 22 & 1 != 0 { self.sys.ttbr1_el1 } else { self.sys.ttbr0[1] };
        let a = (ttbr >> 48) as u16;
        if tcr >> 36 & 1 != 0 { a } else { a & 0xff }
    }

    /// TTBR0_EL1 or TTBR1_EL1 was written. The main TLB is ASID-tagged and keeps everything.
    /// The micro-TLBs are untagged (the JIT probes them inline), so their lower-half pages go,
    /// except EL0 entries while the ASID stays that of their address space: Linux's software
    /// PAN switches TTBR0 and the ASID (to the reserved 0) on every kernel entry and user
    /// access, and EL0 entries cannot be used at EL1 anyway (the tag holds the EL). Kernel
    /// (upper-half, global) pages always stay.
    ///
    /// The scan of all 3 x `UT` entries is skipped when `utlb_low` says no entry of the kinds
    /// it would drop was filled since they were last dropped: a software-PAN kernel writes a
    /// TTBR tens of millions of times per boot, and mostly nothing has to go.
    pub(crate) fn utlb_ttbr_written(&mut self) {
        let a = self.asid();
        let other_space = a != 0 && a != self.utlb_asid;
        if other_space {
            self.utlb_asid = a;
            // a 32-bit program's cached pages belong to the address space that was left
            if let Some(a) = self.a32.as_mut() { a.utlb_invalidate_all(); }
        }
        self.utlb_unpriv = if a == self.utlb_asid { 0 } else { 1 << 59 };
        self.ttbr_writes += 1;
        // the kinds this write drops: entries of EL1 and up always, EL0 ones for another space
        let drop = if other_space { LOW_EL0 | LOW_EL1 } else { LOW_EL1 };
        if self.utlb_low & drop == 0 { return; }
        self.utlb_scans += 1;
        self.utlb_low &= !drop;
        for t in self.utlb.iter_mut() {
            for e in t.iter_mut() {
                // tag = va >> 12 | el << 60 (`utag`): bit 43 is VA bit 55, which selects TTBR1
                // (also for user pointers with a top-byte tag); empty entries have it set
                if e.0 & (1 << 43) == 0 && (other_space || e.0 >> 60 != 0) { *e = crate::cpu::UTLB_EMPTY; }
            }
        }
    }

    /// TTBR0/TTBR1_EL1 writes that kept the ASID-tagged TLB, and how many of them had to scan
    /// the micro-TLBs (the rest found nothing there to drop).
    pub fn utlb_ttbr_stats(&self) -> (u64, u64) { (self.ttbr_writes, self.utlb_scans) }

    /// Walk the tables for `va`; returns (PA of the 4 KiB page, permission bits, final level, nG,
    /// log2 of the size the descriptor maps).
    ///
    /// The granule is TCR's: TG0 (0 = 4 KiB, 2 = 16 KiB) for TTBR0 and the EL2/EL3 regimes, TG1
    /// (2 = 4 KiB, 1 = 16 KiB) for TTBR1; the 64 KiB granule (not advertised in
    /// ID_AA64MMFR0_EL1) faults. A 4 KiB granule resolves 9 bits per level with blocks at levels
    /// 1 and 2; a 16 KiB granule 11 bits per level (a 48-bit space starts at level 0 with one
    /// bit), blocks only at level 2 (32 MiB): ARM ARM D8.2 (translation table walks).
    pub(crate) fn walk(&mut self, bus: &mut dyn Bus, va: u64, regime: u8) -> Result<(u64, u8, u32, bool, u32), u32> {
        let tcr = self.sys.tcr[regime as usize];
        let (ttbr, tsz, g16) = if regime == 1 {
            let upper = va >> 63 != 0;
            let (tsz, epd, tg) = if upper {
                (((tcr >> 16) & 63) as u32, (tcr >> 23) & 1, (tcr >> 30) & 3)
            } else {
                ((tcr & 63) as u32, (tcr >> 7) & 1, (tcr >> 14) & 3)
            };
            // TG1: 1 = 16 KiB, 2 = 4 KiB; TG0: 0 = 4 KiB, 2 = 16 KiB
            let g16 = if upper { tg == 1 } else { tg == 2 };
            let g4 = if upper { tg == 2 } else { tg == 0 };
            if epd != 0 || !(g4 || g16) {
                return Err(translation_fault(0));
            }
            // the bits above the input range must all equal bit 63
            let top = va >> (64 - tsz);
            let expect = if upper { (1u64 << tsz) - 1 } else { 0 };
            if tsz != 0 && top != expect {
                return Err(translation_fault(0));
            }
            (
                if upper {
                    self.sys.ttbr1_el1
                } else {
                    self.sys.ttbr0[1]
                },
                tsz,
                g16,
            )
        } else {
            let tsz = (tcr & 63) as u32;
            let tg = (tcr >> 14) & 3;
            if tg != 0 && tg != 2 {
                return Err(translation_fault(0));
            }
            if tsz != 0 && va >> (64 - tsz) != 0 {
                return Err(translation_fault(0));
            }
            (self.sys.ttbr0[regime as usize], tsz, tg == 2)
        };
        // granule (log2 bytes) and the index bits each level resolves
        let (gran, stride) = if g16 { (14u32, 11u32) } else { (12, 9) };
        let insize = 64 - tsz.clamp(16, 39);
        let levels = (insize - gran).div_ceil(stride);
        let mut level = 4 - levels;
        let mut table = ttbr & PA_MASK & !1;
        loop {
            let shift = gran + stride * (3 - level);
            // the first level may resolve fewer bits than a full table's
            let bits = (insize - shift).min(stride);
            let idx = (va >> shift) & ((1u64 << bits) - 1);
            // the descriptors read, for a timing model's walk (`timing.rs`)
            if (self.walk_n as usize) < self.walk_trace.len() { self.walk_trace[self.walk_n as usize] = table + idx * 8; self.walk_n += 1; }
            let desc = bus
                .read64(table + idx * 8)
                .map_err(|_| SEA_ON_WALK | level)?;
            let valid = desc & 1 != 0;
            let is_table = desc & 2 != 0;
            if !valid {
                return Err(translation_fault(level));
            }
            if level < 3 && is_table {
                table = desc & PA_MASK & !((1u64 << gran) - 1);
                level += 1;
                continue;
            }
            if level == 3 && !is_table {
                return Err(translation_fault(level));
            }
            // blocks: levels 1 and 2 with 4 KiB, level 2 only with 16 KiB
            if level == 0 || (g16 && level == 1) {
                return Err(translation_fault(level));
            }
            if desc & (1 << 10) == 0 {
                return Err(access_flag_fault(level));
            }
            let block_mask = (1u64 << shift) - 1;
            let pa_page = ((desc & PA_MASK & !block_mask) | (va & block_mask)) & !0xfff;
            let ap = (desc >> 6) & 3;
            let uxn = desc & (1 << 54) != 0;
            let pxn = desc & (1 << 53) != 0;
            let ro = ap & 2 != 0;
            let el0 = ap & 1 != 0;
            let wxn = self.sctlr[regime as usize] & (1 << 19) != 0;
            let mut perm = 0u8;
            if regime == 1 {
                if el0 {
                    perm |= 1;
                    if !ro {
                        perm |= 2;
                    }
                    if !uxn && !(wxn && !ro) {
                        perm |= 4;
                    }
                }
                perm |= 8;
                if !ro {
                    perm |= 16;
                }
                // memory writable at EL0 is never executable at EL1
                if !pxn && !(el0 && !ro) && !(wxn && !ro) {
                    perm |= 32;
                }
            } else {
                perm |= 8;
                if !ro {
                    perm |= 16;
                }
                if !uxn && !(wxn && !ro) {
                    perm |= 32;
                }
            }
            return Ok((pa_page, perm, level, desc & (1 << 11) != 0, shift));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emu_core::{Bus, FlatRam};

    /// EL1&0 with 4 KiB granule, 39-bit VAs (3 levels), the tables at 0x10000.
    fn machine() -> (Cpu, FlatRam) {
        let mut cpu = Cpu::new();
        let mut ram = FlatRam::new(0, 0x80_0000);
        cpu.el = 1;
        cpu.sctlr[1] = 1;
        cpu.sys.tcr[1] = 25 | (1 << 23); // T0SZ = 25, no TTBR1 walks
        cpu.sys.ttbr0[1] = 0x10000;
        // L1[0] -> L2 at 0x11000; L2[1] = 2 MiB block VA 0x20_0000 -> PA 0x40_0000 (AF, EL1 RW)
        ram.write64(0x10000, 0x11000 | 3).unwrap();
        ram.write64(0x11008, 0x40_0000 | (1 << 10) | 1).unwrap();
        (cpu, ram)
    }

    #[test]
    fn tlbi_of_a_block_drops_all_its_pages() {
        let (mut cpu, mut ram) = machine();
        // two pages of the block, cached as separate entries
        assert_eq!(cpu.translate(&mut ram, 0x20_0000, Access::Read), Ok(0x40_0000));
        assert_eq!(cpu.translate(&mut ram, 0x20_5000, Access::Read), Ok(0x40_5000));
        // remap the block to PA 0x60_0000 and invalidate it with one TLBI at its base, as
        // Linux does for a huge page
        ram.write64(0x11008, 0x60_0000 | (1 << 10) | 1).unwrap();
        cpu.tlb_invalidate(0x20_0000);
        assert_eq!(cpu.translate(&mut ram, 0x20_5000, Access::Read), Ok(0x60_5000));
    }

    /// The Raspberry Pi 5's kernel (`kernel_2712.img`) runs with 16 KiB pages: a 48-bit kernel
    /// half through TTBR1 (TG1 = 1) walks four levels, level 0 resolving one bit, 11 bits per
    /// level after it; level 2 maps 32 MiB blocks, level 3 16 KiB pages; level 1 has no blocks.
    #[test]
    fn sixteen_kib_granule_walks_pages_and_blocks() {
        let mut cpu = Cpu::new();
        let mut ram = FlatRam::new(0, 0x400_0000);
        cpu.el = 1;
        cpu.sctlr[1] = 1;
        // T0SZ = 16 with TG0 = 16 KiB (2), T1SZ = 16 with TG1 = 16 KiB (1)
        cpu.sys.tcr[1] = 16 | (2 << 14) | (16 << 16) | (1 << 30);
        cpu.sys.ttbr1_el1 = 0x10000;
        let va: u64 = 0xffff_8000_1234_5678;
        let ix = |l: u32| (va >> (14 + 11 * (3 - l))) & if l == 0 { 1 } else { 0x7ff };
        // L0 at 0x10000 -> L1 at 0x14000 -> L2 at 0x18000 -> L3 at 0x1c000 -> page PA 0x80_0000
        ram.write64(0x10000 + ix(0) * 8, 0x14000 | 3).unwrap();
        ram.write64(0x14000 + ix(1) * 8, 0x18000 | 3).unwrap();
        ram.write64(0x18000 + ix(2) * 8, 0x1c000 | 3).unwrap();
        ram.write64(0x1c000 + ix(3) * 8, 0x80_0000 | (1 << 10) | 3).unwrap();
        assert_eq!(cpu.translate(&mut ram, va, Access::Read), Ok(0x80_0000 | (va & 0x3fff)));
        // the other 4 KiB pieces of the same 16 KiB page
        assert_eq!(cpu.translate(&mut ram, va & !0x3fff, Access::Read), Ok(0x80_0000));
        assert_eq!(cpu.translate(&mut ram, (va & !0x3fff) | 0x3ffc, Access::Read), Ok(0x80_3ffc));
        // remap the page; one TLBI at an address inside it (bits 13:12 ignored) drops all four
        ram.write64(0x1c000 + ix(3) * 8, 0xa0_0000 | (1 << 10) | 3).unwrap();
        cpu.tlb_invalidate((va & !0x3fff) | 0x2000);
        for off in [0u64, 0x1000, 0x2000, 0x3000] {
            assert_eq!(cpu.translate(&mut ram, (va & !0x3fff) | off, Access::Read), Ok(0xa0_0000 | off), "piece {off:#x}");
        }
        // a 32 MiB block at level 2
        let vb: u64 = 0xffff_8000_4000_0000 + 0x0123_4560;
        let ib = |l: u32| (vb >> (14 + 11 * (3 - l))) & if l == 0 { 1 } else { 0x7ff };
        assert_eq!(ib(0), ix(0));
        ram.write64(0x14000 + ib(1) * 8, 0x20000 | 3).unwrap();
        ram.write64(0x20000 + ib(2) * 8, 0x200_0000 | (1 << 10) | 1).unwrap();
        assert_eq!(cpu.translate(&mut ram, vb, Access::Read), Ok(0x200_0000 + (vb & 0x1ff_ffff)));
        // a block descriptor at level 1 is not valid with this granule
        let vc: u64 = 0xffff_8010_0000_0000;
        let ic = (vc >> (14 + 11 * 2)) & 0x7ff;
        ram.write64(0x14000 + ic * 8, (1 << 10) | 1).unwrap();
        assert_eq!(cpu.translate(&mut ram, vc, Access::Read), Err(translation_fault(1)));
        // the lower half with TG0 = 16 KiB: a 47-bit space starts at level 1
        cpu.sys.tcr[1] = 17 | (2 << 14) | (16 << 16) | (1 << 30);
        cpu.sys.ttbr0[1] = 0x24000;
        let vl: u64 = 0x0000_7abc_def0_1234;
        let il = |l: u32| (vl >> (14 + 11 * (3 - l))) & 0x7ff;
        ram.write64(0x24000 + il(1) * 8, 0x28000 | 3).unwrap();
        ram.write64(0x28000 + il(2) * 8, 0x2c000 | 3).unwrap();
        ram.write64(0x2c000 + il(3) * 8, 0x90_0000 | (1 << 10) | 3).unwrap();
        cpu.tlb_flush();
        assert_eq!(cpu.translate(&mut ram, vl, Access::Read), Ok(0x90_0000 | (vl & 0x3fff)));
    }

    /// TLBIs by VA with only 4 KiB granules in use drop one 4 KiB page, not its 16 KiB neighbours.
    #[test]
    fn four_kib_tlbi_drops_one_page() {
        let (mut cpu, mut ram) = machine();
        // L2[2] -> L3 at 0x12000 with pages 0x40_0000.. -> 0x50_0000..
        ram.write64(0x11010, 0x12000 | 3).unwrap();
        for k in 0..4u64 { ram.write64(0x12000 + k * 8, (0x50_0000 + k * 0x1000) | (1 << 10) | 3).unwrap(); }
        for k in 0..4u64 { assert_eq!(cpu.translate(&mut ram, 0x40_0000 + k * 0x1000, Access::Read), Ok(0x50_0000 + k * 0x1000)); }
        for k in 0..4u64 { ram.write64(0x12000 + k * 8, (0x60_0000 + k * 0x1000) | (1 << 10) | 3).unwrap(); }
        cpu.tlb_invalidate(0x40_1000);
        assert_eq!(cpu.translate(&mut ram, 0x40_1000, Access::Read), Ok(0x60_1000));
        assert_eq!(cpu.translate(&mut ram, 0x40_2000, Access::Read), Ok(0x50_2000), "a neighbour kept its (stale) entry");
    }

    #[test]
    fn asid_tagged_entries_survive_ttbr_writes() {
        let (mut cpu, mut ram) = machine();
        // non-global page mappings: L2[2] -> L3 at 0x12000, L3[0] = VA 0x40_0000 -> PA 0x50_0000
        ram.write64(0x11010, 0x12000 | 3).unwrap();
        ram.write64(0x12000, 0x50_0000 | (1 << 11) | (1 << 10) | 3).unwrap();
        cpu.sys.ttbr0[1] = 0x10000 | (5 << 48); // ASID 5 (TCR.A1 = 0: ASID from TTBR0)
        assert_eq!(cpu.translate(&mut ram, 0x40_0000, Access::Read), Ok(0x50_0000));
        // another address space (ASID 6) maps nothing there: its walk faults, ASID 5's entry
        // must not answer for it
        cpu.write_sysreg(crate::sysreg::TTBR0_EL1, 0x20000 | (6 << 48));
        assert!(cpu.translate(&mut ram, 0x40_0000, Access::Read).is_err());
        // back to ASID 5 without a TLBI: the entry is still valid
        ram.write64(0x12000, 0).unwrap(); // a walk would fault now
        cpu.write_sysreg(crate::sysreg::TTBR0_EL1, 0x10000 | (5 << 48));
        assert_eq!(cpu.translate(&mut ram, 0x40_0000, Access::Read), Ok(0x50_0000));
    }

    /// What `utlb_ttbr_written` dropped before it could skip its scan: every lower-half entry
    /// of EL1 and up, and the EL0 ones too when the write switched to another address space.
    fn reference_drop(utlb: &mut [[(u64, u64); UT]; 3], other_space: bool) {
        for e in utlb.iter_mut().flatten() {
            if e.0 & (1 << 43) == 0 && (other_space || e.0 >> 60 != 0) { *e = crate::cpu::UTLB_EMPTY; }
        }
    }

    fn lower_half(cpu: &Cpu, el0: bool) -> usize {
        cpu.utlb.iter().flatten().filter(|e| e.0 & (1 << 43) == 0 && (e.0 >> 60 == 0) == el0).count()
    }

    /// Random fills (EL0/EL1/EL2, both halves, all three tables, top-byte tags, page numbers that
    /// collide in a set), hits that swap ways, by-VA and full TLBIs, and TTBR0/TTBR1 writes with
    /// ASIDs 0 (Linux's software PAN), 1..3 and 16-bit, taken from TTBR0 or TTBR1 (TCR.A1): after
    /// every TTBR write the micro-TLBs hold exactly what the full scan leaves, skipped or not.
    #[test]
    fn ttbr_write_drops_what_a_full_scan_drops() {
        let mut cpu = Cpu::new();
        let mut rng = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; rng };
        let (mut skipped, mut scanned) = (0, 0);
        for round in 0..200_000u32 {
            if round % 50_000 == 0 {
                // TCR.A1 (ASID from TTBR1) and TCR.AS (16-bit ASIDs) in turn; a TCR write flushes
                let tcr = [0, 1 << 22, 1 << 36, 1 << 22 | 1 << 36][(round / 50_000) as usize];
                cpu.write_sysreg(crate::sysreg::TCR_EL1, tcr);
                assert_eq!(cpu.utlb_low, 0);
            }
            let r = next();
            match r % 16 {
                0..=7 => {
                    // a fill: few pages, so sets collide and ways move
                    let page = (r >> 8) % 600;
                    let upper = r >> 20 & 7 == 0;
                    let tbi = if r >> 23 & 15 == 0 { 0x5a00_0000_0000_0000 } else { 0 };
                    let va = if upper { 0xffff_ff80_0000_0000 | page << 12 } else { tbi | page << 12 };
                    let el = [0, 0, 1, 1, 1, 2][(r >> 27) as usize % 6];
                    let k = (r >> 32) as usize % 3;
                    let tag = crate::cpu::utag(va, el);
                    if cpu.utlb_hit(k, va, tag).is_none() { cpu.utlb_fill(k, va, tag, r >> 40 << 12); }
                }
                8 => cpu.tlb_invalidate(((r >> 8) % 600) << 12),
                9 if r >> 8 & 63 == 0 => cpu.tlb_invalidate(u64::MAX),
                _ => {
                    let asid = [0, 0, 1, 1, 2, 3, 0x1234][(r >> 8) as usize % 7];
                    let reg = if r >> 16 & 1 == 0 { crate::sysreg::TTBR0_EL1 } else { crate::sysreg::TTBR1_EL1 };
                    let mut expect = cpu.utlb;
                    let old_asid = cpu.utlb_asid;
                    let scans = cpu.utlb_scans;
                    cpu.write_sysreg(reg, 0x10000 | (asid as u64) << 48);
                    let a = cpu.asid();
                    reference_drop(&mut expect, a != 0 && a != old_asid);
                    assert!(cpu.utlb == expect, "round {round}: a TTBR write left other entries than a full scan");
                    if cpu.utlb_scans == scans { skipped += 1 } else { scanned += 1 }
                }
            }
            // the mask covers what is there
            if lower_half(&cpu, true) > 0 { assert!(cpu.utlb_low & LOW_EL0 != 0, "round {round}: EL0 entries not noted"); }
            if lower_half(&cpu, false) > 0 { assert!(cpu.utlb_low & LOW_EL1 != 0, "round {round}: EL1 entries not noted"); }
        }
        // both paths ran many times
        assert!(skipped > 1000 && scanned > 1000, "skipped {skipped}, scanned {scanned}");
    }

    /// Linux's software PAN: a user page cached by EL1 (its own access and LDTR) while the
    /// task's ASID is live; parking the reserved ASID 0 drops the EL1 entry but keeps the EL0
    /// one; enabling again (nothing new cached) skips the scan; another task's ASID drops both.
    #[test]
    fn sw_pan_switches_skip_only_when_nothing_is_dropped() {
        let mut cpu = Cpu::new();
        cpu.write_sysreg(crate::sysreg::TCR_EL1, 1 << 22); // A1: the ASID is TTBR1's, as Linux has it
        let user = 0x0000_ffff_8000_0000u64;
        let kernel = 0xffff_8000_1000_0000u64;
        let ttbr1 = |asid: u64| 0x40_0000 | asid << 48;
        let hit = |cpu: &mut Cpu, k: usize, va: u64, el: u64| cpu.utlb_hit(k, va, crate::cpu::utag(va, el)).is_some();
        cpu.write_sysreg(crate::sysreg::TTBR1_EL1, ttbr1(7));
        cpu.write_sysreg(crate::sysreg::TTBR0_EL1, 0x50_0000);
        let (tk, tu1, tu0) = (crate::cpu::utag(kernel, 1), crate::cpu::utag(user, 1), crate::cpu::utag(user, 0));
        cpu.utlb_fill(0, kernel, tk, 0x1000);
        cpu.utlb_fill(1, user, tu1, 0x2000); // EL1 reading user memory with LDR
        cpu.utlb_fill(1, user, tu0, 0x2000); // ... and with LDTR
        cpu.utlb_fill(2, user, tu0, 0x2000);
        // uaccess_disable: TTBR1 gets ASID 0, TTBR0 the reserved tables
        let (w, s) = cpu.utlb_ttbr_stats();
        cpu.write_sysreg(crate::sysreg::TTBR1_EL1, ttbr1(0));
        assert!(!hit(&mut cpu, 1, user, 1), "EL1's user page survived parking ASID 0");
        assert!(hit(&mut cpu, 1, user, 0) && hit(&mut cpu, 2, user, 0) && hit(&mut cpu, 0, kernel, 1));
        assert_eq!(cpu.utlb_unpriv, 1 << 59, "LDTR probes must miss while ASID 0 is parked");
        cpu.write_sysreg(crate::sysreg::TTBR0_EL1, 0x60_0000);
        // uaccess_enable: back to ASID 7, nothing to drop
        cpu.write_sysreg(crate::sysreg::TTBR1_EL1, ttbr1(7));
        cpu.write_sysreg(crate::sysreg::TTBR0_EL1, 0x50_0000);
        assert_eq!(cpu.utlb_unpriv, 0);
        assert_eq!(cpu.utlb_ttbr_stats(), (w + 4, s + 1), "only the first write had something to drop");
        assert!(hit(&mut cpu, 1, user, 0) && hit(&mut cpu, 2, user, 0));
        // EL1 touches user memory again: the next write must scan and drop it
        cpu.utlb_fill(1, user, tu1, 0x2000);
        cpu.write_sysreg(crate::sysreg::TTBR1_EL1, ttbr1(0));
        assert!(!hit(&mut cpu, 1, user, 1));
        assert_eq!(cpu.utlb_ttbr_stats(), (w + 5, s + 2));
        // a context switch to ASID 9: the EL0 pages of ASID 7 go too, the kernel's stay
        cpu.write_sysreg(crate::sysreg::TTBR1_EL1, ttbr1(9));
        assert!(!hit(&mut cpu, 1, user, 0) && !hit(&mut cpu, 2, user, 0) && hit(&mut cpu, 0, kernel, 1));
        assert_eq!(cpu.utlb_low, 0);
        // nothing of ASID 9 cached yet: back and forth with ASID 0 scans nothing
        cpu.write_sysreg(crate::sysreg::TTBR1_EL1, ttbr1(0));
        cpu.write_sysreg(crate::sysreg::TTBR1_EL1, ttbr1(9));
        assert_eq!(cpu.utlb_ttbr_stats(), (w + 8, s + 3));
    }

    /// A snapshot load rebuilds the micro-TLBs empty, and their mask with them.
    #[test]
    fn snapshot_load_resets_the_mask() {
        let mut cpu = Cpu::new();
        let mut w = emu_core::snap::W(Vec::new());
        cpu.save_state(&mut w);
        let user = 0x1000u64;
        cpu.utlb_fill(1, user, crate::cpu::utag(user, 1), 0x2000);
        assert_ne!(cpu.utlb_low, 0);
        cpu.load_state(&mut emu_core::snap::R::new(&w.0)).unwrap();
        assert_eq!(cpu.utlb_low, 0);
        assert!(cpu.utlb.iter().flatten().all(|e| *e == crate::cpu::UTLB_EMPTY));
    }
}
