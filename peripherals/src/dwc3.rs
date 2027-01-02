//! A Synopsys DesignWare USB3 controller (DWC_usb3 3.30a) in device mode, as Linux's `dwc3` gadget
//! driver programs it (drivers/usb/dwc3/{core,gadget,ep0}.c): the RK3566's USB OTG port, the
//! Microduck's USB-C connector. The other end of the cable is `usb_pc::Pc`.
//!
//! What the model follows:
//!
//! - **Registers:** the global block (`GSNPSID`, `GHWPARAMS*`, the FIFO sizes the driver turns into
//!   endpoint packet limits), the device block (`DCFG`, `DCTL`, `DSTS`, `DEVTEN`, `DGCMD`,
//!   `DALEPENA`) and the per-endpoint command registers (`DEPCMDPAR2/1/0`, `DEPCMD`). A command
//!   completes when it is written (`CMDACT` reads clear, status 0); `StartTransfer` takes the
//!   TRB address in `PAR0:PAR1`, `EndTransfer` with `CMDIOC` answers with an `EPCmdCmplt` event.
//!   Everything else keeps what is written; `DCTL.CSFTRST` clears itself.
//! - **Events:** one event buffer (`GEVNTADRLO/HI`, `GEVNTSIZ`, `GEVNTCOUNT`): the controller
//!   writes 4-byte events at its own position, `GEVNTCOUNT` counts what the driver has not taken,
//!   and a write to it takes that many; the interrupt is a pending count with `GEVNTSIZ.INTMASK`
//!   clear. Events that find the buffer full wait for room.
//! - **The link:** with the pull-up on (`DCTL.RUN_STOP`) and the cable in, the PC resets the
//!   port: a USB-reset and a connect-done event (high speed, `DSTS.CONNECTSPD` = 0), then it
//!   enumerates. `DSTS.DEVCTRLHLT` follows `RUN_STOP`.
//! - **Transfers:** TRB rings in guest memory, read from where `StartTransfer` pointed and
//!   following link TRBs; a TRB the controller has done gets its remaining size written back
//!   and `HWO` cleared. A transfer descriptor is the TRBs up to one without `CHN`. An IN
//!   descriptor is one USB transfer the PC takes whole when it polls the endpoint; an OUT
//!   descriptor takes the PC's next message, ending short when the message ends first (the rest
//!   of the message fills the next descriptor). Events go out for TRBs with `IOC` (as
//!   `XferInProgress` where the endpoint enabled it, else `XferComplete`), for short packets, and
//!   `XferComplete` for `LST`.
//! - **Control transfers** on physical endpoints 0 (OUT) and 1 (IN), in the order the databook
//!   gives and the driver expects: the SETUP packet into endpoint 0's setup TRB and
//!   `XferComplete`; the data stage on whichever endpoint the direction says, once the driver
//!   started it; then `XferNotReady` with the control-status phase on the status stage's
//!   endpoint, repeated while the driver does not start the status TRB (as the PC's tokens keep
//!   coming), and its `XferComplete` ends the transfer. `SetStall` on endpoint 0 or 1 is the PC's
//!   STALL.
//!
//! - **Isochronous endpoints:** while the PC has the stream open and the driver has not started the
//!   endpoint, one `XferNotReady` with the microframe number; `StartTransfer`'s parameter is the
//!   microframe of the first packet, and one descriptor goes each interval from there, with an
//!   `XferInProgress` for it. An interval the driver has nothing ready for passes empty.
//!
//! Not modelled: SuperSpeed (the board's DT caps the port at high speed), the OTG and host
//! roles (a board with both wraps this and an xHCI), streams, LPM, suspend and
//! hibernation, link errors.
use crate::dma::Dma;
use crate::usb_pc::{Pc, Setup};
use std::collections::{BTreeMap, VecDeque};

/// The register window Linux maps (the DT's `reg`); the registers are in its first 64 KiB.
pub const SIZE: u64 = 0x40_0000;

const GSNPSID: u32 = 0xc120;
const GSTS: u32 = 0xc118;
const GHWPARAMS: [(u32, u32); 9] = [
    // DRD, AXI master, 64-bit data, 32-bit slave and address
    (0xc140, 0x2020_400a),
    // no power optimisation (no clock gating, no hibernation)
    (0xc144, 0x0000_0000),
    (0xc148, 0x0000_0000),
    // UTMI high-speed PHY, no SuperSpeed PHY, 16 endpoints of which 8 IN
    (0xc14c, (16 << 12) | (8 << 18) | (1 << 2)),
    (0xc150, 0x0000_0000),
    (0xc154, 0x0000_0000),
    (0xc158, 0x0000_0000),
    (0xc15c, 0x0000_0800),
    (0xc600, 0x0000_0000),
];
const GTXFIFOSIZ: u32 = 0xc300;
const GRXFIFOSIZ: u32 = 0xc380;
const GEVNTADRLO: u32 = 0xc400;
const GEVNTADRHI: u32 = 0xc404;
const GEVNTSIZ: u32 = 0xc408;
const GEVNTCOUNT: u32 = 0xc40c;
const DCTL: u32 = 0xc704;
const DEVTEN: u32 = 0xc708;
const DSTS: u32 = 0xc70c;
const DGCMD: u32 = 0xc714;
const DALEPENA: u32 = 0xc720;
const DEPCMD_BASE: u32 = 0xc800;

const DCTL_RUN_STOP: u32 = 1 << 31;
const DCTL_CSFTRST: u32 = 1 << 30;
const DSTS_DEVCTRLHLT: u32 = 1 << 22;
const DSTS_COREIDLE: u32 = 1 << 23;
const LINK_DISCONNECTED: u32 = 4;
const CMDACT: u32 = 1 << 10;
const CMDIOC: u32 = 1 << 8;

const CMD_SETEPCONFIG: u32 = 1;
const CMD_SETSTALL: u32 = 4;
const CMD_CLEARSTALL: u32 = 5;
const CMD_STARTTRANSFER: u32 = 6;
const CMD_UPDATETRANSFER: u32 = 7;
const CMD_ENDTRANSFER: u32 = 8;

const DEVT_RESET: u32 = 1;
const DEVT_CONNECT_DONE: u32 = 2;
const DEPEVT_XFERCOMPLETE: u32 = 1;
const DEPEVT_XFERINPROGRESS: u32 = 2;
const DEPEVT_XFERNOTREADY: u32 = 3;
const DEPEVT_EPCMDCMPLT: u32 = 7;
const STATUS_SHORT: u32 = 1 << 1;
const STATUS_IOC: u32 = 1 << 2;
const STATUS_LST: u32 = 1 << 3;
const STATUS_CONTROL_STATUS: u32 = 2;
const EN_XFERCOMPLETE: u32 = 1 << 8;
const EN_XFERINPROGRESS: u32 = 1 << 9;
const EN_XFERNOTREADY: u32 = 1 << 10;

const TRB_HWO: u32 = 1 << 0;
const TRB_LST: u32 = 1 << 1;
const TRB_CHN: u32 = 1 << 2;
const TRB_ISP_IMI: u32 = 1 << 10;
const TRB_IOC: u32 = 1 << 11;
const TRBCTL_LINK: u32 = 8;
const SIZE_MASK: u32 = 0x00ff_ffff;

const NUM_EPS: usize = 16;
/// after the pull-up: when the PC sees the device and resets the port (ns)
const ATTACH_NS: u64 = 20_000_000;
/// the PC's polling interval (ns)
const POLL_NS: u64 = 1_000_000;
/// how often an unanswered control-status `XferNotReady` comes again (ns)
const NRDY_REPEAT_NS: u64 = 5_000_000;
/// most transfer descriptors one endpoint serves at a time, and link TRBs one walk follows
const TD_BATCH: usize = 64;
const LINK_HOPS: usize = 4;
const UFRAME_NS: u64 = 125_000;
/// how far behind isochronous endpoints may run and still catch up (microframes: 100 ms)
const ISO_LATE: u64 = 800;

#[derive(Clone, Copy, Default, Debug)]
struct Ep {
    /// `PAR2`, `PAR1`, `PAR0`, `DEPCMD` as the registers read back
    regs: [u32; 4],
    /// `SetEpConfig`'s event enables (its `PAR1`)
    events: u32,
    started: bool,
    /// the next TRB the controller reads
    trb: u64,
    stalled: bool,
    /// isochronous: microframes per packet; the microframe of the next one; the PC's tokens have
    /// been reported (`XferNotReady`) since the endpoint was last stopped
    iso: Option<u32>,
    next_uf: u64,
    asked: bool,
}

#[derive(Clone, Copy, Debug)]
struct Trb {
    addr: u64,
    buf: u64,
    size: u32,
    ctrl: u32,
}

impl Trb {
    fn len(&self) -> usize {
        (self.size & SIZE_MASK) as usize
    }
    fn kind(&self) -> u32 {
        (self.ctrl >> 4) & 0x3f
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Setup,
    DataIn,
    DataOut,
    /// waiting for the driver to start the status TRB on this endpoint
    Status(usize),
}

struct Control {
    setup: Setup,
    stage: Stage,
    data_in: Vec<u8>,
    nrdy_at: u64,
}

pub struct Dwc3 {
    regs: BTreeMap<u32, u32>,
    eps: [Ep; NUM_EPS],
    evt_addr: u64,
    evt_size: u32,
    evt_mask: bool,
    evt_pos: u32,
    evt_count: u32,
    backlog: VecDeque<u32>,
    pub pc: Pc,
    /// the cable is in (a PC at the other end)
    pub attached: bool,
    connected: bool,
    connect_at: Option<u64>,
    control: Option<Control>,
    now: u64,
    next_poll: u64,
    /// events posted, events that waited for room
    pub events: u64,
    pub overflows: u64,
}

fn depevt(ep: usize, kind: u32, status: u32, params: u32) -> u32 {
    (params << 16) | (status << 12) | (kind << 6) | ((ep as u32) << 1)
}

/// The USB endpoint address of physical endpoint `n` (even OUT, odd IN).
fn address(n: usize) -> u8 {
    (n >> 1) as u8 | if n & 1 == 1 { 0x80 } else { 0 }
}

impl Dwc3 {
    pub fn new(pc: Pc) -> Self {
        Dwc3 {
            regs: BTreeMap::new(),
            eps: [Ep::default(); NUM_EPS],
            evt_addr: 0,
            evt_size: 0,
            evt_mask: false,
            evt_pos: 0,
            evt_count: 0,
            backlog: VecDeque::new(),
            pc,
            attached: false,
            connected: false,
            connect_at: None,
            control: None,
            now: 0,
            next_poll: 0,
            events: 0,
            overflows: 0,
        }
    }

    pub fn irq(&self) -> bool {
        self.evt_count > 0 && !self.evt_mask
    }

    pub fn connected(&self) -> bool {
        self.connected
    }

    fn reg(&self, off: u32) -> u32 {
        self.regs.get(&off).copied().unwrap_or(0)
    }

    pub fn read(&mut self, off: u64) -> u32 {
        let off = (off & 0xffff) as u32 & !3;
        if let Some(&(_, v)) = GHWPARAMS.iter().find(|p| p.0 == off) {
            return v;
        }
        match off {
            GSNPSID => 0x5533_330a,
            GSTS => 0, // device mode
            // each IN endpoint's TxFIFO: 512 words of 64 bits; the shared RxFIFO: 1024 words
            o if (GTXFIFOSIZ..GTXFIFOSIZ + 0x80).contains(&o) => self.regs.get(&o).copied().unwrap_or(0x200 | ((o - GTXFIFOSIZ) / 4 * 0x200) << 16),
            o if (GRXFIFOSIZ..GRXFIFOSIZ + 0x80).contains(&o) => self.regs.get(&o).copied().unwrap_or(if o == GRXFIFOSIZ { 0x400 } else { 0 }),
            GEVNTADRLO => self.evt_addr as u32,
            GEVNTADRHI => (self.evt_addr >> 32) as u32,
            GEVNTSIZ => self.evt_size | if self.evt_mask { 1 << 31 } else { 0 },
            GEVNTCOUNT => self.evt_count,
            DSTS => {
                let run = self.reg(DCTL) & DCTL_RUN_STOP != 0;
                let link = if self.connected { 0 } else { LINK_DISCONNECTED };
                let frame = ((self.now / 125_000) & 0x3fff) as u32;
                (link << 18) | (frame << 3) | if run { 0 } else { DSTS_DEVCTRLHLT | DSTS_COREIDLE }
            }
            o if (DEPCMD_BASE..DEPCMD_BASE + NUM_EPS as u32 * 16).contains(&o) => {
                let n = ((o - DEPCMD_BASE) / 16) as usize;
                self.eps[n].regs[((o - DEPCMD_BASE) % 16 / 4) as usize]
            }
            o => self.reg(o),
        }
    }

    pub fn write(&mut self, off: u64, value: u32, dma: &mut Dma) {
        let off = (off & 0xffff) as u32 & !3;
        match off {
            GEVNTADRLO => { self.evt_addr = (self.evt_addr & !0xffff_ffff) | u64::from(value); self.evt_pos = 0; self.evt_count = 0; }
            GEVNTADRHI => self.evt_addr = (self.evt_addr & 0xffff_ffff) | (u64::from(value) << 32),
            GEVNTSIZ => {
                self.evt_size = value & 0xffff;
                self.evt_mask = value & (1 << 31) != 0;
            }
            GEVNTCOUNT => {
                self.evt_count -= (value & 0xfffc).min(self.evt_count);
                self.drain_backlog(dma);
            }
            DCTL => {
                let was = self.reg(DCTL);
                if value & DCTL_CSFTRST != 0 {
                    self.soft_reset();
                }
                self.regs.insert(DCTL, value & !DCTL_CSFTRST);
                if (was ^ value) & DCTL_RUN_STOP != 0 {
                    self.update_link();
                }
            }
            DGCMD => { self.regs.insert(DGCMD, value & !CMDACT); }
            o if (DEPCMD_BASE..DEPCMD_BASE + NUM_EPS as u32 * 16).contains(&o) => {
                let n = ((o - DEPCMD_BASE) / 16) as usize;
                let r = ((o - DEPCMD_BASE) % 16 / 4) as usize;
                if r == 3 {
                    self.command(n, value, dma);
                } else {
                    self.eps[n].regs[r] = value;
                }
            }
            o => { self.regs.insert(o, value); }
        }
    }

    fn soft_reset(&mut self) {
        self.eps = [Ep::default(); NUM_EPS];
        self.control = None;
        self.backlog.clear();
        if self.connected {
            self.pc.disconnect();
        }
        self.connected = false;
        self.connect_at = None;
    }

    /// The pull-up or the cable changed.
    fn update_link(&mut self) {
        let up = self.attached && self.reg(DCTL) & DCTL_RUN_STOP != 0;
        if up && !self.connected && self.connect_at.is_none() {
            self.connect_at = Some(self.now + ATTACH_NS);
        } else if !up {
            if self.connected {
                self.pc.disconnect();
            }
            self.connected = false;
            self.connect_at = None;
            self.control = None;
        }
    }

    pub fn set_attached(&mut self, attached: bool) {
        self.attached = attached;
        self.update_link();
    }

    fn post(&mut self, event: u32, dma: &mut Dma) {
        self.events += 1;
        if !self.backlog.is_empty() || !self.write_event(event, dma) {
            self.overflows += 1;
            self.backlog.push_back(event);
        }
    }

    fn write_event(&mut self, event: u32, dma: &mut Dma) -> bool {
        if self.evt_addr == 0 || self.evt_size < 4 || self.evt_count + 4 > self.evt_size {
            return false;
        }
        let Some(buf) = dma.slice(self.evt_addr + u64::from(self.evt_pos), 4) else { return false };
        buf.copy_from_slice(&event.to_le_bytes());
        self.evt_pos = (self.evt_pos + 4) % self.evt_size;
        self.evt_count += 4;
        true
    }

    fn drain_backlog(&mut self, dma: &mut Dma) {
        while let Some(&e) = self.backlog.front() {
            if !self.write_event(e, dma) {
                break;
            }
            self.backlog.pop_front();
        }
    }

    fn post_ep(&mut self, n: usize, kind: u32, status: u32, params: u32, dma: &mut Dma) {
        let en = self.eps[n].events;
        let enabled = match kind {
            DEPEVT_XFERCOMPLETE => en & EN_XFERCOMPLETE != 0,
            DEPEVT_XFERINPROGRESS => en & EN_XFERINPROGRESS != 0,
            DEPEVT_XFERNOTREADY => en & EN_XFERNOTREADY != 0,
            _ => true,
        };
        if enabled {
            self.post(depevt(n, kind, status, params), dma);
        }
    }

    fn post_dev(&mut self, kind: u32, dma: &mut Dma) {
        if self.reg(DEVTEN) & (1 << kind) != 0 {
            self.post(1 | (kind << 8), dma);
        }
    }

    fn command(&mut self, n: usize, value: u32, dma: &mut Dma) {
        let (par1, par0) = (self.eps[n].regs[1], self.eps[n].regs[2]);
        let cmd = value & 0xf;
        let mut readback = value & !(CMDACT | 0xf000);
        match cmd {
            CMD_SETEPCONFIG => {
                self.eps[n].events = par1;
                // type 1 is isochronous; bInterval - 1 in the second parameter
                self.eps[n].iso = (n > 1 && (par0 >> 1) & 3 == 1).then(|| 1 << ((par1 >> 16) & 0xf));
                self.eps[n].asked = false;
            }
            CMD_SETSTALL => {
                self.eps[n].stalled = true;
                if n <= 1 && self.control.take().is_some() {
                    self.pc.control_done(None, self.now);
                }
            }
            CMD_CLEARSTALL => self.eps[n].stalled = false,
            CMD_STARTTRANSFER => {
                let ep = &mut self.eps[n];
                ep.trb = (u64::from(par0) << 32) | u64::from(par1);
                ep.started = true;
                ep.stalled = false;
                if let Some(every) = ep.iso {
                    // the 16-bit microframe number, near the one now
                    let uf = self.now / UFRAME_NS;
                    let ahead = (value >> 16).wrapping_sub(uf as u32) as u16 as i16;
                    ep.next_uf = uf.saturating_add_signed(i64::from(ahead)).max(uf + 1);
                    if ahead < 1 { ep.next_uf = uf + u64::from(every); }
                }
                // the transfer resource index (`DWC3_DEPCMD_GET_RSC_IDX`)
                readback = (readback & !(0x7f << 16)) | ((n as u32 + 1) << 16);
            }
            CMD_ENDTRANSFER => {
                self.eps[n].started = false;
                self.eps[n].asked = false;
                if value & CMDIOC != 0 {
                    self.eps[n].regs[3] = readback;
                    self.post_ep(n, DEPEVT_EPCMDCMPLT, 0, CMD_ENDTRANSFER << 8, dma);
                    return;
                }
            }
            _ => {} // SetTransfResource, GetEpState, DepStartCfg, UpdateTransfer (served below)
        }
        self.eps[n].regs[3] = readback;
        if matches!(cmd, CMD_STARTTRANSFER | CMD_UPDATETRANSFER) {
            if n <= 1 { self.serve_control(dma); } else if self.eps[n].iso.is_none() { self.serve(n, dma); }
        }
    }

    fn read_trb(dma: &Dma, addr: u64) -> Option<Trb> {
        let b = dma.get(addr, 16)?;
        let w = |i: usize| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
        Some(Trb { addr, buf: u64::from(w(0)) | (u64::from(w(1)) << 32), size: w(2), ctrl: w(3) })
    }

    fn write_back(dma: &mut Dma, trb: &Trb, remaining: usize) {
        if let Some(b) = dma.slice(trb.addr + 8, 8) {
            let size = (trb.size & !SIZE_MASK & !(0xf << 28)) | (remaining as u32 & SIZE_MASK);
            b[..4].copy_from_slice(&size.to_le_bytes());
            b[4..].copy_from_slice(&(trb.ctrl & !TRB_HWO).to_le_bytes());
        }
    }

    /// The transfer descriptor at endpoint `n`'s ring position, if the driver has given all of it
    /// to the controller: its TRBs, and where the next descriptor starts.
    fn descriptor(&self, n: usize, dma: &Dma) -> Option<(Vec<Trb>, u64)> {
        let mut at = self.eps[n].trb;
        let mut trbs = Vec::new();
        let mut hops = 0;
        loop {
            let trb = Self::read_trb(dma, at)?;
            if trb.ctrl & TRB_HWO == 0 {
                return None;
            }
            if trb.kind() == TRBCTL_LINK {
                hops += 1;
                if hops > LINK_HOPS { return None; }
                at = trb.buf & !0xf;
                continue;
            }
            trbs.push(trb);
            at += 16;
            if trb.ctrl & TRB_CHN == 0 || trbs.len() >= 256 {
                return Some((trbs, at));
            }
        }
    }

    /// Bulk and interrupt endpoint `n`: the descriptors the PC can take or fill now.
    fn serve(&mut self, n: usize, dma: &mut Dma) {
        if !self.connected || !self.pc.configured {
            return;
        }
        for _ in 0..TD_BATCH {
            let ep = self.eps[n];
            if !ep.started || ep.stalled {
                return;
            }
            let Some((trbs, next)) = self.descriptor(n, dma) else { return };
            let addr = address(n);
            let (status, lst) = if n & 1 == 1 {
                if !self.pc.wants_in(addr) {
                    return; // the PC does not poll it now: a NAK
                }
                let mut data = Vec::new();
                for t in &trbs {
                    if t.len() > 0 {
                        data.extend_from_slice(dma.get(t.buf, t.len()).unwrap_or(&[]));
                    }
                    Self::write_back(dma, t, 0);
                }
                self.pc.in_data(addr, &data, self.now);
                (0, trbs.iter().any(|t| t.ctrl & TRB_LST != 0))
            } else {
                let Some(message) = self.pc.out_front(addr) else { return };
                let mut offset = 0;
                let mut short = false;
                for t in &trbs {
                    if short {
                        Self::write_back(dma, t, t.len());
                        continue;
                    }
                    let k = t.len().min(message.len() - offset);
                    if k > 0 {
                        if let Some(buf) = dma.slice(t.buf, k) {
                            buf.copy_from_slice(&message[offset..offset + k]);
                        }
                    }
                    offset += k;
                    Self::write_back(dma, t, t.len() - k);
                    short = k < t.len();
                }
                if offset >= message.len() {
                    self.pc.out_pop(addr);
                } else {
                    message.drain(..offset);
                }
                (if short { STATUS_SHORT } else { 0 }, trbs.iter().any(|t| t.ctrl & TRB_LST != 0))
            };
            self.eps[n].trb = next;
            let ioc = trbs.iter().any(|t| t.ctrl & (TRB_IOC | TRB_ISP_IMI) != 0);
            if lst {
                self.eps[n].started = false;
                self.post_ep(n, DEPEVT_XFERCOMPLETE, status | STATUS_LST, 0, dma);
                return;
            }
            if ioc || status != 0 {
                let kind = if self.eps[n].events & EN_XFERINPROGRESS != 0 { DEPEVT_XFERINPROGRESS } else { DEPEVT_XFERCOMPLETE };
                self.post_ep(n, kind, status | if ioc { STATUS_IOC } else { 0 }, 0, dma);
            }
        }
    }

    /// Isochronous endpoint `n`: the packets due by now.
    fn serve_iso(&mut self, n: usize, every: u32, dma: &mut Dma) {
        let (uf, addr) = (self.now / UFRAME_NS, address(n));
        if !self.pc.wants_iso(addr) || self.reg(DALEPENA) >> n & 1 == 0 {
            self.eps[n].asked = false;
            return;
        }
        if !self.eps[n].started {
            if !self.eps[n].asked {
                self.eps[n].asked = true;
                self.post_ep(n, DEPEVT_XFERNOTREADY, 0, uf as u32 & 0xffff, dma);
            }
            return;
        }
        if self.eps[n].next_uf + ISO_LATE < uf { self.eps[n].next_uf = uf; }
        while self.eps[n].started && self.eps[n].next_uf <= uf {
            let at = self.eps[n].next_uf;
            self.eps[n].next_uf += u64::from(every);
            // the PC sends whether or not the board is ready: its packet is lost then
            let packet = if n & 1 == 0 { self.pc.iso_out(addr) } else { Vec::new() };
            let Some((trbs, next)) = self.descriptor(n, dma) else {
                if let Some(m) = self.pc.music.as_mut() { m.missed += 1; }
                continue;
            };
            let (mut data, mut offset) = (Vec::new(), 0);
            for t in &trbs {
                if n & 1 == 1 {
                    data.extend_from_slice(dma.get(t.buf, t.len()).unwrap_or(&[]));
                    Self::write_back(dma, t, 0);
                } else {
                    let k = t.len().min(packet.len() - offset);
                    if let Some(b) = dma.slice(t.buf, k) { b.copy_from_slice(&packet[offset..offset + k]); }
                    offset += k;
                    Self::write_back(dma, t, t.len() - k);
                }
            }
            if n & 1 == 1 { self.pc.iso_in(addr, &data); }
            self.eps[n].trb = next;
            if trbs.iter().any(|t| t.ctrl & TRB_IOC != 0) {
                self.post_ep(n, DEPEVT_XFERINPROGRESS, STATUS_IOC, at as u32 & 0xffff, dma);
            }
        }
    }

    /// Endpoints 0 and 1: the stage of the PC's control transfer the driver has made ready.
    fn serve_control(&mut self, dma: &mut Dma) {
        while let Some(mut c) = self.control.take() {
            let ep = match c.stage {
                Stage::Setup | Stage::DataOut => 0,
                Stage::DataIn => 1,
                Stage::Status(e) => e,
            };
            let ready = self.eps[ep].started && !self.eps[ep].stalled;
            let Some((trbs, next)) = ready.then(|| self.descriptor(ep, dma)).flatten() else {
                self.control = Some(c);
                return;
            };
            self.eps[ep].trb = next;
            self.eps[ep].started = false; // a control TRB carries LST: the transfer ends with it
            let mut events = Vec::new();
            match c.stage {
                Stage::Setup => {
                    if let Some(b) = dma.slice(trbs[0].buf, 8) {
                        b.copy_from_slice(&c.setup.packet);
                    }
                    Self::write_back(dma, &trbs[0], trbs[0].len().saturating_sub(8));
                    let (len, is_in) = (c.setup.length(), c.setup.is_in());
                    c.stage = if len == 0 { Stage::Status(1) } else if is_in { Stage::DataIn } else { Stage::DataOut };
                    events.push((0, DEPEVT_XFERCOMPLETE, STATUS_LST));
                    if len == 0 {
                        events.push((1, DEPEVT_XFERNOTREADY, STATUS_CONTROL_STATUS));
                    }
                }
                Stage::DataIn => {
                    for t in &trbs {
                        let room = c.setup.length().saturating_sub(c.data_in.len());
                        let k = t.len().min(room);
                        c.data_in.extend_from_slice(dma.get(t.buf, k).unwrap_or(&[]));
                        Self::write_back(dma, t, t.len() - k);
                    }
                    c.stage = Stage::Status(0);
                    events.push((1, DEPEVT_XFERCOMPLETE, STATUS_LST));
                    events.push((0, DEPEVT_XFERNOTREADY, STATUS_CONTROL_STATUS));
                }
                Stage::DataOut => {
                    let mut offset = 0;
                    for t in &trbs {
                        let rest = &c.setup.out[offset.min(c.setup.out.len())..];
                        let k = t.len().min(rest.len());
                        if let Some(b) = dma.slice(t.buf, k) {
                            b.copy_from_slice(&rest[..k]);
                        }
                        offset += k;
                        Self::write_back(dma, t, t.len() - k);
                    }
                    let short = offset < trbs.iter().map(Trb::len).sum::<usize>();
                    c.stage = Stage::Status(1);
                    events.push((0, DEPEVT_XFERCOMPLETE, STATUS_LST | if short { STATUS_SHORT } else { 0 }));
                    events.push((1, DEPEVT_XFERNOTREADY, STATUS_CONTROL_STATUS));
                }
                Stage::Status(e) => {
                    for t in &trbs {
                        Self::write_back(dma, t, t.len());
                    }
                    self.post_ep(e, DEPEVT_XFERCOMPLETE, STATUS_LST, 0, dma);
                    self.pc.control_done(Some(c.data_in), self.now);
                    return;
                }
            }
            c.nrdy_at = self.now;
            self.control = Some(c);
            for (e, kind, status) in events {
                self.post_ep(e, kind, status, 0, dma);
            }
        }
    }

    /// Time-driven work: the PC's attach and port reset, its next request, endpoints with work.
    pub fn tick(&mut self, now: u64, dma: &mut Dma) {
        self.now = now;
        if let Some(at) = self.connect_at.filter(|&at| now >= at) {
            let _ = at;
            self.connect_at = None;
            self.connected = true;
            self.post_dev(DEVT_RESET, dma);
            self.post_dev(DEVT_CONNECT_DONE, dma);
            self.pc.port_reset(now);
        }
        if !self.connected {
            return;
        }
        let poll = now >= self.next_poll;
        if poll {
            self.next_poll = now + POLL_NS;
            self.pc.tick(now);
        }
        if self.control.is_none() {
            if let Some(setup) = self.pc.next_setup(now) {
                self.control = Some(Control { setup, stage: Stage::Setup, data_in: Vec::new(), nrdy_at: now });
            }
        }
        self.serve_control(dma);
        // the PC's tokens keep coming while the driver has not started the status stage
        if let Some(c) = self.control.as_mut() {
            if let Stage::Status(e) = c.stage {
                if now >= c.nrdy_at + NRDY_REPEAT_NS && !self.eps[e].started {
                    c.nrdy_at = now;
                    self.post_ep(e, DEPEVT_XFERNOTREADY, STATUS_CONTROL_STATUS, 0, dma);
                }
            }
        }
        for n in 2..NUM_EPS {
            match self.eps[n].iso {
                Some(every) => self.serve_iso(n, every, dma),
                None => if poll || self.pc.has_out() { self.serve(n, dma); }
            }
        }
    }

    /// When `tick` has work next (ns).
    pub fn next_event(&self) -> Option<u64> {
        let attach = self.connect_at;
        let poll = (self.connected && (self.pc.enumerating() || self.pc.configured || self.control.is_some())).then_some(self.next_poll);
        let nrdy = self.control.as_ref().and_then(|c| matches!(c.stage, Stage::Status(_)).then_some(c.nrdy_at + NRDY_REPEAT_NS));
        let pc = self.connected.then(|| self.pc.next_event(self.now)).flatten();
        let iso = if self.connected { self.eps.iter().filter(|e| e.iso.is_some() && e.started).map(|e| e.next_uf * UFRAME_NS).min() } else { None };
        [attach, poll, nrdy, pc, iso].into_iter().flatten().min()
    }

    /// One line for the run report.
    pub fn report(&self) -> String {
        let net = &self.pc.net;
        format!(
            "USB-C (DWC3 device): {}, {} events{}; the PC: {}{}",
            if self.connected { "connected at high speed" } else if self.attached { "cable in, no pull-up" } else { "no cable" },
            self.events,
            if self.overflows > 0 { format!(" ({} waited for room)", self.overflows) } else { String::new() },
            if self.pc.configured { format!("configured {:04x}:{:04x} ({})", self.pc.vendor_product.0, self.pc.vendor_product.1, self.pc.functions.names.join("+")) } else { "not configured".into() },
            match net.ip { Some(ip) => format!(", leased {}.{}.{}.{} from the board", ip[0], ip[1], ip[2], ip[3]), None => String::new() },
        ) + &match self.pc.music.as_ref().filter(|m| m.packets != [0; 2]) {
            Some(m) => format!("; sound at {} Hz: {} frames recorded, {} played, {} bad packets, {} missed", m.rate, m.frames[0], m.frames[1], m.bad, m.missed),
            None => String::new(),
        }
    }
}
