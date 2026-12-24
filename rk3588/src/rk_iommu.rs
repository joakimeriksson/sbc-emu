//! Rockchip's IOMMU, version 2 (`rockchip,iommu-v2`, Linux `rockchip-iommu.c`): the MMU in front
//! of a media block's bus master (the RK3566's ISP and video encoder here). One or more register
//! banks of 0x40 bytes; Linux programs every bank of an instance alike, so translation uses the
//! first.
//!
//! The model keeps the driver's handshakes immediate: STATUS follows ENABLE/DISABLE_PAGING and
//! ENABLE/DISABLE_STALL on the command write itself (the driver polls each for at most a
//! millisecond), stall stays on after paging goes off until DISABLE_STALL, and FORCE_RESET clears
//! the bank (an instance without `rockchip,disable-mmu-reset` checks DTE_ADDR reads back 0xCAFEB000
//! first, then that it reads 0 after the reset). Translation walks the two-level table in guest RAM
//! on every page (no TLB, so the driver's zaps have nothing to flush). An address that does not
//! translate is dropped (a write) or reads as zero, and no page fault is raised: Linux's fault
//! handlers would only map a spare page there.

pub const BANK_SIZE: u64 = 0x40;

const DTE_ADDR: u64 = 0x00;
const STATUS: u64 = 0x04;
const COMMAND: u64 = 0x08;
const PAGE_FAULT_ADDR: u64 = 0x0c;
const INT_RAWSTAT: u64 = 0x14;
const INT_CLEAR: u64 = 0x18;
const INT_MASK: u64 = 0x1c;
const INT_STATUS: u64 = 0x20;
const AUTO_GATING: u64 = 0x24;

const STATUS_PAGING: u32 = 1 << 0;
const STATUS_STALL: u32 = 1 << 2;
const STATUS_IDLE: u32 = 1 << 3;
const STATUS_REPLAY_EMPTY: u32 = 1 << 4;
const STATUS_STALL_NOT_ACTIVE: u32 = 1 << 31;

#[derive(Default, Clone)]
struct Bank {
    dte: u32,
    paging: bool,
    stall: bool,
    int_mask: u32,
    int_raw: u32,
    auto_gating: u32,
}
emu_core::snap_struct!(Bank { dte, paging, stall, int_mask, int_raw, auto_gating });

/// An IOMMU instance: its banks.
pub struct RkIommu {
    banks: Vec<Bank>,
    /// accesses that did not translate (dropped writes, zero reads)
    pub misses: u64,
}

impl RkIommu {
    pub fn new(banks: usize) -> Self {
        Self { banks: vec![Bank::default(); banks.max(1)], misses: 0 }
    }

    pub fn read(&self, bank: usize, off: u64) -> u32 {
        let Some(b) = self.banks.get(bank) else { return 0 };
        match off & !3 {
            DTE_ADDR => b.dte,
            STATUS => {
                let mut s = STATUS_IDLE | STATUS_REPLAY_EMPTY;
                if b.paging {
                    s |= STATUS_PAGING;
                }
                if b.stall {
                    s |= STATUS_STALL;
                } else {
                    s |= STATUS_STALL_NOT_ACTIVE;
                }
                s
            }
            PAGE_FAULT_ADDR => 0,
            INT_RAWSTAT => b.int_raw,
            INT_MASK => b.int_mask,
            INT_STATUS => b.int_raw & b.int_mask,
            AUTO_GATING => b.auto_gating,
            _ => 0,
        }
    }

    pub fn write(&mut self, bank: usize, off: u64, v: u32) {
        let Some(b) = self.banks.get_mut(bank) else { return };
        match off & !3 {
            DTE_ADDR => b.dte = v,
            COMMAND => match v {
                0 => b.paging = true,
                1 => b.paging = false,
                2 => b.stall = b.stall || b.paging,
                3 => b.stall = false,
                6 => *b = Bank::default(),
                _ => {} // ZAP_CACHE, PAGE_FAULT_DONE: no TLB, no faults
            },
            INT_CLEAR => b.int_raw &= !v,
            INT_MASK => b.int_mask = v,
            AUTO_GATING => b.auto_gating = v,
            _ => {}
        }
    }

    /// Any interrupt pending (never: faults are not raised).
    pub fn irq(&self) -> bool {
        self.banks.iter().any(|b| b.int_raw & b.int_mask != 0)
    }

    /// The physical address a v2 table entry names.
    fn entry_address(e: u32) -> u64 {
        u64::from(e & 0xffff_f000) | (u64::from(e & 0xf00) << 24) | (u64::from(e & 0xf0) << 32)
    }

    fn read32(ram: &[u8], pa: u64) -> Option<u32> {
        let a = usize::try_from(pa).ok()?;
        Some(u32::from_le_bytes(ram.get(a..a + 4)?.try_into().ok()?))
    }

    /// The physical address of `iova`, through bank 0's table (as given with paging off).
    pub fn translate(&self, ram: &[u8], iova: u32, write: bool) -> Option<u64> {
        let b = &self.banks[0];
        if !b.paging {
            return Some(u64::from(iova));
        }
        let dt = Self::entry_address(b.dte);
        let dte = Self::read32(ram, dt + 4 * u64::from(iova >> 22))?;
        if dte & 1 == 0 {
            return None;
        }
        let pte = Self::read32(ram, Self::entry_address(dte) + 4 * u64::from((iova >> 12) & 0x3ff))?;
        if pte & 1 == 0 || (write && pte & 4 == 0) {
            return None;
        }
        Some(Self::entry_address(pte) | u64::from(iova & 0xfff))
    }

    /// Write `data` at `iova` and on, page by page; pages that do not translate are skipped.
    pub fn write_bytes(&mut self, ram: &mut [u8], iova: u32, data: &[u8]) {
        let mut done = 0usize;
        while done < data.len() {
            let a = iova.wrapping_add(done as u32);
            let n = ((0x1000 - (a & 0xfff)) as usize).min(data.len() - done);
            match self.translate(ram, a, true).and_then(|pa| usize::try_from(pa).ok()) {
                Some(pa) if pa + n <= ram.len() => ram[pa..pa + n].copy_from_slice(&data[done..done + n]),
                _ => self.misses += 1,
            }
            done += n;
        }
    }

    /// Read `out.len()` bytes from `iova` and on; pages that do not translate read as zeros.
    pub fn read_bytes(&mut self, ram: &[u8], iova: u32, out: &mut [u8]) {
        let mut done = 0usize;
        while done < out.len() {
            let a = iova.wrapping_add(done as u32);
            let n = ((0x1000 - (a & 0xfff)) as usize).min(out.len() - done);
            match self.translate(ram, a, false).and_then(|pa| usize::try_from(pa).ok()) {
                Some(pa) if pa + n <= ram.len() => out[done..done + n].copy_from_slice(&ram[pa..pa + n]),
                _ => {
                    out[done..done + n].fill(0);
                    self.misses += 1;
                }
            }
            done += n;
        }
    }
}

impl emu_core::snap::Snap for RkIommu {
    fn save(&self, w: &mut emu_core::snap::W) {
        w.u64(self.banks.len() as u64);
        for b in &self.banks {
            b.save(w);
        }
    }
    fn load(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        let n = r.u64()? as usize;
        self.banks = vec![Bank::default(); n.max(1)];
        for b in self.banks.iter_mut().take(n) {
            b.load(r)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshakes_and_translation() {
        let mut m = RkIommu::new(2);
        // the driver's enable: stall (no-op, paging off), DTE, zap, mask, paging on, stall off
        m.write(0, COMMAND, 2);
        assert_eq!(m.read(0, STATUS) & STATUS_STALL, 0, "stall needs paging on");
        let mut ram = vec![0u8; 0x10000];
        // directory at 0x1000, one table at 0x2000 mapping IOVA 0xfff0_0000 to 0x8000
        let iova = 0xfff0_0123u32;
        let dt = 0x1000usize + 4 * (iova >> 22) as usize;
        ram[dt..dt + 4].copy_from_slice(&(0x2000u32 | 1).to_le_bytes());
        let pt = 0x2000usize + 4 * ((iova >> 12) & 0x3ff) as usize;
        ram[pt..pt + 4].copy_from_slice(&(0x8000u32 | 7).to_le_bytes());
        m.write(0, DTE_ADDR, 0x1000);
        m.write(0, COMMAND, 0);
        assert_ne!(m.read(0, STATUS) & STATUS_PAGING, 0);
        m.write(0, COMMAND, 2);
        assert_ne!(m.read(0, STATUS) & STATUS_STALL, 0);
        m.write(0, COMMAND, 1);
        assert_ne!(m.read(0, STATUS) & STATUS_STALL, 0, "stall outlives paging");
        m.write(0, COMMAND, 3);
        m.write(0, COMMAND, 0);
        assert_eq!(m.translate(&ram, iova, true), Some(0x8123));
        assert_eq!(m.translate(&ram, 0x1000, false), None);
        m.write_bytes(&mut ram, iova, &[1, 2, 3]);
        assert_eq!(&ram[0x8123..0x8126], &[1, 2, 3]);
        // the reset check of an instance without disable-mmu-reset
        m.write(1, DTE_ADDR, 0xcafe_b000);
        assert_eq!(m.read(1, DTE_ADDR), 0xcafe_b000);
        m.write(1, COMMAND, 6);
        assert_eq!(m.read(1, DTE_ADDR), 0);
    }
}
