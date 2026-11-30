//! Job capture and replay, for measuring and comparing the GPU model on the host without
//! running the guest.
//!
//! `SBC_V3D_CAPTURE=FILE` writes the jobs the GPU runs to FILE: for each job, its registers and
//! everything the GPU can reach through its MMU at the moment the job starts (each distinct
//! 4 KiB page once, by content). `SBC_V3D_CAPTURE_SKIP=N` leaves out the first N jobs (start-up:
//! texture uploads, the first frames) and `SBC_V3D_CAPTURE_JOBS=M` stops after M jobs (default
//! 64), so a capture holds a few steady frames of one scene.
//!
//! `replay` runs a capture's jobs again in the same order, each on the memory it started from,
//! and reports the host time each took and a hash of the GPU-visible memory after it: two
//! builds (or the interpreter and the shader JIT) that render the same must give the same hashes.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};

use crate::{Exec, Job};

const PAGE: usize = 4096;
const PTE_VALID: u32 = 1 << 28;

/// A fast 64-bit hash of a byte string (multiply-xor over 8-byte words), for page contents.
fn page_hash(p: &[u8]) -> u64 {
    fold(0x9e37_79b9_7f4a_7c15, p)
}

fn fold(mut h: u64, p: &[u8]) -> u64 {
    for c in p.chunks(8) {
        let mut w = [0u8; 8];
        w[..c.len()].copy_from_slice(c);
        h = (h ^ u64::from_le_bytes(w)).wrapping_mul(0x0000_0100_0000_01b3).rotate_left(29);
    }
    h ^ (h >> 32)
}

pub(crate) struct Capture {
    out: std::io::BufWriter<std::fs::File>,
    seen: HashSet<u64>,
    skip: u64,
    left: u64,
}

impl Capture {
    pub(crate) fn from_env() -> Option<Capture> {
        let path = std::env::var_os("SBC_V3D_CAPTURE")?;
        let num = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let f = std::fs::File::create(&path).map_err(|e| eprintln!("v3d: capture {path:?}: {e}")).ok()?;
        let mut out = std::io::BufWriter::new(f);
        out.write_all(b"V3DCAP1\n").ok()?;
        Some(Capture { out, seen: HashSet::new(), skip: num("SBC_V3D_CAPTURE_SKIP", 0), left: num("SBC_V3D_CAPTURE_JOBS", 64) })
    }

    /// Record `job` with the memory it starts from (page table at `pt` in `ram`).
    pub(crate) fn job(&mut self, job: &Job, ram: &[u8], pt: u64, mmu: bool, bins: u32) {
        if self.skip > 0 { self.skip -= 1; return; }
        if self.left == 0 { return; }
        self.left -= 1;
        let _ = self.write_job(job, ram, pt, mmu, bins);
        if self.left == 0 { let _ = self.out.flush(); eprintln!("\rv3d: capture complete\r"); }
    }

    fn write_job(&mut self, job: &Job, ram: &[u8], pt: u64, mmu: bool, bins: u32) -> std::io::Result<()> {
        let mut pages: Vec<(u32, u64)> = Vec::new();
        if mmu {
            for vp in 0..(1u32 << 20) {
                let e = pt as usize + vp as usize * 4;
                if e + 4 > ram.len() { break; }
                let pte = u32::from_le_bytes(ram[e..e + 4].try_into().unwrap());
                if pte & PTE_VALID == 0 { continue; }
                let pa = ((pte & 0x00ff_ffff) as usize) << 12;
                if pa + PAGE > ram.len() { continue; }
                let p = &ram[pa..pa + PAGE];
                let h = page_hash(p);
                if self.seen.insert(h) {
                    self.out.write_all(b"P")?;
                    self.out.write_all(&h.to_le_bytes())?;
                    self.out.write_all(p)?;
                }
                pages.push((vp, h));
            }
        }
        let (kind, regs): (u8, Vec<u32>) = match job {
            &Job::Bin { start, end, qma, qms, qts } => (0, vec![start, end, qma, qms, qts]),
            &Job::Render { start, end } => (1, vec![start, end]),
            Job::Tfu { regs, irq } => (2, regs.iter().copied().chain([*irq as u32]).collect()),
            Job::Csd { cfg } => (3, cfg.clone()),
        };
        self.out.write_all(b"J")?;
        self.out.write_all(&[kind])?;
        self.out.write_all(&bins.to_le_bytes())?;
        self.out.write_all(&(regs.len() as u32).to_le_bytes())?;
        for r in &regs { self.out.write_all(&r.to_le_bytes())?; }
        self.out.write_all(&(pages.len() as u32).to_le_bytes())?;
        for (vp, h) in &pages { self.out.write_all(&vp.to_le_bytes())?; self.out.write_all(&h.to_le_bytes())?; }
        self.out.flush()
    }
}

/// One captured job.
pub struct CapJob {
    pub kind: u8,
    pub bins: u32,
    pub regs: Vec<u32>,
    pub pages: Vec<(u32, u64)>,
}

impl CapJob {
    pub fn kind_name(&self) -> &'static str { ["bin", "render", "tfu", "csd"][self.kind as usize & 3] }
}

/// A capture read back: the page contents by hash and the jobs.
pub struct Captured {
    pub pages: HashMap<u64, Box<[u8]>>,
    pub jobs: Vec<CapJob>,
}

pub fn load(path: &std::path::Path) -> std::io::Result<Captured> {
    let mut r = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != b"V3DCAP1\n" { return Err(std::io::Error::other("not a V3D capture")); }
    let mut c = Captured { pages: HashMap::new(), jobs: Vec::new() };
    let u32_ = |r: &mut dyn Read| -> std::io::Result<u32> { let mut b = [0; 4]; r.read_exact(&mut b)?; Ok(u32::from_le_bytes(b)) };
    let u64_ = |r: &mut dyn Read| -> std::io::Result<u64> { let mut b = [0; 8]; r.read_exact(&mut b)?; Ok(u64::from_le_bytes(b)) };
    loop {
        let mut t = [0u8; 1];
        if r.read(&mut t)? == 0 { break; }
        match t[0] {
            b'P' => {
                let h = u64_(&mut r)?;
                let mut p = vec![0u8; PAGE].into_boxed_slice();
                r.read_exact(&mut p)?;
                c.pages.insert(h, p);
            }
            b'J' => {
                let mut k = [0u8; 1];
                r.read_exact(&mut k)?;
                let bins = u32_(&mut r)?;
                let n = u32_(&mut r)?;
                let regs = (0..n).map(|_| u32_(&mut r)).collect::<Result<Vec<_>, _>>()?;
                let n = u32_(&mut r)?;
                let pages = (0..n).map(|_| Ok((u32_(&mut r)?, u64_(&mut r)?))).collect::<std::io::Result<Vec<_>>>()?;
                c.jobs.push(CapJob { kind: k[0], bins, regs, pages });
            }
            _ => return Err(std::io::Error::other("bad capture record")),
        }
    }
    Ok(c)
}

/// Guest memory for a replay: the page table at 0 (4 MiB for the 4 GiB space), then a
/// physical page for each virtual page any job maps.
pub struct ReplayMem {
    pub ram: Vec<u8>,
    frame: HashMap<u32, usize>,
}

pub const PT_BYTES: usize = 4 << 20;

impl ReplayMem {
    pub fn new(c: &Captured) -> ReplayMem {
        let mut frame = HashMap::new();
        for j in &c.jobs { for &(vp, _) in &j.pages { let n = frame.len(); frame.entry(vp).or_insert(n); } }
        ReplayMem { ram: vec![0u8; PT_BYTES + frame.len() * PAGE], frame }
    }

    /// Lay out `j`'s memory: its pages, and a page table mapping exactly them.
    pub fn load(&mut self, c: &Captured, j: &CapJob) {
        self.ram[..PT_BYTES].fill(0);
        for &(vp, h) in &j.pages {
            let f = self.frame[&vp];
            let pa = PT_BYTES + f * PAGE;
            self.ram[pa..pa + PAGE].copy_from_slice(&c.pages[&h]);
            let pte = PTE_VALID | (1 << 29) | (pa >> 12) as u32;
            self.ram[vp as usize * 4..vp as usize * 4 + 4].copy_from_slice(&pte.to_le_bytes());
        }
    }

    /// A hash of the memory `j` maps (what a job could have written).
    pub fn hash(&self, j: &CapJob) -> u64 {
        let mut h = 0u64;
        for &(vp, _) in &j.pages {
            let pa = PT_BYTES + self.frame[&vp] * PAGE;
            h = fold(h ^ vp as u64, &self.ram[pa..pa + PAGE]);
        }
        h
    }
}

/// The result of replaying one job.
pub struct Replayed { pub ns: u64, pub insns: u64, pub hash: u64 }

/// Replays captured jobs on an executor of their own.
pub struct Replayer { exec: Exec }

impl Default for Replayer { fn default() -> Self { Self::new() } }

impl Replayer {
    pub fn new() -> Replayer {
        Replayer { exec: Exec { code: crate::Code::default(), binned: HashMap::new(), bin_jobs: HashMap::new(), jobs: [0; 4], insns: 0, host_ns: [0; 4], bins: 0, capture: None } }
    }

    /// Run job `j` on `mem` (loaded with `ReplayMem::load` first).
    pub fn run(&mut self, mem: &mut ReplayMem, j: &CapJob) -> Replayed {
        let job = match j.kind {
            0 => Job::Bin { start: j.regs[0], end: j.regs[1], qma: j.regs[2], qms: j.regs[3], qts: j.regs[4] },
            1 => Job::Render { start: j.regs[0], end: j.regs[1] },
            2 => Job::Tfu { regs: j.regs[..j.regs.len() - 1].to_vec(), irq: j.regs[j.regs.len() - 1] != 0 },
            _ => Job::Csd { cfg: j.regs.clone() },
        };
        self.exec.bins = j.bins;
        let i0 = self.exec.insns;
        let d = self.exec.run(&job, &mut mem.ram, 0, true, 0);
        Replayed { ns: d.ns, insns: self.exec.insns - i0, hash: mem.hash(j) }
    }
}
