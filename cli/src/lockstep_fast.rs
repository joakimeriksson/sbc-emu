//! The lock-step fast path's node side (agent-sim-protocol `tools/cosim/FAST_PATH.md`, layout 1,
//! transport `shm`): after a JSON hello the kernel and the node trade `step` and `done` as
//! fixed-layout records through a shared-memory ring, spin-then-block on a doorbell byte over the
//! node's socket. The records stand for the same JSON messages: the kernel logs those.

use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};

use crate::lockstep::Input;
use peripherals::mcp2518fd::CanFrame;

pub(crate) const MAGIC: &[u8; 8] = b"csimring";
pub(crate) const LAYOUT: u32 = 1;
const K2N_HEAD: usize = 64;
const N2K_HEAD: usize = 128;
const SLEEPING: usize = 192;
const RINGS: usize = 256;
/// sleeping[] index: the kernel waits, the node waits
const KERNEL: usize = 0;
const NODE: usize = 1;
const DOORBELL: u8 = 0;
/// how long a reader spins on the ring before it blocks on the socket
const SPIN: std::time::Duration = std::time::Duration::from_micros(20);

pub(crate) const STEP: u16 = 1;
pub(crate) const DONE: u16 = 2;
pub(crate) const FRAME: u16 = 3;
pub(crate) const SIGNAL: u16 = 4;
pub(crate) const SERIAL: u16 = 5;
pub(crate) const STOP: u16 = 6;
pub(crate) const JSON: u16 = 7;

/// One message off the ring (or, when it was too long for it, a JSON line off the socket).
#[derive(Debug, PartialEq)]
pub(crate) enum Msg {
    Step { t: u64, inputs: Vec<(u64, Input)> },
    Stop { t: u64, reason: String },
    /// a JSON message: a kind-7 record, or a line on the socket
    Json(String),
}

/// What a `done` carries out, ready for a record.
pub(crate) enum Out<'a> {
    Can { t: u64, port: &'a str, frame: &'a CanFrame },
    Eth { t: u64, port: &'a str, data: &'a [u8] },
    /// anything else, as the JSON event it is
    Json(&'a str),
}

/// The mapped ring file and the numbering the kernel's first step fixed.
pub(crate) struct Ring {
    base: *mut u8,
    map_len: usize,
    ring_bytes: usize,
    ports: Vec<String>,
    signals_in: Vec<String>,
    buf: Vec<u8>,
}

// The mapping is only touched from the run loop's thread.
unsafe impl Send for Ring {}

#[cfg(unix)]
mod sys {
    use std::os::raw::{c_int, c_void};
    unsafe extern "C" {
        pub fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
        pub fn munmap(addr: *mut c_void, len: usize) -> c_int;
    }
    pub const PROT_RW: c_int = 3; // PROT_READ | PROT_WRITE (Linux and macOS)
    pub const MAP_SHARED: c_int = 1;
}

impl Ring {
    /// Map the kernel's ring file `path`; `ports`, `signals_in`: the confirmation's lists.
    #[cfg(unix)]
    pub(crate) fn open(path: &str, ports: Vec<String>, signals_in: Vec<String>) -> Result<Self, String> {
        use std::os::unix::io::AsRawFd;
        let f = std::fs::OpenOptions::new().read(true).write(true).open(path).map_err(|e| format!("lockstep fast path: {path}: {e}"))?;
        let len = f.metadata().map_err(|e| e.to_string())?.len() as usize;
        if len < RINGS {
            return Err(format!("lockstep fast path: {path}: {len} bytes, too short for a ring file"));
        }
        let p = unsafe { sys::mmap(std::ptr::null_mut(), len, sys::PROT_RW, sys::MAP_SHARED, f.as_raw_fd(), 0) };
        if p as isize == -1 {
            return Err(format!("lockstep fast path: {path}: mmap failed: {}", std::io::Error::last_os_error()));
        }
        let mut r = Ring { base: p as *mut u8, map_len: len, ring_bytes: 0, ports, signals_in, buf: Vec::new() };
        let head = unsafe { std::slice::from_raw_parts(r.base, 16) };
        let (layout, rb) = (u32::from_le_bytes(head[8..12].try_into().unwrap()), u32::from_le_bytes(head[12..16].try_into().unwrap()) as usize);
        if &head[..8] != MAGIC || layout != LAYOUT || RINGS + 2 * rb > len {
            return Err(format!("lockstep fast path: {path}: not a layout-{LAYOUT} ring file (magic {:?}, layout {layout}, ring {rb} bytes, file {len})", &head[..8]));
        }
        r.ring_bytes = rb;
        Ok(r)
    }

    #[cfg(not(unix))]
    pub(crate) fn open(path: &str, _: Vec<String>, _: Vec<String>) -> Result<Self, String> {
        Err(format!("lockstep fast path: {path}: shared memory needs a Unix host"))
    }

    pub(crate) fn ports(&self) -> &[String] { &self.ports }

    /// Does a message of `n` bytes fit the ring? One that does not goes over the socket as a
    /// JSON line instead (FAST_PATH.md), with the ring's head left at 0.
    pub(crate) fn fits(&self, n: usize) -> bool { n <= self.ring_bytes }

    fn u64_at(&self, off: usize) -> &AtomicU64 { unsafe { &*(self.base.add(off) as *const AtomicU64) } }
    fn u32_at(&self, off: usize) -> &AtomicU32 { unsafe { &*(self.base.add(off) as *const AtomicU32) } }

    /// Publish a message (a `done`) to the kernel, ringing it if it sleeps.
    pub(crate) fn send(&mut self, msg: &[u8], sock: &mut dyn Write) -> Result<(), String> {
        if msg.len() > self.ring_bytes {
            return Err(format!("lockstep fast path: a {}-byte done does not fit the {}-byte ring", msg.len(), self.ring_bytes));
        }
        unsafe { std::ptr::copy_nonoverlapping(msg.as_ptr(), self.base.add(RINGS + self.ring_bytes), msg.len()) };
        self.u64_at(N2K_HEAD).store(msg.len() as u64, SeqCst);
        if self.u32_at(SLEEPING + 4 * KERNEL).swap(0, SeqCst) == 1 {
            sock.write_all(&[DOORBELL]).and_then(|_| sock.flush()).map_err(|e| format!("lockstep: the kernel went away ({e})"))?;
        }
        Ok(())
    }

    /// The kernel's next message: spin on the ring a little, then sleep on the socket.
    pub(crate) fn recv(&mut self, sock: &mut dyn BufRead) -> Result<Msg, String> {
        let head = self.u64_at(K2N_HEAD);
        let spin_until = std::time::Instant::now() + SPIN;
        let mut spins = 0u32;
        loop {
            let n = head.load(SeqCst) as usize;
            if n != 0 {
                return self.take(n);
            }
            spins += 1;
            if spins < 64 || std::time::Instant::now() < spin_until {
                std::hint::spin_loop();
                continue;
            }
            let sleeping = self.u32_at(SLEEPING + 4 * NODE);
            sleeping.store(1, SeqCst);
            let n = head.load(SeqCst) as usize;
            if n != 0 {
                sleeping.store(0, SeqCst);
                return self.take(n);
            }
            let mut b = [0u8; 1];
            sock.read_exact(&mut b).map_err(|e| format!("lockstep: the kernel closed the connection ({e})"))?;
            if b[0] == b'{' {
                // a message too long for the ring, as a JSON line
                sleeping.store(0, SeqCst);
                let mut line = String::from("{");
                sock.read_line(&mut line).map_err(|e| format!("lockstep: {e}"))?;
                return Ok(Msg::Json(line.trim_end().to_owned()));
            }
            // a doorbell (maybe a stale one): look again
        }
    }

    fn take(&mut self, n: usize) -> Result<Msg, String> {
        if n > self.ring_bytes {
            return Err(format!("lockstep fast path: the kernel published {n} bytes into a {}-byte ring", self.ring_bytes));
        }
        self.buf.clear();
        self.buf.extend_from_slice(unsafe { std::slice::from_raw_parts(self.base.add(RINGS), n) });
        self.u64_at(K2N_HEAD).store(0, SeqCst);
        let buf = std::mem::take(&mut self.buf);
        let m = decode(&buf, &self.ports, &self.signals_in);
        self.buf = buf;
        m
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe { sys::munmap(self.base as *mut _, self.map_len); }
    }
}

fn pad8(n: usize) -> usize { (n + 7) & !7 }

struct Rd<'a> { b: &'a [u8], at: usize }
impl Rd<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let s = self.b.get(self.at..self.at + n).ok_or("lockstep fast path: a record runs past its message")?;
        self.at += n;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16, String> { Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap())) }
    fn u32(&mut self) -> Result<u32, String> { Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap())) }
    fn u64(&mut self) -> Result<u64, String> { Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap())) }
}

/// A record's header: (unpadded length, kind, n).
fn header(r: &mut Rd) -> Result<(usize, u16, u16), String> {
    let start = r.at;
    let (len, kind, n) = (r.u32()? as usize, r.u16()?, r.u16()?);
    if len < 8 || start + len > r.b.len() {
        return Err(format!("lockstep fast path: a record of {len} bytes at {start} in a {}-byte message", r.b.len()));
    }
    Ok((len, kind, n))
}

fn name(list: &[String], i: u16, what: &str) -> Result<String, String> {
    list.get(i as usize).cloned().ok_or_else(|| format!("lockstep fast path: {what} {i} is not one the kernel numbered"))
}

/// One message from the kernel.
pub(crate) fn decode(b: &[u8], ports: &[String], signals_in: &[String]) -> Result<Msg, String> {
    let mut r = Rd { b, at: 0 };
    let (len, kind, n) = header(&mut r)?;
    match kind {
        STEP => {
            let t = r.u64()?;
            r.at = pad8(len);
            let mut inputs = Vec::with_capacity(n as usize);
            for _ in 0..n {
                let start = r.at;
                let (len, kind, _) = header(&mut r)?;
                let input = match kind {
                    FRAME => {
                        let (t, port, flags, k, id, dlen) = (r.u64()?, r.u16()?, r.take(1)?[0], r.take(1)?[0], r.u32()?, r.u32()? as usize);
                        let data = r.take(dlen)?.to_vec();
                        let port = name(ports, port, "port")?;
                        match k {
                            0 => (t, Input::Frame { port, frame: CanFrame { id, extended: flags & 1 != 0, rtr: flags & 2 != 0, fd: flags & 4 != 0, brs: flags & 8 != 0, data } }),
                            1 if data.len() >= 14 => (t, Input::Eth { port, data }),
                            _ => return Err(format!("lockstep fast path: a frame of kind {k} with {} bytes", data.len())),
                        }
                    }
                    SIGNAL => {
                        let (t, nm, _pad, count) = (r.u64()?, r.u16()?, r.u16()?, r.u32()? as usize);
                        let mut value = Vec::with_capacity(count);
                        for _ in 0..count {
                            value.push(f64::from_bits(r.u64()?));
                        }
                        (t, Input::Signal { name: name(signals_in, nm, "signal")?, value })
                    }
                    SERIAL => {
                        let (t, t_end, port, _pad, dlen) = (r.u64()?, r.u64()?, r.u16()?, r.u16()?, r.u32()? as usize);
                        // u64::MAX: the wire is not paced (no t_end)
                        let t_end = (t_end != u64::MAX).then_some(t_end);
                        (t, Input::Serial { port: name(ports, port, "port")?, data: r.take(dlen)?.to_vec(), t_end })
                    }
                    JSON => {
                        let text = std::str::from_utf8(&b[start + 8..start + len]).map_err(|e| format!("lockstep fast path: {e}"))?;
                        let j = crate::json::Json::parse(text).map_err(|e| format!("lockstep fast path: {e}"))?;
                        crate::lockstep::parse_input(&j).ok_or_else(|| format!("lockstep: cannot read input {text}"))?
                    }
                    k => return Err(format!("lockstep fast path: a step input of record kind {k}")),
                };
                inputs.push(input);
                r.at = start + pad8(len);
            }
            Ok(Msg::Step { t, inputs })
        }
        STOP => {
            let t = r.u64()?;
            let text = std::str::from_utf8(&b[16..len]).map_err(|e| format!("lockstep fast path: {e}"))?;
            let reason = crate::json::Json::parse(text).ok().and_then(|j| j.str().map(str::to_owned)).unwrap_or_else(|| text.to_owned());
            Ok(Msg::Stop { t, reason })
        }
        JSON => Ok(Msg::Json(std::str::from_utf8(&b[8..len]).map_err(|e| format!("lockstep fast path: {e}"))?.to_owned())),
        k => Err(format!("lockstep fast path: a message of record kind {k} from the kernel")),
    }
}

fn record(out: &mut Vec<u8>, kind: u16, n: u16, body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0; 8]);
    body(out);
    let len = out.len() - start;
    out[start..start + 4].copy_from_slice(&(len as u32).to_le_bytes());
    out[start + 4..start + 6].copy_from_slice(&kind.to_le_bytes());
    out[start + 6..start + 8].copy_from_slice(&n.to_le_bytes());
    out.resize(start + pad8(len), 0);
}

/// A `done` as a record. `ports`: the confirmation's port numbering.
pub(crate) fn encode_done(out: &mut Vec<u8>, t: u64, wake: Option<u64>, outs: &[Out], ports: &[String]) {
    out.clear();
    record(out, DONE, outs.len() as u16, |o| {
        o.extend_from_slice(&t.to_le_bytes());
        o.extend_from_slice(&wake.unwrap_or(u64::MAX).to_le_bytes());
    });
    let num = |p: &str| ports.iter().position(|q| q == p);
    for x in outs {
        match *x {
            Out::Can { t, port, frame } if num(port).is_some() => record(out, FRAME, 0, |o| {
                let flags = frame.extended as u8 | (frame.rtr as u8) << 1 | (frame.fd as u8) << 2 | (frame.brs as u8) << 3;
                o.extend_from_slice(&t.to_le_bytes());
                o.extend_from_slice(&(num(port).unwrap() as u16).to_le_bytes());
                o.extend_from_slice(&[flags, 0]);
                o.extend_from_slice(&frame.id.to_le_bytes());
                o.extend_from_slice(&(frame.data.len() as u32).to_le_bytes());
                o.extend_from_slice(&frame.data);
            }),
            Out::Eth { t, port, data } if num(port).is_some() => record(out, FRAME, 0, |o| {
                o.extend_from_slice(&t.to_le_bytes());
                o.extend_from_slice(&(num(port).unwrap() as u16).to_le_bytes());
                o.extend_from_slice(&[0, 1]);
                o.extend_from_slice(&0u32.to_le_bytes());
                o.extend_from_slice(&(data.len() as u32).to_le_bytes());
                o.extend_from_slice(data);
            }),
            // a frame on a port the kernel did not number goes as its JSON (the kernel counts it
            // as undeclared, as it would the JSON)
            Out::Can { t, port, frame } => { let s = crate::lockstep::frame_event(port, t, frame); record(out, JSON, 0, |o| o.extend_from_slice(s.as_bytes())) }
            Out::Eth { t, port, data } => { let s = crate::lockstep::eth_event(port, t, data); record(out, JSON, 0, |o| o.extend_from_slice(s.as_bytes())) }
            Out::Json(s) => record(out, JSON, 0, |o| o.extend_from_slice(s.as_bytes())),
        }
    }
}
