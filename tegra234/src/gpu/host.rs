//! GA10B runlist, RAMFC, USERD and GPFIFO submission.
use super::{compute, copy, mmu, threed, twod};
use crate::host1x::Host1x;
use std::collections::HashMap;

const INLINE_CLASS: u32 = 0xa140;

// Runlist and USERMODE register offsets within GA10B BAR0.
pub(super) const RUNLIST: u64 = 0x800000;
pub(super) const GR_RUNLIST: u64 = 0x804000;
pub(super) const SUBMIT: u64 = RUNLIST + 0x88;
pub(super) const GR_SUBMIT: u64 = GR_RUNLIST + 0x88;
pub(super) const DOORBELL: u64 = 0xbb0090;
pub(super) const LEGACY_DEMO_DOORBELL: u64 = 0x030090;
const GP_GET: u64 = 0x88;
const GP_PUT: u64 = 0x8c;
const USERD_GET: u64 = 0x44;
const USERD_REF: u64 = 0x48;
const USERD_TOP_LEVEL_GET: u64 = 0x58;
const USERD_GET_HI: u64 = 0x60;
const MAX_ENTRIES: u32 = 128;
/// The GPFIFO entry's 21-bit length field.
const MAX_WORDS: u32 = (1 << 21) - 1;
const PBDMA: u32 = 0x040000;
const PBDMA_STRIDE: u64 = 0x800;
const PBDMA_COUNT: u64 = 6;
pub(super) const CHANNEL_RAM: u32 = 0x900000;
/// CHRAM: a word per channel id, from `CHANNEL_RAM` for runlist 0 and 0x10000 on for runlist 1.
const CHRAM_CHANNELS: u64 = 512;
/// NV_CHRAM_CHANNEL_UPDATE_CLEAR_CHANNEL: nvgpu unbinds a channel it frees so (ga10b's
/// channel unbind), before the runlist update that takes it out.
const CLEAR_CHANNEL: u32 = 0xffff_ffff;
const VALID: u32 = 1 << 31;

pub(super) fn read_config(offset: u64) -> Option<u32> {
    if (u64::from(PBDMA)..u64::from(PBDMA) + PBDMA_COUNT * PBDMA_STRIDE).contains(&offset)
        && matches!((offset - u64::from(PBDMA)) % PBDMA_STRIDE, 0x108 | 0x148)
    {
        // Write-one-to-clear status. The modeled PBDMAs have no pending faults.
        return Some(0);
    }
    if (GR_RUNLIST..GR_RUNLIST + 0x1000).contains(&offset) {
        return Some(match offset - GR_RUNLIST {
            0x04 => CHANNEL_RAM + 0x10000,
            0x08 => 1 << 16, // runlist ID 1
            0x10 => VALID | PBDMA,
            0x14 | 0x204 | 0x220 | 0x228 => 0,
            _ => return None,
        });
    }
    Some(match offset.checked_sub(RUNLIST)? {
        0x04 => CHANNEL_RAM,
        0x08 => 0, // runlist ID 0
        0x10 => VALID | PBDMA,
        0x14 | 0x220 => 0, // no second PBDMA
        0x204 => 1 << 16,  // copy engine interrupt ID 1
        0x228 => 1 << 24,  // copy engine ID 1
        _ => return None,
    })
}

#[derive(Default)]
pub(super) struct Host {
    channels: [HashMap<u32, Channel>; 2],
    /// Channels a runlist update took out, with their state (subchannel classes, engine state,
    /// where they stopped): a channel's context lives in its instance block, not in the runlist,
    /// so the same channel coming back goes on as it was. Oldest first, at most `PARKED`.
    parked: Vec<(usize, u32, Channel)>,
    /// Channel ids (by runlist) whose CHRAM entry was last written CLEAR_CHANNEL: unbound.
    cleared: [std::collections::HashSet<u32>; 2],
    pub submissions: u64,
    pub nonstall_pending: bool,
    /// The instance block of the channel the graphics engine last ran: FECS's current context.
    pub gr_instance: Option<u64>,
}

#[derive(Default)]
struct Channel {
    instance: u64,
    userd: u64,
    classes: [u32; 8],
    copy: copy::Copy,
    compute: compute::Compute,
    threed: threed::ThreeD,
    twod: twod::TwoD,
    /// Inline-to-memory (A140), for uploads outside the 3D and compute classes.
    inline: maxwell::inline::Inline,
    semaphore: [u32; 4],
    legacy_semaphore: [u32; 3],
    packet: Option<Packet>,
    /// Where an entry stopped (a semaphore acquire not yet satisfied, a fault): its push buffer and
    /// the word to go on from, so that the methods before it do not run again.
    resume: Option<(u64, u32)>,
    /// GP_GET after the last entry this channel ran: a parked channel whose USERD no longer
    /// reads so is a new channel at the same addresses (another process), not this one back.
    last_get: Option<u32>,
    /// Parked after nvgpu unbound it (CLEAR_CHANNEL), with no GPU reset since: the channel was
    /// freed, and one at the same id, instance block and USERD is another (a new process).
    /// Runtime suspend unbinds the channels too, but a reset follows, which keeps them.
    unbound: bool,
    /// Parked by a GPU reset (runtime suspend), which keeps a channel that has not finished an
    /// entry yet; a runlist update without one keeps only a channel whose GP_GET is where it was.
    through_reset: bool,
}

/// The rest of a method packet: its data words still to come.
#[derive(Clone, Copy)]
struct Packet {
    mode: u32,
    sub: usize,
    method: u32,
    remaining: u32,
}

/// The most channels kept out of the runlists (`Host::parked`).
const PARKED: usize = 64;

impl Host {
    /// Keeps the channels a runlist no longer has, in case they come back, without their
    /// engines' workers and caches (each compute engine's can hold up to `MAX_LOCAL` of local
    /// memory). One nvgpu unbound is marked so (`Channel::unbound`).
    fn park(&mut self, runlist: usize, gone: HashMap<u32, Channel>) {
        for (id, mut channel) in gone {
            channel.unbound = self.cleared[runlist].remove(&id);
            channel.through_reset = false;
            channel.release();
            self.parked.retain(|(r, i, c)| !(*r == runlist && *i == id && c.instance == channel.instance));
            self.parked.push((runlist, id, channel));
        }
        let extra = self.parked.len().saturating_sub(PARKED);
        self.parked.drain(..extra);
    }

    /// A write to a channel's CHRAM word (`offset` from BAR0): CLEAR_CHANNEL marks the channel
    /// unbound, anything else (enable, disable, fault resets) bound.
    pub fn chram_write(&mut self, offset: u64, value: u32) {
        for runlist in 0..2 {
            let start = u64::from(CHANNEL_RAM) + 0x10000 * runlist as u64;
            if (start..start + 4 * CHRAM_CHANNELS).contains(&offset) {
                let id = ((offset - start) / 4) as u32;
                if value == CLEAR_CHANNEL {
                    self.cleared[runlist].insert(id);
                } else {
                    self.cleared[runlist].remove(&id);
                }
            }
        }
    }

    /// The engines' reset (power gating): the registers and runlists go, the channels' contexts
    /// stay in memory (instance blocks, context buffers) for when the runlists come back. Linux
    /// runtime-suspends an idle GPU after about 5 s while a CUDA context stays open; before
    /// this, the channels came back without their subchannel classes and the next kernel hung.
    pub fn reset(&mut self) {
        let mut parked = std::mem::take(&mut self.parked);
        let channels = std::mem::take(&mut self.channels);
        *self = Host::default();
        // (the channels runtime suspend unbound and took out of the runlists come back)
        for (_, _, channel) in &mut parked {
            channel.unbound = false;
            channel.through_reset = true;
        }
        for (runlist, gone) in channels.into_iter().enumerate() {
            for (id, mut channel) in gone {
                // what was being decoded is not resumed: the driver submits again from GP_GET
                channel.packet = None;
                channel.resume = None;
                channel.release();
                channel.through_reset = true;
                parked.retain(|(r, i, c)| !(*r == runlist && *i == id && c.instance == channel.instance));
                parked.push((runlist, id, channel));
            }
        }
        let extra = parked.len().saturating_sub(PARKED);
        parked.drain(..extra);
        self.parked = parked;
    }

    /// A channel that was in a runlist before, with its state, if it is the same one: the same
    /// id, instance block and USERD, not unbound since (`Channel::unbound`), and its USERD's
    /// GP_GET where it left it (one that never finished an entry only through a reset).
    fn unpark(&mut self, runlist: usize, id: u32, instance: u64, userd: u64, ram: &[u8]) -> Option<Channel> {
        let at = self.parked.iter().position(|(r, i, c)| *r == runlist && *i == id && c.instance == instance && c.userd == userd)?;
        let channel = self.parked.remove(at).2;
        let get = mmu::word(ram, userd.checked_add(GP_GET)?);
        let same = match channel.last_get {
            Some(last) => get == Some(last),
            None => channel.through_reset,
        };
        (!channel.unbound && same).then_some(channel)
    }

    pub fn submit(&mut self, runlist: usize, lo: u32, hi: u32, count: u32, ram: &[u8]) {
        if count == 0 {
            let gone = std::mem::take(&mut self.channels[runlist]);
            self.park(runlist, gone);
            return;
        }
        if count > MAX_ENTRIES {
            return;
        }
        let base = u64::from(lo & !0x3ff) | u64::from(hi & 0xff) << 32;
        let bytes = count as usize * 16;
        let Some(offset) = mmu::physical(ram, base, bytes) else {
            return;
        };
        let mut previous = std::mem::take(&mut self.channels[runlist]);
        let mut channels = HashMap::new();
        for entry in ram[offset..offset + bytes].chunks_exact(16) {
            let word = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap());
            let (userd_lo, userd_hi, inst_lo, inst_hi) = (word(0), word(4), word(8), word(12));
            if userd_lo & 1 != 0 {
                continue; // A TSG header precedes its channel entries.
            }
            let id = inst_lo & 0xfff;
            let userd = u64::from(userd_lo & !0xff) | u64::from(userd_hi) << 32;
            let instance = u64::from(inst_lo & !0xfff) | u64::from(inst_hi) << 32;
            let channel = match previous.remove(&id) {
                Some(c) if c.instance == instance && c.userd == userd => Some(c),
                Some(other) => {
                    self.park(runlist, HashMap::from([(id, other)]));
                    None
                }
                None => None,
            };
            let channel = channel.or_else(|| self.unpark(runlist, id, instance, userd, ram)).unwrap_or(Channel {
                instance,
                userd,
                ..Channel::default()
            });
            channels.insert(id, channel);
        }
        self.channels[runlist] = channels;
        self.park(runlist, previous);
    }

    /// Rings again the channels stopped at a semaphore acquire, while any of them gets further:
    /// what one channel released may be what another waits for (`cuStreamWaitEvent`).
    pub fn retry_blocked(&mut self, ram: &mut [u8], host1x: &mut Host1x, trace: bool, now: u64) {
        for _ in 0..16 {
            let blocked: Vec<(u32, Option<(u64, u32)>)> = self
                .channels
                .iter()
                .enumerate()
                .flat_map(|(runlist, channels)| {
                    channels.iter().filter(|(_, c)| c.resume.is_some()).map(move |(&id, c)| ((runlist as u32) << 16 | id, c.resume))
                })
                .collect();
            let mut progress = false;
            for (token, before) in blocked {
                // (a failed ring has nothing to report here: the doorbell path traces it)
                let _ = self.ring(token, ram, host1x, trace, now);
                let runlist = (token >> 16) as usize;
                let after = self.channels.get(runlist).and_then(|c| c.get(&(token & 0xfff))).and_then(|c| c.resume);
                progress |= after != before;
            }
            if !progress {
                return;
            }
        }
    }

    pub fn ring(
        &mut self,
        token: u32,
        ram: &mut [u8],
        host1x: &mut Host1x,
        trace: bool,
        now: u64,
    ) -> Option<()> {
        let runlist = (token >> 16 & 0x7f) as usize;
        let channel = self.channels.get_mut(runlist)?.get_mut(&(token & 0xfff))?;
        if runlist == 1 {
            self.gr_instance = Some(channel.instance);
        }
        channel.compute.timestamp = now;
        channel.copy.timestamp = now;
        channel.threed.timestamp = now;
        let lo = mmu::word(ram, channel.instance + 0x48)?;
        let hi = mmu::word(ram, channel.instance + 0x4c)?;
        let base = u64::from(lo & !7) | u64::from(hi & 0xff) << 32;
        let entries = 1u32.checked_shl(hi >> 16 & 0x1f)?;
        let get_addr = channel.userd.checked_add(GP_GET)?;
        let mut get = mmu::word(ram, get_addr)?;
        let put = mmu::word(ram, channel.userd.checked_add(GP_PUT)?)?;
        if trace {
            eprintln!(
                "[gpu] GPFIFO {token:#x}: base={base:#x} get={get} put={put} entries={entries}"
            );
        }
        if get >= entries || put >= entries {
            return None;
        }
        let get_offset = mmu::physical(ram, get_addr, 4)?;
        let mut memory = mmu::View::from_instance(ram, channel.instance)?;
        channel.threed.begin();
        channel.compute.begin();
        for _ in 0..entries {
            if get == put {
                return Some(());
            }
            let entry = base + u64::from(get) * 8;
            let lo = memory.load(entry)?;
            let hi = memory.load(entry + 4)?;
            let address = u64::from(lo & !3) | u64::from(hi & 0xff) << 32;
            let words = hi >> 10 & 0x1f_ffff;
            if trace {
                eprintln!("[gpu] GPFIFO {token:#x}[{get}]: address={address:#x} words={words}");
            }
            if words > MAX_WORDS {
                return None;
            }
            let start = match channel.resume.take() {
                Some((at, word)) if at == address && word < words => word,
                // the stopped entry is gone (the GPFIFO was rewound): so is its packet
                Some(_) => {
                    channel.packet = None;
                    0
                }
                None => 0,
            };
            channel.execute(
                &mut memory,
                address,
                start,
                words,
                &mut self.nonstall_pending,
                host1x,
                trace,
            )?;
            channel.threed.flush(&mut memory)?;
            get = (get + 1) & (entries - 1);
            memory.ram[get_offset..get_offset + 4].copy_from_slice(&get.to_le_bytes());
            channel.last_get = Some(get);
            // The push-buffer GET pointers: drivers poll them to reuse push-buffer space.
            let end = address + u64::from(words) * 4;
            for (low, high) in [
                (USERD_GET, USERD_GET_HI),
                (USERD_TOP_LEVEL_GET, USERD_TOP_LEVEL_GET + 4),
            ] {
                for (word, value) in [(low, end as u32), (high, (end >> 32) as u32)] {
                    let at = mmu::physical(memory.ram, channel.userd + word, 4)?;
                    memory.ram[at..at + 4].copy_from_slice(&value.to_le_bytes());
                }
            }
            self.submissions += 1;
        }
        (get == put).then_some(())
    }
}

impl Channel {
    /// Out of the runlists: what the engines keep only to be faster goes.
    fn release(&mut self) {
        self.compute.release();
        self.threed.release();
    }

    fn execute(
        &mut self,
        memory: &mut mmu::View,
        base: u64,
        start: u32,
        words: u32,
        nonstall: &mut bool,
        host1x: &mut Host1x,
        trace: bool,
    ) -> Option<()> {
        let mut index = start;
        while index < words {
            let word = memory.load(base + u64::from(index) * 4)?;
            index += 1;
            // A packet's data words can continue in the next GPFIFO entry.
            if let Some(mut packet) = self.packet.take() {
                let method = packet.method;
                if self
                    .method(memory, packet.sub, method, word, nonstall, host1x, trace)
                    .is_none()
                {
                    // the next ring goes on with this word, in this packet
                    self.packet = Some(packet);
                    self.resume = Some((base, index - 1));
                    if trace {
                        eprintln!(
                            "[gpu] subchannel {} method {method:#x} value {word:#x} at word {} stopped",
                            packet.sub,
                            index - 1
                        );
                    }
                    return None;
                }
                match packet.mode {
                    1 => packet.method += 4,
                    5 => {
                        packet.method += 4;
                        packet.mode = 3;
                    }
                    _ => {}
                }
                packet.remaining -= 1;
                if packet.remaining > 0 {
                    self.packet = Some(packet);
                } else {
                    self.end_packet(memory, packet.sub, trace)?;
                }
                continue;
            }
            let header = word;
            let mode = header >> 29;
            // DMA_NOP is a zero word. SET_SUB_DEV_MASK can select this device.
            if header == 0 || (mode == 0 && header >> 16 == 1 && header & 0x10 != 0) {
                continue;
            }
            let count = header >> 16 & 0x1fff;
            let sub = (header >> 13 & 7) as usize;
            let method = (header & 0x1fff) * 4;
            if mode == 4 {
                if self.method(memory, sub, method, count, nonstall, host1x, trace).is_none() {
                    self.resume = Some((base, index - 1));
                    return None;
                }
                self.end_packet(memory, sub, trace)?;
                continue;
            }
            if !matches!(mode, 1 | 3 | 5) {
                if trace {
                    eprintln!(
                        "[gpu] bad push-buffer header {header:#x} at word {}",
                        index - 1
                    );
                }
                return None;
            }
            if count > 0 {
                self.packet = Some(Packet {
                    mode,
                    sub,
                    method,
                    remaining: count,
                });
            }
        }
        Some(())
    }

    /// SEM_EXECUTE: acquires, releases and reductions on 32 or 64-bit payloads.
    fn semaphore_execute(
        &mut self,
        data: u32,
        memory: &mut mmu::View,
        host1x: &mut Host1x,
    ) -> Option<()> {
        self.threed.flush(memory)?;
        // Operation, acquire TSG switch, release WFI, payload size, timestamp, reduction.
        if data & !0xfb10_1007 != 0 {
            return None;
        }
        let [lo, hi, payload_lo, payload_hi] = self.semaphore;
        let address = u64::from(lo & !3) | u64::from(hi & 0xff) << 32;
        let wide = data & (1 << 24) != 0;
        let payload = if wide {
            u64::from(payload_lo) | u64::from(payload_hi) << 32
        } else {
            u64::from(payload_lo)
        };
        let load = |memory: &mmu::View| -> Option<u64> {
            let low = u64::from(memory.load(address)?);
            Some(if wide {
                low | u64::from(memory.load(address + 4)?) << 32
            } else {
                low
            })
        };
        let store = |memory: &mut mmu::View, value: u64| -> Option<()> {
            memory.store(address, value as u32)?;
            if wide {
                memory.store(address + 4, (value >> 32) as u32)?;
            }
            Some(())
        };
        let operation = data & 7;
        match operation {
            0 | 2..=5 => {
                let value = load(memory)?;
                let circular = if wide {
                    value.wrapping_sub(payload) as i64 >= 0
                } else {
                    (value as u32).wrapping_sub(payload as u32) as i32 >= 0
                };
                let acquired = match operation {
                    0 => value == payload,
                    2 => value >= payload,
                    3 => circular,
                    4 => value & payload != 0,
                    _ => value & payload == 0,
                };
                acquired.then_some(())
            }
            1 | 6 => {
                // nvgpu retires jobs with a release into the host1x syncpoint aperture.
                let physical = memory.translate(address, true)?;
                if operation == 1 && host1x.gpu_increment(physical) {
                    return Some(());
                }
                let value = if operation == 1 {
                    payload
                } else {
                    let old = load(memory)?;
                    let signed = data >> 31 == 0;
                    // a 32-bit semaphore's signed values are 32-bit ones
                    let int = |v: u64| if wide { v as i64 } else { v as u32 as i32 as i64 };
                    let narrow = |v: i64| if wide { v as u64 } else { u64::from(v as u32) };
                    match data >> 27 & 0xf {
                        0 if signed => narrow(int(old).min(int(payload))),
                        0 => old.min(payload),
                        1 if signed => narrow(int(old).max(int(payload))),
                        1 => old.max(payload),
                        2 => old ^ payload,
                        3 => old & payload,
                        4 => old | payload,
                        5 => old.wrapping_add(payload),
                        6 => {
                            if old >= payload {
                                0
                            } else {
                                old + 1
                            }
                        }
                        7 => {
                            if old == 0 || old > payload {
                                payload
                            } else {
                                old - 1
                            }
                        }
                        _ => return None,
                    }
                };
                store(memory, value)?;
                if data & (1 << 25) != 0 {
                    memory.store(address + 8, self.compute.timestamp as u32)?;
                    memory.store(address + 12, (self.compute.timestamp >> 32) as u32)?;
                }
                Some(())
            }
            _ => None,
        }
    }

    /// A packet's last data word: a macro call it made runs now.
    fn end_packet(&mut self, memory: &mut mmu::View, sub: usize, trace: bool) -> Option<()> {
        if self.classes[sub] != threed::CLASS {
            return Some(());
        }
        let result = self.threed.end_packet(memory);
        if trace && result.is_none() {
            let fault = self.threed.macro_fault.take();
            eprintln!("[gpu] 3D macro failed (method, value) = {fault:x?}");
        }
        result
    }

    fn method(
        &mut self,
        memory: &mut mmu::View,
        sub: usize,
        method: u32,
        data: u32,
        nonstall: &mut bool,
        host1x: &mut Host1x,
        trace: bool,
    ) -> Option<()> {
        match method {
            0 => {
                if trace {
                    eprintln!("[gpu] subchannel {sub} = class {data:#x}");
                }
                self.classes[sub] = data & 0xffff;
            }
            0x08 | 0x24 => {} // Host NOP and framebuffer flush.
            0x10..=0x18 => self.legacy_semaphore[((method - 0x10) / 4) as usize] = data,
            0x1c if data & !0x0110_101f == 0 => {
                self.threed.flush(memory)?;
                let [hi, lo, payload] = self.legacy_semaphore;
                let address = (u64::from(hi & 0xff) << 32) | u64::from(lo & !3);
                match data & 0x1f {
                    1 => (memory.load(address)? == payload).then_some(())?,
                    2 => memory.release(
                        address,
                        payload,
                        (data & (1 << 24) == 0).then_some(self.compute.timestamp),
                    )?,
                    4 => (memory.load(address)?.wrapping_sub(payload) as i32 >= 0).then_some(())?,
                    8 => (memory.load(address)? & payload != 0).then_some(())?,
                    _ => return None,
                }
            }
            0x20 => *nonstall = true,
            // SET_REFERENCE: the value software reads back from USERD's REF word.
            0x50 => {
                if trace {
                    eprintln!("[gpu] SET_REFERENCE {data:#x} (USERD {:#x})", self.userd);
                }
                let at = mmu::physical(memory.ram, self.userd.checked_add(USERD_REF)?, 4)?;
                memory.ram[at..at + 4].copy_from_slice(&data.to_le_bytes());
            }
            // MEM_OP_D barriers and L2/TLB operations complete immediately.
            // GPU memory accesses use the current page tables and guest RAM.
            0x28..=0x30 => {} // MEM_OP_A..C: operands of the MEM_OP_D below.
            0x34 if matches!(data >> 27, 0x05 | 0x09 | 0x0e | 0x10 | 0x15) => {}
            0x5c..=0x68 => self.semaphore[((method - 0x5c) / 4) as usize] = data,
            0x6c => self.semaphore_execute(data, memory, host1x)?,
            _ => {
                // The graphics copy engine answers on subchannel 4 without a SET_OBJECT.
                let class = match self.classes[sub] {
                    0 if sub == 4 => copy::CLASS,
                    class => class,
                };
                // Another engine sees what the 3D engine drew, and the 3D engine what it wrote.
                if class != threed::CLASS {
                    self.threed.flush(memory)?;
                    self.threed.written();
                }
                let result = match class {
                    copy::CLASS => self.copy.method(method, data, memory).inspect(|_| {
                        // LAUNCH_DMA's INTERRUPT_TYPE: the copy is done at once, so either kind
                        // (blocking or not) arrives as the engine's non-stall interrupt
                        if method == 0x300 && data >> 5 & 3 != 0 {
                            *nonstall = true;
                        }
                    }),
                    compute::CLASS => self.compute.method(method, data, memory),
                    threed::CLASS => self.threed.method(method, data, memory),
                    twod::CLASS => self.twod.method(method, data, memory),
                    INLINE_CLASS => match method {
                        0x100 | 0x110 => Some(()),
                        _ if maxwell::inline::Inline::owns(method) => {
                            self.inline
                                .upload(method, data, |address, bytes| memory.write(address, bytes))
                        }
                        _ => None,
                    },
                    _ => None,
                };
                if trace && result.is_none() {
                    eprintln!("[gpu] class {class:#x}, method {method:#x}, value {data:#x} failed");
                }
                return result;
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::Gpu;
    use crate::host1x::Host1x;

    const BASE: u64 = crate::RAM_BASE;
    const INST: u64 = BASE + 0x10_0000;
    const USERD: u64 = BASE + 0x20_0000;

    /// RAM up to past the USERDs.
    fn ram() -> Vec<u8> {
        vec![0u8; 0x20_1000]
    }

    /// A runlist of channels (id, instance block, USERD) at RAM's start.
    fn runlist(ram: &mut [u8], channels: &[(u32, u64, u64)]) {
        for (k, &(id, instance, userd)) in channels.iter().enumerate() {
            let words = [userd as u32, (userd >> 32) as u32, instance as u32 | id, (instance >> 32) as u32];
            for (n, w) in words.iter().enumerate() {
                ram[16 * k + 4 * n..16 * k + 4 * n + 4].copy_from_slice(&w.to_le_bytes());
            }
        }
    }

    /// The USERD's GP_GET, as the channel's entries left it (or a new channel's 0).
    fn set_get(ram: &mut [u8], userd: u64, get: u32) {
        let at = (userd - BASE + GP_GET) as usize;
        ram[at..at + 4].copy_from_slice(&get.to_le_bytes());
    }

    /// The graphics runlist, submitted through BAR0 as nvgpu does.
    fn submit(gpu: &mut Gpu, ram: &mut [u8], count: u32) {
        let h1x = &mut Host1x::default();
        gpu.write(GR_RUNLIST + 0x80, BASE as u32, ram, h1x, 0);
        gpu.write(GR_RUNLIST + 0x84, (BASE >> 32) as u32, ram, h1x, 0);
        gpu.write(GR_SUBMIT, count, ram, h1x, 0);
    }

    /// nvgpu's unbind of a graphics channel: CLEAR_CHANNEL in its CHRAM word.
    fn unbind(gpu: &mut Gpu, ram: &mut [u8], id: u32) {
        gpu.write(u64::from(CHANNEL_RAM) + 0x10000 + 4 * u64::from(id), CLEAR_CHANNEL, ram, &mut Host1x::default(), 0);
    }

    /// A channel that ran entries up to GP_GET 3 (its USERD says so too) and bound C7C0.
    fn ran(gpu: &mut Gpu, ram: &mut [u8], id: u32) {
        let c = gpu.host.channels[1].get_mut(&id).unwrap();
        c.classes[1] = 0xc7c0;
        c.last_get = Some(3);
        set_get(ram, c.userd, 3);
    }

    /// CUDA 12.6 empties the graphics runlist and submits it again (after cudaFuncSetAttribute
    /// for more shared memory, cuda-samples' bf16TensorCoreGemm): the channels coming back keep
    /// their subchannel classes. They were lost before, and the next compute method failed on
    /// class 0, stopping the channel for good.
    #[test]
    fn channels_keep_their_state_through_an_empty_runlist() {
        let mut ram = ram();
        runlist(&mut ram, &[(0x1ff, INST, USERD), (0x1fe, INST + 0x1000, USERD + 0x200)]);
        let mut gpu = Gpu::default();
        submit(&mut gpu, &mut ram, 2);
        ran(&mut gpu, &mut ram, 0x1ff);
        submit(&mut gpu, &mut ram, 0);
        assert!(gpu.host.channels[1].is_empty());
        submit(&mut gpu, &mut ram, 2);
        assert_eq!(gpu.host.channels[1][&0x1ff].classes[1], 0xc7c0);
        // a new channel at the same addresses, after the old one ran (its USERD's GP_GET is back
        // at 0), starts afresh: another process's channel (cuda-samples' simpleCUBLAS failed after
        // 50 other programs inherited a stale one)
        submit(&mut gpu, &mut ram, 0);
        set_get(&mut ram, USERD, 0);
        submit(&mut gpu, &mut ram, 2);
        assert_eq!(gpu.host.channels[1][&0x1ff].classes[1], 0);
        // so does one whose predecessor never finished an entry (killed at a semaphore acquire)
        gpu.host.channels[1].get_mut(&0x1ff).unwrap().classes[1] = 0xc7c0;
        submit(&mut gpu, &mut ram, 0);
        submit(&mut gpu, &mut ram, 2);
        assert_eq!(gpu.host.channels[1][&0x1ff].classes[1], 0);
        // a different channel under the same id starts afresh
        ran(&mut gpu, &mut ram, 0x1ff);
        runlist(&mut ram, &[(0x1ff, INST + 0x8000, USERD)]);
        submit(&mut gpu, &mut ram, 1);
        assert_eq!(gpu.host.channels[1][&0x1ff].classes[1], 0);
    }

    /// A process exits: nvgpu unbinds its channel (CLEAR_CHANNEL) and takes it out of the
    /// runlist. The next process's channel may get the same id, instance block and USERD, with
    /// GP_GET where the old one stopped: it starts afresh all the same.
    #[test]
    fn an_unbound_channel_does_not_come_back() {
        let mut ram = ram();
        runlist(&mut ram, &[(0x1ff, INST, USERD)]);
        let mut gpu = Gpu::default();
        submit(&mut gpu, &mut ram, 1);
        ran(&mut gpu, &mut ram, 0x1ff);
        unbind(&mut gpu, &mut ram, 0x1ff);
        submit(&mut gpu, &mut ram, 0);
        submit(&mut gpu, &mut ram, 1);
        assert_eq!(gpu.host.channels[1][&0x1ff].classes[1], 0);
        // a CLEAR followed by another CHRAM update (the channel bound again) is not an unbind
        ran(&mut gpu, &mut ram, 0x1ff);
        unbind(&mut gpu, &mut ram, 0x1ff);
        gpu.write(u64::from(CHANNEL_RAM) + 0x10000 + 4 * 0x1ff, 2, &mut ram, &mut Host1x::default(), 0);
        submit(&mut gpu, &mut ram, 0);
        submit(&mut gpu, &mut ram, 1);
        assert_eq!(gpu.host.channels[1][&0x1ff].classes[1], 0xc7c0);
    }

    /// The GPU's reset (runtime suspend: nvgpu unbinds the channels, empties the runlists, and
    /// the GPU is reset) keeps the channels' contexts for the runlist submits after the resume
    /// (tests/gpu/orin/cuda/idle), also one that has not finished an entry.
    #[test]
    fn channels_keep_their_state_through_a_reset() {
        let mut ram = ram();
        runlist(&mut ram, &[(0x1ff, INST, USERD), (0x1fe, INST + 0x1000, USERD + 0x200)]);
        let mut gpu = Gpu::default();
        submit(&mut gpu, &mut ram, 2);
        ran(&mut gpu, &mut ram, 0x1ff);
        gpu.host.channels[1].get_mut(&0x1fe).unwrap().classes[1] = 0xc7c0;
        unbind(&mut gpu, &mut ram, 0x1ff);
        unbind(&mut gpu, &mut ram, 0x1fe);
        submit(&mut gpu, &mut ram, 0);
        gpu.reset();
        assert!(gpu.host.channels[1].is_empty());
        submit(&mut gpu, &mut ram, 2);
        assert_eq!(gpu.host.channels[1][&0x1ff].classes[1], 0xc7c0);
        assert_eq!(gpu.host.channels[1][&0x1fe].classes[1], 0xc7c0);
        // and channels still in the runlist at the reset
        gpu.reset();
        submit(&mut gpu, &mut ram, 2);
        assert_eq!(gpu.host.channels[1][&0x1ff].classes[1], 0xc7c0);
    }

    /// A parked channel keeps its classes and method state but not its engines' workers, whose
    /// warps hold registers and local memory from the last launch.
    #[test]
    fn parked_channels_release_their_workers() {
        let mut ram = ram();
        runlist(&mut ram, &[(0x1ff, INST, USERD)]);
        let mut gpu = Gpu::default();
        let fill = |gpu: &mut Gpu| {
            let c = gpu.host.channels[1].get_mut(&0x1ff).unwrap();
            c.compute.pipe().need_workers(4);
            c.threed.pipe().need_workers(4);
        };
        let held = |gpu: &mut Gpu| {
            let c = &mut gpu.host.parked.last_mut().unwrap().2;
            c.compute.pipe().workers.len() + c.threed.pipe().workers.len()
        };
        submit(&mut gpu, &mut ram, 1);
        ran(&mut gpu, &mut ram, 0x1ff);
        fill(&mut gpu);
        submit(&mut gpu, &mut ram, 0);
        assert_eq!(held(&mut gpu), 0);
        submit(&mut gpu, &mut ram, 1);
        assert_eq!(gpu.host.channels[1][&0x1ff].classes[1], 0xc7c0);
        fill(&mut gpu);
        gpu.reset();
        assert_eq!(held(&mut gpu), 0);
    }
}
