//! The RK3566's video encoder (`rkvenc`, VEPU540, `rockchip,rkv-encoder-v1`) as Rockchip's MPP
//! drives it: the kernel's `mpp_rkvenc` writes a job's registers, then START; the block reads the
//! picture and writes the slice through its IOMMU (`rkvenc_mmu`, two banks at +0xf00 and +0xf40),
//! fills its status registers and raises its interrupt once. Pollen's mediad reaches it through
//! GStreamer's `mpph264enc` (constrained baseline, CAVLC).
//!
//! H.264 only (`enc_stnd` 0; an HEVC job completes with no output and the stream overflow status,
//! which MPP drops). MPP writes the SPS and PPS itself, ahead of the hardware's bytes; the block
//! writes the whole slice NAL (start code, header from the syntax registers 103-114, data) with
//! `peripherals::h264`: Intra 16x16 and P_Skip macroblocks, no deblocking (the slice says
//! `disable_deblocking_filter_idc` 1, legal under MPP's PPS, which MPP does not parse back). The
//! reconstruction of each reference picture is kept here, by the address MPP gives for its recon
//! buffer, and found again by the reference buffer's address; the FBC buffers in guest memory stay
//! untouched (nothing reads them). A P picture whose reference is not known is coded all intra.
//!
//! Timing: the job completes 16 ms of virtual time after START: one frame at the real block's rated
//! 1080p60, inside a 30 fps camera's 33 ms. The picture is read at START and encoded on a thread of
//! its own meanwhile (a whole intra frame is ~25 ms of host time); the end, when the slice reaches
//! guest memory and the interrupt rises, waits for that thread if it has not finished. So the
//! stream and its timing are the same on every run, and the emulated CPU keeps running while the
//! block works, as beside the real one. Without threads (the browser) it encodes at START.
use crate::rk_iommu::RkIommu;
use peripherals::h264::{self, Picture, Slice};
use std::collections::VecDeque;

pub const BASE: u64 = 0xfdf4_0000;
/// The decoded window: the registers, the L2 window, the OSD palette, the cache clear at 0x884
/// (beyond the DT's 0x400) and the IOMMU banks
pub const SIZE: u64 = 0x1000;
pub const IRQ: usize = 32 + 140;
pub const MMU_IRQS: [usize; 2] = [32 + 141, 32 + 142];
pub const MMU: u64 = BASE + 0xf00;
const JOB_NS: u64 = 16_000_000;
/// Reference reconstructions kept (MPP cycles two or three recon buffers)
const KEPT: usize = 4;

const VERSION: u32 = 0x5020_1301;
const ENC_STRT: usize = 0x004 / 4;
const ENC_CLR: usize = 0x008 / 4;
const INT_MSK: usize = 0x014 / 4;
const INT_CLR: usize = 0x018 / 4;
const INT_STA: usize = 0x01c / 4;
const L2_ADDR: usize = 0x3f0 / 4;
const L2_WRITE: usize = 0x3f4 / 4;
const L2_READ: usize = 0x3f8 / 4;

/// What a finished job reports.
#[derive(Default, Debug, Clone)]
pub struct JobLog {
    pub jobs: u64,
    pub bytes: u64,
    pub intra_only_p: u64,
    pub refused: u64,
    pub last: String,
}

/// A job's slice and picture geometry, read at its start, for its end.
struct Prepared {
    slice: Slice,
    cw: usize,
    ch: usize,
    w: usize,
    h: usize,
    idr: bool,
    p: bool,
    pic: u32,
}

/// A job's encode, between its start and its end.
enum Encoding {
    /// refused at its start: the status to raise at its end
    Refused(u32),
    /// on its own thread
    #[cfg(not(target_arch = "wasm32"))]
    Running(Prepared, std::thread::JoinHandle<(h264::Encoder, Vec<u8>)>),
    /// done already (without threads)
    #[cfg(target_arch = "wasm32")]
    Done(Prepared, h264::Encoder, Vec<u8>),
}

pub struct Rkvenc {
    regs: Vec<u32>,
    l2: Vec<u32>,
    pub mmu: RkIommu,
    /// the job running: (when it completes, its registers)
    job: Option<(u64, Vec<u32>)>,
    refs: VecDeque<(u32, Picture)>,
    enc: Option<h264::Encoder>,
    /// the running job's encode, from the first service after START to the job's end
    encoding: Option<Encoding>,
    pub log: JobLog,
}

impl Default for Rkvenc {
    fn default() -> Self {
        Self { regs: vec![0; 0x400 / 4], l2: vec![0; 0x400], mmu: RkIommu::new(2), job: None, refs: VecDeque::new(), enc: None, encoding: None, log: JobLog::default() }
    }
}

fn bits(v: u32, lo: u32, n: u32) -> u32 {
    (v >> lo) & ((1 << n) - 1)
}
fn signed(v: u32, n: u32) -> i32 {
    let s = 32 - n;
    ((v << s) as i32) >> s
}

impl Rkvenc {
    pub fn contains(addr: u64) -> bool {
        (BASE..BASE + SIZE).contains(&addr)
    }

    pub fn read(&mut self, addr: u64) -> u32 {
        let off = addr - BASE;
        if off >= 0xf00 {
            return if off < 0xf80 { self.mmu.read(((off - 0xf00) / 0x40) as usize, off % 0x40) } else { 0 };
        }
        let i = (off / 4) as usize;
        match i {
            0 => VERSION,
            L2_READ => self.l2.get(self.regs[L2_ADDR] as usize / 4).copied().unwrap_or(0),
            _ if i < self.regs.len() => self.regs[i],
            _ => 0,
        }
    }

    pub fn write(&mut self, addr: u64, v: u32, now: u64) {
        let off = addr - BASE;
        if off >= 0xf00 {
            if off < 0xf80 {
                self.mmu.write(((off - 0xf00) / 0x40) as usize, off % 0x40, v);
            }
            return;
        }
        let i = (off / 4) as usize;
        match i {
            0 => {}
            ENC_STRT => {
                if bits(v, 8, 2) == 1 && self.job.is_none() {
                    self.job = Some((now + JOB_NS, self.regs.clone()));
                }
            }
            ENC_CLR => {
                if v & 3 != 0 {
                    self.job = None;
                    // a thread still encoding finishes on its own, unheard. It takes the encoder
                    // with it, and the next job starts a fresh one: nothing is lost, since an
                    // `h264::Encoder` keeps only its reconstruction, which `encode_with`
                    // overwrites from the job's reference (`refs`, kept here)
                    self.encoding = None;
                    self.regs[INT_STA] |= 1 << 2;
                }
            }
            INT_CLR => self.regs[INT_STA] &= !v,
            INT_STA => self.regs[INT_STA] &= !v,
            L2_WRITE => {
                if let Some(x) = self.l2.get_mut(self.regs[L2_ADDR] as usize / 4) {
                    *x = v;
                }
            }
            // the status block is the hardware's: the kernel's backward write of the job's
            // registers stores zeros over it, which change nothing
            0x84..=0xd0 => {}
            _ if i < self.regs.len() => self.regs[i] = v,
            _ => {} // the OSD palette, the cache clear
        }
    }

    pub fn irq(&self) -> bool {
        self.regs[INT_STA] & !self.regs[INT_MSK] & 0x1ff != 0
    }

    pub fn lines(&self) -> [(usize, bool); 3] {
        let m = self.mmu.irq();
        [(IRQ, self.irq()), (MMU_IRQS[0], m), (MMU_IRQS[1], m)]
    }

    /// The job's start (now, if its picture has not been read yet), then its end.
    pub fn next_event(&self) -> Option<u64> {
        self.job.as_ref().map(|j| if self.encoding.is_none() { j.0 - JOB_NS } else { j.0 })
    }

    pub fn service(&mut self, now: u64, ram: &mut [u8]) {
        // a job has started: read its picture, and encode it while the CPU runs on
        if self.encoding.is_none() && self.job.is_some() {
            let r = self.job.as_ref().unwrap().1.clone();
            let encoding = match self.prepare(&r, ram) {
                Err(status) => Encoding::Refused(status),
                Ok((prep, enc, src, reference)) => self.encode(prep, enc, src, reference),
            };
            self.encoding = Some(encoding);
        }
        if self.job.as_ref().is_some_and(|j| now >= j.0) {
            let (_, r) = self.job.take().unwrap();
            let status = match self.encoding.take() {
                Some(Encoding::Refused(status)) => status,
                #[cfg(not(target_arch = "wasm32"))]
                Some(Encoding::Running(prep, handle)) => match handle.join() {
                    Ok((enc, out)) => self.finish(&r, ram, prep, enc, out),
                    Err(_) => self.refused("the encoder thread panicked".into()),
                },
                #[cfg(target_arch = "wasm32")]
                Some(Encoding::Done(prep, enc, out)) => self.finish(&r, ram, prep, enc, out),
                None => 0,
            };
            self.regs[INT_STA] |= status;
        }
    }

    /// The encode, on its own thread.
    #[cfg(not(target_arch = "wasm32"))]
    fn encode(&mut self, prep: Prepared, mut enc: h264::Encoder, src: Picture, reference: Option<Picture>) -> Encoding {
        let slice = prep.slice.clone();
        let work = std::thread::Builder::new().name("rkvenc".into()).spawn(move || {
            let out = enc.encode_with(&src, &slice, reference.as_ref());
            (enc, out)
        });
        match work {
            Ok(handle) => Encoding::Running(prep, handle),
            Err(e) => Encoding::Refused(self.refused(format!("no encoder thread: {e}"))),
        }
    }

    /// The encode, at once (no threads).
    #[cfg(target_arch = "wasm32")]
    fn encode(&mut self, prep: Prepared, mut enc: h264::Encoder, src: Picture, reference: Option<Picture>) -> Encoding {
        let out = enc.encode_with(&src, &prep.slice, reference.as_ref());
        Encoding::Done(prep, enc, out)
    }

    /// A refused job: its reason kept, the status block cleared. Returns the interrupt status.
    fn refused(&mut self, why: String) -> u32 {
        self.log.refused += 1;
        self.log.last = why;
        for x in &mut self.regs[0x84..=0xd0] {
            *x = 0;
        }
        1 << 4 // STREAM_OVERFLOW: the kernel resets the block, MPP drops the frame
    }

    /// A job's start: the picture at the source registers and the slice from the syntax registers,
    /// with the encoder and the reference picture to code it with; or the status of a refusal.
    #[allow(clippy::type_complexity)]
    fn prepare(&mut self, r: &[u32], ram: &mut [u8]) -> Result<(Prepared, h264::Encoder, Picture, Option<Picture>), u32> {
        self.log.jobs += 1;
        let reg = |off: usize| r[off / 4];
        let pic = reg(0x034);
        if pic & 1 != 0 {
            return Err(self.refused("HEVC job (enc_stnd 1): only H.264 is modelled".into()));
        }
        let pps = reg(0x1a4);
        if pps & 3 != 0 {
            return Err(self.refused(format!("CABAC or 8x8 transform asked (SYNT_PPS {pps:#x}): only CAVLC baseline is modelled")));
        }
        let rsl = reg(0x030);
        let (w, h) = (((bits(rsl, 0, 9) + 1) * 8) as usize, ((bits(rsl, 16, 9) + 1) * 8) as usize);
        let (cw, ch) = (w.div_ceil(16) * 16, h.div_ceil(16) * 16);
        let fmt = bits(reg(0x044), 2, 4);
        let strd = reg(0x114);
        let (s0, s1) = (bits(strd, 0, 16) as usize, bits(strd, 16, 16) as usize);
        let mut src = Picture::new(cw, ch);
        match fmt {
            6 | 8 | 9 => {}
            f => return Err(self.refused(format!("source format {f} (NV12 6, YUYV 8 and UYVY 9 are modelled)"))),
        }
        // the picture, through the IOMMU, edges repeated out to the macroblock size
        let rows = h.min(ch);
        if fmt == 6 {
            let mut line = vec![0u8; s0.max(w)];
            for y in 0..ch {
                self.mmu.read_bytes(ram, reg(0x118).wrapping_add((y.min(rows - 1) * s0) as u32), &mut line[..w]);
                let row = &mut src.y[y * cw..(y + 1) * cw];
                row[..w].copy_from_slice(&line[..w]);
                let last = row[w - 1];
                row[w..].fill(last);
            }
            let s1 = if s1 == 0 { s0 } else { s1 };
            let mut line = vec![0u8; w];
            for y in 0..ch / 2 {
                self.mmu.read_bytes(ram, reg(0x11c).wrapping_add((y.min(rows / 2 - 1) * s1) as u32), &mut line[..w]);
                for x in 0..cw / 2 {
                    let xx = x.min(w / 2 - 1);
                    src.cb[y * cw / 2 + x] = line[2 * xx];
                    src.cr[y * cw / 2 + x] = line[2 * xx + 1];
                }
            }
        } else {
            // 4:2:2 packed: two rows' chroma averaged into one
            let mut line = vec![0u8; 2 * w];
            for y in 0..ch {
                self.mmu.read_bytes(ram, reg(0x118).wrapping_add((y.min(rows - 1) * s0) as u32), &mut line);
                for x in 0..cw {
                    let xx = x.min(w - 1);
                    let (yy, u, v) = if fmt == 9 {
                        (line[2 * xx + 1], line[(xx & !1) * 2], line[(xx & !1) * 2 + 2])
                    } else {
                        (line[2 * xx], line[(xx & !1) * 2 + 1], line[(xx & !1) * 2 + 3])
                    };
                    src.y[y * cw + x] = yy;
                    if x % 2 == 0 {
                        let c = (y / 2) * cw / 2 + x / 2;
                        if y % 2 == 0 {
                            src.cb[c] = u;
                            src.cr[c] = v;
                        } else {
                            src.cb[c] = ((u16::from(src.cb[c]) + u16::from(u) + 1) / 2) as u8;
                            src.cr[c] = ((u16::from(src.cr[c]) + u16::from(v) + 1) / 2) as u8;
                        }
                    }
                }
            }
        }
        // the slice header, from the syntax registers
        let nal = reg(0x19c);
        let sps = reg(0x1a0);
        let sli0 = reg(0x1a8);
        let sli1 = reg(0x1ac);
        let sli2 = reg(0x1b0);
        let refm = reg(0x1b4);
        let nal_type = bits(nal, 2, 5);
        let idr = nal_type == 5;
        let p = bits(sli0, 0, 2) == 0;
        let mut mmco = Vec::new();
        if refm & 4 != 0 {
            let parm1 = reg(0x1b8);
            let lt = reg(0x1c8);
            for (k, (ty, parm)) in [(bits(refm, 4, 3), bits(refm, 7, 16)), (bits(refm, 23, 3), bits(parm1, 0, 16)), (bits(refm, 26, 3), bits(parm1, 16, 16))].into_iter().enumerate() {
                if ty == 0 {
                    break;
                }
                mmco.push((ty, parm, bits(lt, 4 * k as u32, 4)));
            }
        }
        let slice = Slice {
            idr,
            p,
            nal_ref_idc: bits(nal, 0, 2) as u8,
            pps_id: bits(sli0, 2, 8),
            frame_num: bits(sli0, 16, 16),
            log2_max_frame_num: bits(sps, 0, 4) + 4,
            idr_pic_id: bits(sli1, 0, 16),
            poc_type: 0,
            poc_lsb: bits(sli1, 16, 16),
            log2_max_poc_lsb: bits(sps, 5, 4) + 4,
            num_ref_idx_override: (sli0 & (1 << 11) != 0).then_some(bits(pps, 3, 2)),
            weighted_pred: pps & (1 << 23) != 0,
            qp: bits(pic, 8, 6) as i32,
            pic_init_qp: bits(pps, 7, 6) as i32,
            chroma_qp_offset: signed(bits(pps, 13, 5), 5),
            deblocking_control_present: pps & (1 << 24) != 0,
            disable_deblocking: 1,
            constrained_intra_pred: pps & (1 << 2) != 0,
            no_output_of_prior_pics: refm & 1 != 0,
            long_term_reference: refm & 2 != 0,
            mmco,
            ref_list_mod: (sli2 & 4 != 0).then(|| (bits(sli2, 0, 2), bits(sli2, 16, 16))),
            ..Default::default()
        };
        if !slice.deblocking_control_present {
            // without the PPS flag the slice cannot turn the filter off, and the decoder would
            // filter what this encoder did not: say so rather than drift
            self.log.last = "PPS without deblocking_filter_control_present: the decoder deblocks, this encoder does not".into();
        }
        let reference = if p { self.refs.iter().find(|(a, _)| *a == reg(0x130)).map(|(_, pic)| pic.clone()) } else { None };
        if p && reference.is_none() {
            self.log.intra_only_p += 1;
        }
        let enc = self.enc.take().filter(|e| e.recon.w == cw && e.recon.h == ch).unwrap_or_else(|| h264::Encoder::new(cw, ch));
        Ok((Prepared { slice, cw, ch, w, h, idr, p, pic }, enc, src, reference))
    }

    /// A job's end: the slice into guest memory, the reconstruction kept for the pictures that
    /// refer to it, the status block. Returns the interrupt status.
    fn finish(&mut self, r: &[u32], ram: &mut [u8], prep: Prepared, enc: h264::Encoder, mut out: Vec<u8>) -> u32 {
        let Prepared { slice, cw, ch, w, h, idr, p, pic } = prep;
        let reg = |off: usize| r[off / 4];
        let recon = enc.recon.clone();
        self.enc = Some(enc);
        if bits(pic, 4, 1) == 0 {
            out.drain(..4); // bs_scp 0: no start code
        }
        if slice.nal_ref_idc != 0 {
            let key = reg(0x128);
            self.refs.retain(|(a, _)| *a != key);
            self.refs.push_back((key, recon));
            while self.refs.len() > KEPT {
                self.refs.pop_front();
            }
        }
        let start = reg(0x158);
        let top = reg(0x14c);
        let room = top.wrapping_sub(start) as usize + 1;
        if out.len() > room {
            return self.refused(format!("slice of {} bytes, {} bytes of room", out.len(), room));
        }
        self.mmu.write_bytes(ram, start, &out);
        let mbs = ((cw / 16) * (ch / 16)) as u32;
        let qp = h264::Encoder::coded_qp(slice.qp) as u32;
        for x in &mut self.regs[0x84..=0xd0] {
            *x = 0;
        }
        self.regs[0x210 / 4] = out.len() as u32;
        self.regs[0x218 / 4] = (qp * mbs) & 0x3f_ffff;
        self.regs[0x234 / 4] = start.wrapping_add(out.len() as u32);
        self.regs[0x338 / 4] = mbs;
        self.regs[0x340 / 4] = mbs;
        self.log.bytes += out.len() as u64;
        self.log.last = format!("{}x{} {} qp {} -> {} bytes", w, h, if idr { "IDR" } else if p { "P" } else { "I" }, qp, out.len());
        1 // ONE_FRAME
    }

    pub fn report(&self) -> String {
        let l = &self.log;
        format!("rkvenc: {} jobs, {} bytes, {} P without reference, {} refused; last: {}", l.jobs, l.bytes, l.intra_only_p, l.refused, l.last)
    }
}

impl emu_core::snap::Snap for Rkvenc {
    /// The registers, the IOMMU, and the job in flight: its end and the registers it started
    /// with. A restored job encodes again from guest memory (the picture is still there: the
    /// guest owns it again only after the interrupt), so the guest gets the interrupt it waits for.
    /// The reference pictures aren't kept: a restored P job without its reference codes an I slice.
    fn save(&self, w: &mut emu_core::snap::W) {
        for &r in &self.regs {
            w.u32(r);
        }
        self.mmu.save(w);
        w.opt_u64(self.job.as_ref().map(|j| j.0));
        if let Some((_, regs)) = &self.job {
            for &r in regs {
                w.u32(r);
            }
        }
    }
    fn load(&mut self, r: &mut emu_core::snap::R) -> Result<(), emu_core::snap::SnapError> {
        for x in &mut self.regs {
            *x = r.u32()?;
        }
        self.encoding = None;
        self.refs.clear();
        self.mmu.load(r)?;
        self.job = match r.opt_u64()? {
            Some(end) => {
                let mut regs = vec![0; self.regs.len()];
                for x in &mut regs {
                    *x = r.u32()?;
                }
                Some((end, regs))
            }
            None => None,
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emu_core::snap::Snap;

    /// A snapshot inside a job keeps it: the restored encoder still owes the guest that job's
    /// interrupt, at the same time.
    #[test]
    fn a_snapshot_keeps_the_job_in_flight() {
        let mut a = Rkvenc::default();
        a.write(BASE + 0x2c0, 0x1234, 0); // a job register
        a.write(BASE + (ENC_STRT * 4) as u64, 1 << 8, 5_000);
        let mut w = emu_core::snap::W::default();
        a.save(&mut w);
        let mut b = Rkvenc::default();
        b.load(&mut emu_core::snap::R::new(&w.0)).unwrap();
        assert_eq!(b.next_event(), Some(5_000), "its start: the picture is read again");
        assert_eq!(b.job.as_ref().map(|j| j.0), Some(5_000 + JOB_NS));
        assert_eq!(b.job.as_ref().unwrap().1, a.job.as_ref().unwrap().1);
        // with no job, nothing is owed
        let mut w = emu_core::snap::W::default();
        Rkvenc::default().save(&mut w);
        let mut c = Rkvenc::default();
        c.load(&mut emu_core::snap::R::new(&w.0)).unwrap();
        assert_eq!(c.next_event(), None);
    }
}
