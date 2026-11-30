//! One warp instruction's view of RAM shared between GPU workers (`Memory::split`).
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// The shared words one warp instruction has read, each read once: lanes that read the same
/// bytes see one value, as on the GPU (one request per instruction and sector), even while
/// another worker stores there. Lanes that disagreed split the warp: cuBLAS's split-K slices
/// spin with all 32 lanes on one semaphore, and a warp half of which saw it set ran the
/// barriers after the loop out of step with the rest of its workgroup (wrong results, no
/// message). For the split memories' per-lane loads (Tegra210's and Tegra234's).
pub struct Snapshot {
    words: [(usize, u64); SLOTS],
    used: usize,
}

/// Room for the words of a warp's aligned accesses of up to 8 bytes (32 lanes, a word each),
/// with space to spare for the open addressing; past that (16-byte gathers from 32 different
/// places) the rest are read as they come.
const SLOTS: usize = 64;

impl Default for Snapshot {
    fn default() -> Self {
        Self { words: [(usize::MAX, 0); SLOTS], used: 0 }
    }
}

impl Snapshot {
    /// Shared word `o` (`o` < `ram.len()`), read the first time it is asked for.
    #[inline]
    fn word(&mut self, ram: &[AtomicU64], o: usize) -> u64 {
        let mut s = (o ^ o >> 6) % SLOTS;
        loop {
            match self.words[s] {
                (k, v) if k == o => return v,
                (usize::MAX, _) if self.used < SLOTS - 1 => {
                    let v = ram[o].load(Relaxed);
                    self.words[s] = (o, v);
                    self.used += 1;
                    return v;
                }
                (usize::MAX, _) => return ram[o].load(Relaxed),
                _ => s = (s + 1) % SLOTS,
            }
        }
    }

    /// The bytes at byte offset `at` of `ram`, each word as this instruction first read it.
    /// False if they are not all in `ram`.
    pub fn load(&mut self, ram: &[AtomicU64], at: usize, out: &mut [u8]) -> bool {
        if at.checked_add(out.len()).is_none_or(|e| e > ram.len() * 8) {
            return false;
        }
        let mut k = 0;
        while k < out.len() {
            let (o, sh) = ((at + k) / 8, (at + k) % 8);
            let m = (8 - sh).min(out.len() - k);
            out[k..k + m].copy_from_slice(&self.word(ram, o).to_le_bytes()[sh..sh + m]);
            k += m;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A word read once by an instruction keeps the value it had for the instruction's other
    /// lanes, also when it changes in between.
    #[test]
    fn a_snapshot_reads_each_word_once() {
        let ram: Vec<AtomicU64> = (0..64).map(|_| AtomicU64::new(0)).collect();
        ram[5].store(0x1111_2222_3333_4444, Relaxed);
        let mut s = Snapshot::default();
        let mut out = [0u8; 4];
        assert!(s.load(&ram, 5 * 8 + 4, &mut out));
        assert_eq!(u32::from_le_bytes(out), 0x1111_2222);
        ram[5].store(0, Relaxed);
        ram[6].store(0x77, Relaxed);
        // the same word again, and an access across words 5 and 6 (6 read now)
        assert!(s.load(&ram, 5 * 8, &mut out));
        assert_eq!(u32::from_le_bytes(out), 0x3333_4444);
        let mut wide = [0u8; 8];
        assert!(s.load(&ram, 5 * 8 + 4, &mut wide));
        assert_eq!(u64::from_le_bytes(wide), 0x77_1111_2222);
        assert!(!s.load(&ram, 63 * 8 + 4, &mut wide));
        // more words than it has room for are still read (each as it comes)
        for o in 0..64 {
            ram[o].store(o as u64 + 100, Relaxed);
            assert!(s.load(&ram, o * 8, &mut wide));
            if o != 5 && o != 6 {
                assert_eq!(u64::from_le_bytes(wide), o as u64 + 100, "word {o}");
            }
        }
    }
}
