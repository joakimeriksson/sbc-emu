//! TLB maintenance: after each operation the core must translate through the new tables, with
//! the interpreter alone and with the JIT (whose loads probe the micro-TLBs inline). Each case
//! first shows that the translation is cached (without the operation the old one is still
//! used), so a lost flush fails it. Also the inner-shareable operations passed to another core
//! (`take_tlb_broadcast`, `tlb_apply`), sections and supersections, global entries, and that
//! invalidation by address leaves the other pages' entries alone.
#[path = "common/jit_gen.rs"]
mod jit_gen;
use arm_a32::{CodeWatch, Cpu, TlbOp};
use emu_core::{Bus, Core, FlatRam, Trap};

const RAM: usize = 32 << 20;
const L1: u32 = 0x10000;
const L1_OTHER: u32 = 0x18000;
const L2: u32 = 0x20000;
/// Page-mapped data (MiB 4) and a second page of it.
const X: u32 = 0x0040_3000;
const Y: u32 = 0x0040_7000;
/// Where X and Y point before (A) and after (B) the guest's tables change.
const PA_A: u32 = 0x0050_0000;
const PA_B: u32 = 0x0060_0000;
const ASID: u32 = 5;
const BKPT: u32 = 0xe120_0070;
const NOP: u32 = 0xe1a0_0000;
const LDR_R2: u32 = 0xe591_2000; // ldr r2, [r1]
const LDR_R3: u32 = 0xe591_3000; // ldr r3, [r1]

/// mcr p15, 0, r<rt>, c<crn>, c<crm>, <opc2>
fn mcr(crn: u32, crm: u32, opc2: u32, rt: u32) -> u32 {
    0xee00_0f10 | crn << 16 | rt << 12 | opc2 << 5 | crm
}
fn tlbi(crm: u32, opc2: u32) -> u32 {
    mcr(8, crm, opc2, 0)
}

fn section(pa: u32) -> u32 {
    pa & 0xfff0_0000 | 3 << 10 | 2
}
fn supersection(pa: u32) -> u32 {
    pa & 0xff00_0000 | 1 << 18 | 3 << 10 | 2
}
fn small_page(pa: u32, global: bool) -> u32 {
    pa | (!global as u32) << 11 | 3 << 4 | 2
}

struct M {
    cpu: Cpu,
    ram: FlatRam,
    /// next free code address
    code: u32,
}

impl M {
    /// MiB 0-3 identity-mapped by sections (tables, code from MiB 1), MiB 4 through a page table: X and Y
    /// to their pages at PA_A, not global (ASID 5) unless `global`.
    fn new(jit: bool, global: bool) -> Option<M> {
        let mut ram = FlatRam::new(0, RAM);
        for table in [L1, L1_OTHER] {
            for mib in 0..4 {
                ram.write32((table + mib * 4) as u64, section(mib << 20)).unwrap();
            }
            ram.write32(table as u64 + 4 * 4, L2 | 1).unwrap();
        }
        let mut m = M { cpu: Cpu::new(), ram, code: 0x0010_0000 };
        m.map(X, PA_A, global);
        m.map(Y, PA_A + 0x4000, global);
        for (pa, v) in [(PA_A, 0xa0), (PA_A + 0x4000, 0xa1), (PA_B, 0xb0), (PA_B + 0x4000, 0xb1)] {
            m.ram.write32((pa + (X & 0xfff)) as u64, v).unwrap();
        }
        let cpu = &mut m.cpu;
        // SAFETY: the RAM lives (and stays in place) as long as the core
        unsafe { cpu.set_ram(m.ram.mem.as_mut_ptr(), 0, RAM as u32) };
        cpu.ttbr0 = L1;
        cpu.dacr = 1;
        cpu.contextidr = ASID;
        cpu.sctlr |= 1;
        cpu.vbar = 0x8000;
        cpu.tlb_flush();
        if jit {
            if !cpu.enable_jit(CodeWatch::new(0, RAM as u32)) {
                eprintln!("skipped: the JIT could not map its code cache");
                return None;
            }
            cpu.jit_set_hot(1);
            cpu.chain_until = u64::MAX;
        }
        Some(m)
    }

    /// Point the page of `va` (in MiB 4) at `pa`.
    fn map(&mut self, va: u32, pa: u32, global: bool) {
        self.ram.write32((L2 + ((va >> 12) & 0xff) * 4) as u64, small_page(pa, global)).unwrap();
    }

    /// Run `words` (a fresh copy each time, so the JIT compiles it) to the breakpoint.
    fn run(&mut self, words: &[u32]) {
        let at = self.code;
        for (i, &w) in words.iter().chain(&[BKPT]).enumerate() {
            self.ram.write32((at + 4 * i as u32) as u64, w).unwrap();
        }
        self.code += 0x100;
        self.cpu.r[15] = at;
        for _ in 0..100 {
            match self.cpu.step(&mut self.ram) {
                Ok(()) => {}
                Err(Trap::Brk(_)) => return,
                Err(t) => panic!("{t:?} at {:#x}", self.cpu.r[15]),
            }
        }
        panic!("no breakpoint");
    }

    /// Read `va` (caching its translation): ldr r2, [r1].
    fn load(&mut self, va: u32) -> u32 {
        self.cpu.r[1] = va;
        self.run(&[LDR_R2]);
        self.cpu.r[2]
    }

    /// Read `va`, run `op` (with r0 = `r0`), read `va` again: (before, after).
    fn around(&mut self, va: u32, op: &[u32], r0: u32) -> (u32, u32) {
        self.cpu.r[0] = r0;
        self.cpu.r[1] = va;
        let mut words = vec![LDR_R2];
        words.extend_from_slice(op);
        words.push(LDR_R3);
        self.run(&words);
        (self.cpu.r[2], self.cpu.r[3])
    }
}

fn modes() -> Vec<bool> {
    if jit_gen::jit_ready("tlb") { vec![false, true] } else { vec![false] }
}

/// One TLB operation: after warming X's translation and remapping X to PA_B, `op` (r0 =
/// `r0`) must make the next load see B; with a NOP the old translation must still be used.
fn check_drops_x(name: &str, op: &[u32], r0: u32, global: bool) {
    for jit in modes() {
        let Some(mut m) = M::new(jit, global) else { return };
        assert_eq!(m.load(X), 0xa0);
        m.map(X, PA_B, global);
        assert_eq!(m.around(X, &[NOP], 0), (0xa0, 0xa0), "{name} jit={jit}: the translation is not cached");
        assert_eq!(m.around(X, op, r0), (0xa0, 0xb0), "{name} jit={jit}: stale translation after the operation");
        if jit {
            assert!(m.cpu.jit_stats().unwrap().0 > 0, "nothing compiled");
        }
    }
}

#[test]
fn tlbiall_drops_page_entries() {
    for global in [false, true] {
        for (name, crm) in [("TLBIALL", 7), ("ITLBIALL+DTLBIALL", 0), ("TLBIALLIS", 3)] {
            let op: Vec<u32> = if crm == 0 { vec![tlbi(5, 0), tlbi(6, 0)] } else { vec![tlbi(crm, 0)] };
            check_drops_x(&format!("{name} global={global}"), &op, 0, global);
        }
    }
}

#[test]
fn tlbiasid_drops_that_asids_entries() {
    for (name, crm) in [("TLBIASID", 7), ("TLBIASIDIS", 3), ("DTLBIASID", 6)] {
        check_drops_x(name, &[tlbi(crm, 2)], ASID, false);
    }
}

#[test]
fn tlbimva_drops_the_page() {
    for global in [false, true] {
        for (name, crm, opc2) in
            [("TLBIMVA", 7, 1), ("TLBIMVAIS", 3, 1), ("TLBIMVAA", 7, 3), ("TLBIMVAAIS", 3, 3), ("DTLBIMVA", 6, 1)]
        {
            // MVA forms carry the ASID in bits [7:0]; the MVAA forms ignore them
            check_drops_x(&format!("{name} global={global}"), &[tlbi(crm, opc2)], X | ASID, global);
        }
    }
}

/// TLBIMVA drops its own page and keeps the others (it is not a full flush).
#[test]
fn tlbimva_keeps_other_pages() {
    for jit in modes() {
        let Some(mut m) = M::new(jit, false) else { return };
        assert_eq!((m.load(X), m.load(Y)), (0xa0, 0xa1));
        m.map(X, PA_B, false);
        m.map(Y, PA_B + 0x4000, false);
        assert_eq!(m.around(X, &[tlbi(7, 1)], Y | ASID), (0xa0, 0xa0), "jit={jit}: TLBIMVA of Y dropped X");
        assert_eq!(m.load(Y), 0xb1, "jit={jit}");
    }
}

/// A TTBR0 change with a flush (and Linux's context switch: CONTEXTIDR, then TTBR0).
#[test]
fn ttbr_change_with_flush_uses_the_new_tables() {
    for jit in modes() {
        let Some(mut m) = M::new(jit, false) else { return };
        // the other table maps MiB 4 with an identity section: X reads 0xb0 there
        m.ram.write32(L1_OTHER as u64 + 4 * 4, section(0x0040_0000)).unwrap();
        m.ram.write32(X as u64, 0xb0).unwrap();
        assert_eq!(m.load(X), 0xa0);
        m.cpu.r[4] = L1_OTHER;
        assert_eq!(m.around(X, &[mcr(2, 0, 0, 4), tlbi(7, 0)], 0), (0xa0, 0xb0), "jit={jit}: TTBR0 + TLBIALL");
        m.cpu.r[4] = L1;
        m.cpu.r[5] = ASID + 1;
        assert_eq!(m.around(X, &[mcr(13, 0, 1, 5), mcr(2, 0, 0, 4)], 0), (0xb0, 0xa0), "jit={jit}: CONTEXTIDR + TTBR0");
    }
}

/// Invalidating any page of a section drops the section's translations of every page of its
/// MiB, also when the TLB entry they came from was replaced since (the micro-TLBs still held
/// them: the guest saw the old section).
#[test]
fn tlbimva_in_a_section_drops_the_whole_section() {
    const S: u32 = 0x0060_0000; // VA MiB 6
    let x = S + 0x3000;
    // VA 0x00a0_3000 shares x's TLB slot (4 MiB apart), not its micro-TLB entry (written)
    let evict = S + 0x0040_0000 + 0x3000;
    for jit in modes() {
        for replaced in [false, true] {
            for (name, op) in [("TLBIMVA", tlbi(7, 1)), ("TLBIMVAIS", tlbi(3, 1)), ("TLBIMVAA", tlbi(7, 3))] {
                let Some(mut m) = M::new(jit, false) else { return };
                m.ram.write32(L1 as u64 + 6 * 4, section(0x0070_0000)).unwrap();
                m.ram.write32(L1 as u64 + 10 * 4, section(0x0090_0000)).unwrap();
                m.ram.write32(0x0070_3000, 0xa0).unwrap();
                m.ram.write32(0x0080_3000, 0xb0).unwrap();
                assert_eq!(m.load(x), 0xa0);
                if replaced {
                    m.cpu.r[1] = evict;
                    m.run(&[0xe581_2000]); // str r2, [r1]
                }
                m.ram.write32(L1 as u64 + 6 * 4, section(0x0080_0000)).unwrap();
                let what = format!("{name} jit={jit} replaced={replaced}");
                assert_eq!(m.around(x, &[NOP], 0), (0xa0, 0xa0), "{what}: not cached");
                // invalidate another page of the section
                assert_eq!(m.around(x, &[op], S + 0x9000), (0xa0, 0xb0), "{what}: stale section translation");
            }
        }
    }
}

/// A supersection covers 16 MiB: invalidating a page in another MiB of it drops it.
#[test]
fn tlbimva_in_a_supersection_drops_it() {
    const S: u32 = 0x0100_0000; // VA 16-32 MiB -> PA 0-16 MiB
    let x = S + 0x0050_0000; // MiB 0x15 -> PA_A
    for jit in modes() {
        let Some(mut m) = M::new(jit, false) else { return };
        for mib in 16..32 {
            m.ram.write32((L1 + mib * 4) as u64, supersection(0)).unwrap();
        }
        assert_eq!(m.load(x), 0xa0);
        // the guest replaces the supersection with sections, x's MiB now to PA_B's
        for mib in 16..32 {
            m.ram.write32((L1 + mib * 4) as u64, section((mib - 16) << 20)).unwrap();
        }
        m.ram.write32((L1 + 0x15 * 4) as u64, section(PA_B)).unwrap();
        assert_eq!(m.around(x, &[NOP], 0), (0xa0, 0xa0), "jit={jit}: not cached");
        assert_eq!(m.around(x, &[tlbi(7, 1)], S + 0x0020_0000), (0xa0, 0xb0), "jit={jit}: stale supersection");
    }
}

/// Inner-shareable operations reach the other core as what they are: TLBIMVAIS drops that page
/// there (and keeps the others), TLBIALLIS and TLBIASIDIS everything; two operations before
/// the machine passes them on become one that covers both.
#[test]
fn inner_shareable_operations_reach_the_other_core() {
    for jit in modes() {
        let Some(mut a) = M::new(jit, false) else { return };
        let Some(mut b) = M::new(jit, false) else { return };
        let warm = |b: &mut M| {
            b.map(X, PA_A, false);
            b.map(Y, PA_A + 0x4000, false);
            b.cpu.tlb_flush();
            assert_eq!((b.load(X), b.load(Y)), (0xa0, 0xa1));
            // the shared tables change (the cores have their own RAM copies here)
            b.map(X, PA_B, false);
            b.map(Y, PA_B + 0x4000, false);
        };
        let pass = |a: &mut M, b: &mut M, ops: &[(u32, u32)]| {
            for &(op, r0) in ops {
                a.cpu.r[0] = r0;
                a.run(&[op]);
                assert!(a.cpu.tlb_broadcast);
            }
            let op = a.cpu.take_tlb_broadcast();
            assert!(!a.cpu.tlb_broadcast);
            b.cpu.tlb_apply(op);
            op
        };
        warm(&mut b);
        assert_eq!(pass(&mut a, &mut b, &[(tlbi(3, 1), X | ASID)]), TlbOp::Page(X | ASID));
        assert_eq!((b.load(X), b.load(Y)), (0xb0, 0xa1), "jit={jit}: TLBIMVAIS");
        warm(&mut b);
        assert_eq!(pass(&mut a, &mut b, &[(tlbi(3, 3), Y)]), TlbOp::Page(Y));
        assert_eq!((b.load(X), b.load(Y)), (0xa0, 0xb1), "jit={jit}: TLBIMVAAIS");
        warm(&mut b);
        assert_eq!(pass(&mut a, &mut b, &[(tlbi(3, 0), 0)]), TlbOp::All);
        assert_eq!((b.load(X), b.load(Y)), (0xb0, 0xb1), "jit={jit}: TLBIALLIS");
        warm(&mut b);
        assert_eq!(pass(&mut a, &mut b, &[(tlbi(3, 2), ASID)]), TlbOp::All);
        assert_eq!((b.load(X), b.load(Y)), (0xb0, 0xb1), "jit={jit}: TLBIASIDIS");
        warm(&mut b);
        pass(&mut a, &mut b, &[(tlbi(3, 1), X | ASID), (tlbi(3, 1), Y | ASID)]);
        assert_eq!((b.load(X), b.load(Y)), (0xb0, 0xb1), "jit={jit}: two TLBIMVAIS");
        // a local operation is not broadcast
        a.cpu.r[0] = 0;
        a.run(&[tlbi(7, 0)]);
        assert!(!a.cpu.tlb_broadcast);
    }
}

/// Many translations between flushes (more than the flush remembers) are all dropped.
#[test]
fn flush_after_many_fills() {
    for jit in modes() {
        let Some(mut m) = M::new(jit, false) else { return };
        // MiB 4's 256 pages, each to its own page of PA_A's MiB (values: the page number)
        for p in 0..256u32 {
            m.map(0x0040_0000 + (p << 12), PA_A + (p << 12), false);
            m.ram.write32((PA_A + (p << 12)) as u64, p).unwrap();
            m.ram.write32((PA_B + (p << 12)) as u64, 0x100 + p).unwrap();
        }
        for p in 0..256u32 {
            assert_eq!(m.load(0x0040_0000 + (p << 12)), p);
        }
        for p in 0..256u32 {
            m.map(0x0040_0000 + (p << 12), PA_B + (p << 12), false);
        }
        assert_eq!(m.load(0x0040_0000 + (200 << 12)), 200, "jit={jit}: not cached");
        m.cpu.r[0] = 0;
        m.run(&[tlbi(7, 0)]);
        for p in 0..256u32 {
            assert_eq!(m.load(0x0040_0000 + (p << 12)), 0x100 + p, "jit={jit}: page {p}");
        }
    }
}
