//! BCM2712, the Raspberry Pi 5's SoC: four Cortex-A76 cores, the GIC-400 (GICv2, 320 lines), the
//! generic timer (54 MHz), the PL011 debug UART (`uart10`, the 3-pin connector between the HDMI
//! ports), the RNG200, RAM, and the PCIe root complex `pcie2` with the RP1 behind it (`pcie`,
//! `rp1`: Ethernet, USB, GPIO) and the MIP0 MSI controller its interrupts go through. Direct
//! Linux boot with a reduced device tree generated from the stock `bcm2712-rpi-5-b.dtb`'s nodes
//! (`boot`); PSCI is the host's, as Trusted Firmware-A provides it on the board.
//!
//! The cores take turns on one host thread in rounds of virtual time, as on the Orange Pi 5
//! (`rk3588`): runs are repeatable.
pub mod asimov_head;
pub mod boot;
pub mod pcie;
pub mod rp1;
mod snapshot;

use arm_a64::{Cpu, CpuProfile};
use bcm2711::gic::Gic;
use emu_core::{Bus, Core, Fault, Stop, Trap};
use peripherals::pl011::Pl011;

/// The SoC's peripheral window: the device tree's `soc@107c000000` maps its child address 0 to
/// 0x10_0000_0000 (`ranges = <0x0 0x10 0x0 0x80000000>`), so a node at `@7d001000` is at
/// 0x10_7d00_1000.
pub const SOC: u64 = 0x10_0000_0000;
/// The debug UART (`uart10`, `serial10`, Linux's ttyAMA10): an Arm PL011 (`arm,pl011-axi`).
pub const UART10: u64 = SOC + 0x7d00_1000;
pub const UART10_SIZE: u64 = 0x1000;
/// GIC-400: distributor and CPU interface (the hypervisor's interfaces are not modelled).
pub const GICD: u64 = SOC + 0x7fff_9000;
pub const GICC: u64 = SOC + 0x7fff_a000;
/// The hardware RNG (iproc RNG200).
pub const RNG: u64 = SOC + 0x7d20_8000;
pub const RNG_SIZE: u64 = 0x28;
/// uart10's interrupt: SPI 121
pub const UART10_IRQ: usize = 32 + 121;
/// The BCM2712's GIC-400 has 320 interrupt lines (SPIs up to 287: `pcie2`'s are 229 to 234).
pub const GIC_LINES: usize = 320;
/// The generic timer's frequency (the 54 MHz crystal, as on the Pi 4).
pub const CNTFRQ: u64 = 54_000_000;
pub const MAX_CPUS: usize = 4;
/// RAM the machine takes, in MiB (the Pi 5 is sold with 1, 2, 4, 8 and 16 GB)
pub const RAM_MB: std::ops::RangeInclusive<usize> = 256..=8192;

/// The BCM2712's Cortex-A76 r4p1. The RK3588's A76 profile (`CpuProfile::CORTEX_A76`) with this
/// chip's revision and without the GICv3 system registers: the BCM2712 has a GIC-400, whose
/// CPU interface is memory-mapped, so its cores report none (ID_AA64PFR0_EL1.GIC = 0).
pub const CORTEX_A76: CpuProfile = CpuProfile { midr: 0x414f_d0b1, gic_sysregs: false, ..CpuProfile::CORTEX_A76 };

/// MPIDR_EL1 of core `k` without the RES1 bit: MT set, Aff1 = core (the DT's `reg = <0x100>` is
/// core 1), as on the Pi 5.
pub fn core_mpidr(k: usize) -> u64 { 0x0100_0000 | (k as u64) << 8 }

pub struct Soc {
    pub ram: Vec<u8>,
    pub uart: Pl011,
    pub gic: Gic,
    pub rng: bcm2711::periph::Rng200,
    /// `pcie2` and the RP1 behind it
    pub pcie: pcie::Pcie,
    pub mip: pcie::mip::Mip,
    /// the virtual network behind the RP1's Ethernet port (`connect_network`)
    pub net: Option<sbc_net::net::VirtualNet>,
    /// the Ethernet port wired to something outside the machine (a lock-step kernel's link,
    /// `Machine::connect_wire`) instead of `net`: the frames the guest sent, each with its time
    /// (ns), until the host takes them
    pub wire: Option<Vec<(u64, Vec<u8>)>>,
    /// when the network is next polled (ns)
    pub next_net_poll: u64,
    /// virtual time devices have seen (ns)
    pub now: u64,
    /// the core whose accesses reach the GIC's banked registers
    pub cur: usize,
    /// a device register was touched: interrupt lines must be re-derived
    pub dirty: bool,
    /// pages of the peripheral window accessed that nothing models (read as zero, writes ignored)
    pub unknown: Vec<u64>,
    /// the Asimov 1 head's HAT on the GPIO header (`--board asimov-head`)
    pub hat: Option<asimov_head::Hat>,
}

impl Soc {
    fn new(ram: usize, ncpu: usize) -> Self {
        Soc { ram: vec![0; ram], uart: Pl011::new(), gic: Gic::with_lines(ncpu, GIC_LINES), rng: Default::default(), pcie: Default::default(), mip: Default::default(),
              net: None, wire: None, next_net_poll: 0, now: 0, cur: 0, dirty: true, unknown: Vec::new(), hat: None }
    }

    fn note(&mut self, a: u64) {
        let page = a & !0xfff;
        if !self.unknown.contains(&page) { self.unknown.push(page); }
    }

    /// A 32-bit register read at `a` (word aligned).
    fn mmio_read(&mut self, a: u64) -> Result<u32, Fault> {
        self.dirty = true;
        Ok(match a {
            UART10..=0x10_7d00_1fff => self.uart.read(a - UART10),
            GICD..=0x10_7fff_9fff => self.gic.dist_read(self.cur, a - GICD),
            GICC..=0x10_7fff_bfff => self.gic.cpu_read(self.cur, a - GICC),
            RNG..=0x10_7d20_8027 => self.rng.read(a - RNG),
            pcie::BASE..=0x10_0012_930f => self.pcie.read(a - pcie::BASE),
            pcie::mip::BASE..=0x10_0013_00bf => self.mip.read(a - pcie::mip::BASE),
            // the rest of the window: devices not modelled (no node in the device tree)
            0x10_0000_0000..=0x10_7fff_ffff => { self.note(a); 0 }
            _ => match pcie::Pcie::window(a) {
                Some(p) => self.pcie.mem_read(p),
                None => return Err(Fault::Unmapped),
            },
        })
    }

    /// A `size`-byte write of `v` (unshifted) at `a`.
    fn mmio_write(&mut self, a: u64, v: u32, size: u32) -> Result<(), Fault> {
        self.dirty = true;
        if (GICD..=0x10_7fff_9fff).contains(&a) && size < 4 {
            // byte-accessible registers (priorities, targets): read-modify-write of the word
            let (o, sh) = ((a - GICD) & !3, 8 * (a & 3));
            let mask = if size == 1 { 0xffu32 } else { 0xffff };
            let v = if (0x400..0xc00).contains(&o) { (self.gic.dist_read(self.cur, o) & !(mask << sh)) | ((v & mask) << sh) } else { (v & mask) << sh };
            self.gic.dist_write(self.cur, o, v);
            return Ok(());
        }
        if (pcie::BASE..=0x10_0012_930f).contains(&a) { self.pcie.write(a - pcie::BASE, v, size); return Ok(()); }
        if let Some(p) = pcie::Pcie::window(a) { self.pcie.mem_write(p, v, size, &mut self.ram); return Ok(()); }
        let a = a & !3;
        match a {
            UART10..=0x10_7d00_1fff => self.uart.write(a - UART10, v),
            GICD..=0x10_7fff_9fff => self.gic.dist_write(self.cur, a - GICD, v),
            GICC..=0x10_7fff_bfff => self.gic.cpu_write(self.cur, a - GICC, v),
            RNG..=0x10_7d20_8027 => self.rng.write(a - RNG, v),
            pcie::mip::BASE..=0x10_0013_00bf => { if let Some(irq) = self.mip.write(a - pcie::mip::BASE, v) { self.gic.pulse(irq); } }
            0x10_0000_0000..=0x10_7fff_ffff => self.note(a),
            _ => return Err(Fault::Unmapped),
        }
        Ok(())
    }

    /// The devices' interrupt lines into the GIC; the RP1's as MSI-X messages through MIP0.
    pub fn device_lines(&mut self) {
        let u = self.uart.irq();
        self.gic.set_level(UART10_IRQ, u);
        if self.pcie.link_up() {
            for (addr, data) in self.pcie.rp1.signal() {
                // the inbound window to MIP0's registers: a write of the vector to RAISE
                if let Some(o) = addr.checked_sub(pcie::MSI_PCI).filter(|&o| o < 0x1000) {
                    if let Some(irq) = self.mip.write(o, data) { self.gic.pulse(irq); }
                } else if let Some(r) = addr.checked_sub(rp1::gem::DMA_BASE).map(|o| o as usize).filter(|&o| o + 4 <= self.ram.len()) {
                    // a message to RAM (no driver asks for that, but it is where it would go)
                    self.ram[r..r + 4].copy_from_slice(&data.to_le_bytes());
                }
            }
        }
    }

    /// Device work up to time `now` (ns): Ethernet frames and the network's timers, USB.
    pub fn service(&mut self, now: u64) {
        self.now = self.now.max(now);
        let rp1 = &mut self.pcie.rp1;
        match self.net.as_mut() {
            Some(net) => {
                let now_us = now / 1000;
                let receiving = rp1.gem.receiving();
                for frame in std::mem::take(&mut rp1.gem.tx_out) {
                    let replies = net.handle(&frame, now_us);
                    if receiving { sbc_net::net::enqueue_bounded(&mut rp1.gem.rx_queue, replies); }
                }
                if now >= self.next_net_poll {
                    let replies = net.poll(now_us);
                    if receiving { sbc_net::net::enqueue_bounded(&mut rp1.gem.rx_queue, replies); }
                    self.next_net_poll = now.saturating_add(1_000_000);
                }
                if !rp1.gem.rx_queue.is_empty() { rp1.gem.deliver(&mut self.ram); }
            }
            None => match self.wire.as_mut() {
                Some(wire) => {
                    // sent now: the guest's start of transmission made the machine look at its devices
                    wire.extend(std::mem::take(&mut rp1.gem.tx_out).into_iter().map(|f| (now, f)));
                    if !rp1.gem.rx_queue.is_empty() {
                        rp1.gem.deliver(&mut self.ram);
                        // a full ring is tried again a millisecond on, as with `net`
                        if now >= self.next_net_poll { self.next_net_poll = now.saturating_add(1_000_000); }
                    }
                }
                None => rp1.gem.tx_out.clear(),
            },
        }
        for u in rp1.usb.iter_mut() { u.tick(now, &mut self.ram); }
        if let Some(h) = self.hat.as_mut() { h.observe(now, &rp1.gpio); }
    }

    /// The next time a device has work (ns): the network poll, USB.
    pub fn next_event(&self) -> Option<u64> {
        let waiting = !self.pcie.rp1.gem.rx_queue.is_empty();
        let net = (self.net.as_ref().is_some_and(|n| n.nat.is_some() || waiting) || (self.wire.is_some() && waiting)).then_some(self.next_net_poll);
        let tone = self.hat.as_ref().and_then(|h| h.buzzer.deadline());
        [net, self.pcie.rp1.usb[0].next_event(), self.pcie.rp1.usb[1].next_event(), tone].into_iter().flatten().min()
    }

    #[inline]
    fn ram_slice(&mut self, a: u64, n: usize) -> Option<&mut [u8]> {
        let o = a as usize;
        if a < self.ram.len() as u64 && o + n <= self.ram.len() { Some(&mut self.ram[o..o + n]) } else { None }
    }
}

macro_rules! ram_rw {
    ($r:ident, $w:ident, $t:ty, $n:expr) => {
        #[inline]
        fn $r(&mut self, a: u64) -> Result<$t, Fault> {
            if let Some(s) = self.ram_slice(a, $n) { return Ok(<$t>::from_le_bytes(s.try_into().unwrap())); }
            let v = self.mmio_read(a & !3)? as u64 >> (8 * (a & 3));
            Ok(v as $t)
        }
        #[inline]
        fn $w(&mut self, a: u64, v: $t) -> Result<(), Fault> {
            if let Some(s) = self.ram_slice(a, $n) { s.copy_from_slice(&v.to_le_bytes()); return Ok(()); }
            self.mmio_write(a, v as u32, $n)
        }
    };
}

impl Bus for Soc {
    ram_rw!(read8, write8, u8, 1);
    ram_rw!(read16, write16, u16, 2);
    ram_rw!(read32, write32, u32, 4);
    fn read64(&mut self, a: u64) -> Result<u64, Fault> {
        if let Some(s) = self.ram_slice(a, 8) { return Ok(u64::from_le_bytes(s.try_into().unwrap())); }
        let lo = self.mmio_read(a)? as u64;
        let hi = self.mmio_read(a + 4)? as u64;
        Ok(lo | (hi << 32))
    }
    fn write64(&mut self, a: u64, v: u64) -> Result<(), Fault> {
        if let Some(s) = self.ram_slice(a, 8) { s.copy_from_slice(&v.to_le_bytes()); return Ok(()); }
        self.mmio_write(a, v as u32, 4)?;
        self.mmio_write(a + 4, (v >> 32) as u32, 4)
    }
}

/// What a core is doing between steps.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CoreState {
    /// powered off (not yet started by PSCI CPU_ON, or CPU_OFF)
    Off,
    Run,
    /// `wfi`: asleep until its interrupt line rises
    Wfi,
    /// `wfe` with no other core running: asleep until another core runs or time is skipped
    Wfe,
}

/// Virtual time each core runs per round while several cores are runnable (ns = instructions);
/// `SBC_QUANTUM` overrides it.
fn quantum() -> u64 {
    static Q: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *Q.get_or_init(|| std::env::var("SBC_QUANTUM").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000))
}

pub struct Machine {
    pub cpus: Vec<Cpu>,
    pub state: Vec<CoreState>,
    /// the device tree handed to Linux
    pub dtb: Vec<u8>,
    pub soc: Soc,
    /// virtual time in ns: the latest time any core or device has seen
    pub now: u64,
    /// the core running now (or last): it holds the shared JIT
    cur: usize,
    /// instruction count of the current core at which interrupt lines must be re-evaluated
    next_check: u64,
    /// virtual time at which the current round ends (u64::MAX: one core runs alone)
    round_end: u64,
    /// virtual time (ns) `run` does not go past: a lock-step kernel's next input or step end
    /// (u64::MAX: none)
    pub horizon: u64,
    pub irqs: u64,
    pub exceptions: u64,
    /// a debugger's breakpoints (set through `debug_breakpoint`)
    pub breakpoints: emu_core::debug::Breakpoints,
}

impl Machine {
    /// A Raspberry Pi 5 with `ram_bytes` of RAM and the first `ncpu` cores; only core 0 starts.
    pub fn new(ram_bytes: usize, ncpu: usize) -> Result<Self, String> {
        if !RAM_MB.contains(&(ram_bytes >> 20)) || ram_bytes & 0xf_ffff != 0 {
            return Err(format!("the Raspberry Pi 5 machine takes {}..{} MiB of RAM", RAM_MB.start(), RAM_MB.end()));
        }
        if !(1..=MAX_CPUS).contains(&ncpu) { return Err(format!("the BCM2712 has 1..{MAX_CPUS} cores")); }
        let mut m = Machine {
            cpus: Vec::new(), state: vec![CoreState::Off; ncpu], dtb: Vec::new(), soc: Soc::new(ram_bytes, ncpu), now: 0, cur: 0,
            next_check: 0, round_end: u64::MAX, horizon: u64::MAX, irqs: 0, exceptions: 0, breakpoints: Default::default(),
        };
        for k in 0..ncpu { let c = m.fresh_cpu(k); m.cpus.push(c); }
        m.state[0] = CoreState::Run;
        Ok(m)
    }

    fn fresh_cpu(&mut self, k: usize) -> Cpu {
        let mut cpu = Cpu::new();
        cpu.profile = CORTEX_A76;
        cpu.sys.cntfrq = CNTFRQ;
        cpu.sys.mpidr = core_mpidr(k);
        cpu.ram = self.soc.ram.as_mut_ptr();
        cpu.ram_len = self.soc.ram.len() as u64;
        cpu.firmware_calls_to_host = true;
        // one compiled-pages map for all cores (IC IVAU broadcasts only where code was compiled)
        cpu.code_pages = Some(match self.cpus.first().and_then(|c| c.code_pages.clone()) { Some(m) => m, None => Cpu::code_page_map(cpu.ram_len) });
        cpu
    }

    /// Core 0, the boot core.
    pub fn cpu(&self) -> &Cpu { &self.cpus[0] }
    pub fn cpu_mut(&mut self) -> &mut Cpu { &mut self.cpus[0] }
    /// Instructions retired by all cores.
    pub fn instret(&self) -> u64 { self.cpus.iter().map(|c| c.instret).sum() }
    /// Turn the block JIT on (one code cache shared by all cores).
    pub fn enable_jit(&mut self) -> bool { self.cpus[self.cur].enable_jit() }
    pub fn now(&self) -> u64 { self.now.max(self.cpus[self.cur].now_ns()) }
    /// The earliest virtual time (ns) the machine needs to run again: now while a core is
    /// runnable, else the next timer or device deadline; None: nothing is scheduled. What a
    /// lock-step kernel is told as the node's `wake`.
    pub fn next_wake(&self) -> Option<u64> {
        if self.state.contains(&CoreState::Run) { return Some(self.now()); }
        self.next_deadline()
    }

    /// Wire the Ethernet port to something outside the machine (a lock-step kernel's link): the
    /// frames the guest sends wait in `soc.wire` (`take_wire_sent`), frames come in through
    /// `wire_receive`. Nothing answers on its own: no DHCP, no gateway.
    pub fn connect_wire(&mut self) {
        self.soc.net = None;
        self.soc.wire = Some(Vec::new());
    }
    /// The frames the guest sent on the wired port since the last call, each with its time (ns).
    pub fn take_wire_sent(&mut self) -> Vec<(u64, Vec<u8>)> {
        self.soc.wire.as_mut().map(std::mem::take).unwrap_or_default()
    }
    /// A frame from the wire (whole, without FCS) for the MAC, now. False: the port is not
    /// wired, the receiver is off, or its queue is full (the frame is lost, as on a real link).
    pub fn wire_receive(&mut self, frame: &[u8]) -> bool {
        let gem = &mut self.soc.pcie.rp1.gem;
        if self.soc.wire.is_none() || !gem.receiving() { return false; }
        let n = gem.rx_queue.len();
        sbc_net::net::enqueue_bounded(&mut gem.rx_queue, [frame.to_vec()]);
        let taken = gem.rx_queue.len() > n;
        self.soc.dirty = true;
        taken
    }
    /// Queue a byte for the debug UART; false (not taken) while its FIFO is full.
    pub fn serial_input(&mut self, b: u8) -> bool {
        if !self.soc.uart.rx_room() { return false; }
        self.soc.uart.push_rx(b);
        self.soc.dirty = true;
        true
    }
    pub fn serial_output(&self) -> &[u8] { &self.soc.uart.out }

    /// Plug the Ethernet port into sbc-net's virtual network (gateway, DHCP, DNS); `nat` also
    /// relays guest TCP/UDP to the host's network (native builds only).
    pub fn connect_network(&mut self, nat: bool, log: bool) {
        let mut net = sbc_net::net::VirtualNet::new(log);
        #[cfg(not(target_arch = "wasm32"))]
        if nat { net.nat = Some(sbc_net::nat::Nat::new(log)); }
        let _ = nat;
        self.soc.net = Some(net);
        self.soc.pcie.rp1.gem.trace = log;
    }

    /// Relay host TCP address `host` to the guest's TCP `guest_port` over Ethernet (QEMU's
    /// hostfwd); needs `connect_network` with NAT first.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn forward_tcp(&mut self, host: std::net::SocketAddr, guest_port: u16) -> Result<(), String> {
        let nat = self.soc.net.as_mut().and_then(|n| n.nat.as_mut()).ok_or("port forwarding needs --net nat")?;
        nat.add_forward(host, guest_port).map_err(|e| format!("{host}: {e}"))
    }

    /// Drive RP1 GPIO `n` (0..53) from outside; None lets it float to its pull.
    pub fn set_gpio(&mut self, n: usize, level: Option<bool>) -> Result<(), String> {
        if n >= rp1::gpio::NGPIO { return Err(format!("the RP1 has GPIO0..{}", rp1::gpio::NGPIO - 1)); }
        self.soc.pcie.rp1.gpio.set_input(n, level);
        self.soc.dirty = true;
        Ok(())
    }
    pub fn take_serial_output(&mut self) -> Vec<u8> { std::mem::take(&mut self.soc.uart.out) }

    /// Make this the Asimov 1's head computer (`asimov_head`): the HAT on the GPIO header (its
    /// button's pull-up, its lines watched), the PCM2900C codec on the second USB host's USB 2.0
    /// port in place of the tablet. Before the guest starts.
    pub fn wire_asimov_head(&mut self) {
        let rp1 = &mut self.soc.pcie.rp1;
        asimov_head::Hat::wire(&mut rp1.gpio);
        self.soc.hat = Some(asimov_head::Hat::new());
        rp1.usb[1].devs.audio = Some(emu_core::usb::Audio::pcm2900c());
        rp1.usb[1].attach(emu_core::usb::DevId::Audio);
        self.soc.dirty = true;
    }

    /// Plug a USB webcam (UVC) into the first USB host's USB 2.0 port, in place of the keyboard.
    pub fn attach_camera(&mut self, camera: emu_core::usb::Camera) {
        let u = &mut self.soc.pcie.rp1.usb[0];
        u.devs.camera = Some(camera);
        u.attach(emu_core::usb::DevId::Camera);
    }

    /// Plug a USB stick (bulk-only mass storage, a SCSI disk) backed by `disk` into the first USB
    /// host's second USB 2.0 port: Linux's `usb-storage` makes it `/dev/sda`. Before the guest
    /// starts.
    pub fn attach_usb_drive(&mut self, disk: Box<dyn emu_core::disk::Disk + Send>) {
        let u = &mut self.soc.pcie.rp1.usb[0];
        u.devs.storage = Some(emu_core::usb::Storage::new(disk));
        u.attach_at(1, emu_core::usb::DevId::Storage);
    }

    /// The HAT's button pressed or released (false: no HAT).
    pub fn press_button(&mut self, down: bool) -> bool {
        if self.soc.hat.is_none() { return false; }
        asimov_head::Hat::press(&mut self.soc.pcie.rp1.gpio, down);
        self.soc.dirty = true;
        true
    }

    /// What happened on the HAT's lines since the last call.
    pub fn take_hat_events(&mut self) -> Vec<asimov_head::HatEvent> {
        self.soc.hat.as_mut().map(|h| h.take_events()).unwrap_or_default()
    }

    /// The USB sound card (the PCM2900C), if one is plugged in.
    pub fn usb_audio(&mut self) -> Option<&mut emu_core::usb::Audio> {
        self.soc.pcie.rp1.usb.iter_mut().find_map(|u| u.devs.audio.as_mut())
    }

    /// 54 MHz counter ticks to ns, rounded up (27 ticks are 500 ns).
    fn ns_of_count(c: u64) -> u64 { (c / 27 * 500).saturating_add((c % 27 * 500).div_ceil(27)) }
    /// Move core `k`'s clock to `t` if it is behind (a sleeping core's time follows the machine).
    fn catch_up(&mut self, k: usize, t: u64) {
        let c = &mut self.cpus[k];
        if c.now_ns() < t { c.sys.time_base_ns = t; c.sys.time_base_instret = c.instret; }
    }
    /// Make core `k` the running one: it takes the shared JIT; the core that stops running
    /// loses its exclusive reservation.
    fn switch_to(&mut self, k: usize) {
        if k != self.cur {
            let (a, b) = (self.cur, k);
            let (lo, hi) = self.cpus.split_at_mut(a.max(b));
            let (pa, pb) = if a < b { (&mut lo[a], &mut hi[0]) } else { (&mut hi[0], &mut lo[b]) };
            pa.hand_jit_to(pb);
            pa.clear_exclusive();
            self.cur = k;
        }
        self.soc.cur = k;
        self.next_check = 0;
        // its turn starts at the round's start, maybe before times the others have already read
        // from the counter: it must not read the counter behind them
        arm_a64::sysreg::set_counter_floor(&mut self.cpus, k);
    }
    fn timer_deadlines(cpu: &Cpu) -> impl Iterator<Item = u64> + '_ {
        let s = &cpu.sys;
        [(s.ptimer, 0), (s.vtimer, s.cntvoff)].into_iter().filter(|(t, _)| t.ctl & 3 == 1).map(|(t, off)| Self::ns_of_count(t.cval.wrapping_add(off)))
    }
    /// The earliest deadline after `t` that core `c` must notice: its own timers and those of
    /// sleeping cores (cores waiting for their turn check their own).
    fn deadline_after(&self, t: u64, c: usize) -> Option<u64> {
        let mut d: Option<u64> = self.soc.next_event().filter(|&x| x > t);
        for (k, cpu) in self.cpus.iter().enumerate() {
            if self.state[k] == CoreState::Off || (k != c && self.state[k] == CoreState::Run) { continue; }
            for ns in Self::timer_deadlines(cpu) { if ns > t { d = Some(d.map_or(ns, |x| x.min(ns))); } }
        }
        d
    }
    /// The next timer deadline of any core that is on.
    fn next_deadline(&self) -> Option<u64> {
        self.cpus.iter().enumerate().filter(|(k, _)| self.state[*k] != CoreState::Off).flat_map(|(_, c)| Self::timer_deadlines(c)).chain(self.soc.next_event())
            // an expired timer whose interrupt is off wakes nobody: it must not stop time
            .filter(|&t| t > self.now).min()
    }
    fn update(&mut self) {
        let c = self.cur;
        let t = self.cpus[c].now_ns();
        if t > self.now { self.now = t; }
        let now = self.now;
        for k in 0..self.cpus.len() {
            if self.state[k] == CoreState::Off { continue; }
            if k != c && self.state[k] != CoreState::Run { self.catch_up(k, now); }
            let cpu = &mut self.cpus[k];
            cpu.refresh_counter();
            cpu.sys.timers_changed = false;
            let s = &cpu.sys;
            let (p, v) = (s.ptimer.firing(s.cnt), s.vtimer.firing(s.cnt.wrapping_sub(s.cntvoff)));
            self.soc.gic.set_ppi(k, 30, p);
            self.soc.gic.set_ppi(k, 27, v);
        }
        self.soc.service(now);
        self.soc.device_lines();
        for k in 0..self.cpus.len() {
            if self.state[k] == CoreState::Off { continue; }
            let irq = self.soc.gic.irq_out(k);
            self.cpus[k].set_irq(irq, false);
            if irq && matches!(self.state[k], CoreState::Wfi | CoreState::Wfe) {
                self.state[k] = CoreState::Run;
                self.round_end = self.round_end.min(t + quantum());
            }
        }
        self.soc.dirty = false;
        let horizon = t + 1_000_000;
        let due = self.deadline_after(t, c).unwrap_or(horizon).min(horizon);
        self.next_check = self.cpus[c].instret + (due - t);
    }
    /// Time moves to `t` while every core sleeps (the host waited or skipped ahead).
    pub fn idle_until(&mut self, t: u64) {
        if t > self.now { self.now = t; }
        let now = self.now;
        for k in 0..self.cpus.len() { if self.state[k] != CoreState::Off { self.catch_up(k, now); } }
        self.update();
    }
    /// Run until the cores have retired `budget` instructions between them. The cores take
    /// turns in rounds of 20 µs of virtual time (`SBC_QUANTUM` ns), all starting the round at
    /// the same time; a core that is alone runs without rounds until something wakes another.
    pub fn run(&mut self, budget: u64) -> Stop {
        let end = self.instret().saturating_add(budget);
        let mut total = self.instret();
        let mut steps = budget;
        let mut storm = 0u32;
        let stop = 'run: loop {
            if total >= end || steps == 0 { break Stop::Budget; }
            self.update();
            if self.now >= self.horizon { break Stop::Budget; }
            if self.state.contains(&CoreState::Run) { for s in self.state.iter_mut() { if *s == CoreState::Wfe { *s = CoreState::Run; } } }
            let runnable = (0..self.cpus.len()).filter(|&k| self.state[k] == CoreState::Run && self.breakpoints.may_run(k)).count();
            if runnable == 0 {
                let until = self.next_deadline().unwrap_or(self.now + 10_000_000).min(self.horizon);
                break Stop::Idle(until.max(self.now));
            }
            let round_start = self.now;
            self.round_end = if runnable == 1 { u64::MAX } else { round_start + quantum() };
            self.round_end = self.round_end.min(self.horizon);
            let (last, n) = (self.breakpoints.last_turn(self.cur), self.cpus.len());
            let watching = !self.cpus[0].watch.is_empty();
            for i in 0..n {
                let k = self.breakpoints.turn(i, last, n, watching);
                if self.state[k] != CoreState::Run || !self.breakpoints.may_run(k) { continue; }
                if let Some(stop) = self.slice(k, round_start, &mut total, end, &mut steps, &mut storm) { break 'run stop; }
                if total >= end || steps == 0 { break; }
            }
        };
        let t = self.cpus[self.cur].now_ns();
        if t > self.now { self.now = t; }
        stop
    }
    /// Run core `k` from `round_start` until the round ends, it sleeps, or the budget is used.
    fn slice(&mut self, k: usize, round_start: u64, total: &mut u64, end: u64, steps: &mut u64, storm: &mut u32) -> Option<Stop> {
        self.switch_to(k);
        self.catch_up(k, round_start);
        // what a debugger has set only changes between runs
        let (breaks, watches) = (!self.breakpoints.at.is_empty(), !self.cpus[k].watch.is_empty());
        loop {
            let t = self.cpus[k].now_ns();
            if t >= self.round_end || *total >= end || *steps == 0 { return None; }
            if breaks && self.breakpoints.hit(k, self.cpus[k].pc) { return Some(Stop::Breakpoint(k)); }
            *steps -= 1;
            if self.soc.dirty || self.cpus[k].sys.timers_changed || self.cpus[k].instret >= self.next_check { self.update(); }
            let cpu = &mut self.cpus[k];
            let i0 = cpu.instret;
            cpu.chain_until = i0.saturating_add(self.round_end - t).min(self.next_check).min(i0 + (end - *total));
            let r = cpu.step(&mut self.soc);
            *total += self.cpus[k].instret - i0;
            if watches { if let Some((a, kind)) = self.cpus[k].watch_hit.take() { if r.is_ok() { return Some(Stop::Watchpoint(k, a, kind)); } } }
            if let Some(op) = self.cpus[k].tlbi_bcast.take() {
                for (j, o) in self.cpus.iter_mut().enumerate() { if j != k { o.tlb_invalidate(op); } }
            }
            if let Some(op) = self.cpus[k].ic_bcast.take() {
                for (j, o) in self.cpus.iter_mut().enumerate() { if j != k { o.jit_invalidate(op); } }
            }
            match r {
                Ok(()) => *storm = 0,
                Err(Trap::Exception(..)) => {
                    self.exceptions += 1;
                    *storm += 1;
                    if *storm >= 1_000_000 {
                        let c = &self.cpus[k];
                        let e = c.el as usize;
                        return Some(Stop::ExceptionStorm { pc: c.pc, esr: c.esr[e], elr: c.elr[e], far: c.far[e], el: c.el });
                    }
                }
                Err(Trap::Interrupt(..)) => { self.irqs += 1; self.soc.dirty = true; }
                Err(Trap::Wait) => {
                    self.update();
                    if self.cpus[k].irq { continue; }
                    let others = (0..self.cpus.len()).any(|j| j != k && self.state[j] == CoreState::Run);
                    if self.cpus[k].last_wfe && others {
                        // waiting for another core (a lock, a flag): give the rest of the round away
                        if self.round_end != u64::MAX { let r = self.round_end; self.catch_up(k, r); }
                        return None;
                    }
                    self.state[k] = if self.cpus[k].last_wfe { CoreState::Wfe } else { CoreState::Wfi };
                    return None;
                }
                Err(Trap::HostCall(_)) => {
                    if let Some(s) = self.psci(k) { return Some(s); }
                    if self.state[k] != CoreState::Run { return None; }
                }
                Err(Trap::Unimplemented(pc, word)) => return Some(Stop::Unimplemented(pc, word)),
                Err(Trap::Brk(n)) => return Some(Stop::Brk(n)),
                Err(Trap::Hlt(n)) => return Some(Stop::Hlt(n)),
            }
        }
    }
    /// Whether a debugger has breakpoints or watchpoints set (the cores then run interpreted).
    pub fn debugging(&self) -> bool { !self.breakpoints.at.is_empty() || !self.cpus[0].watch.is_empty() || self.cpus.iter().any(|c| c.jit_off) }
    fn set_debugging(&mut self) {
        let on = !self.breakpoints.at.is_empty() || !self.cpus[0].watch.is_empty();
        for c in self.cpus.iter_mut() { c.jit_off = on; }
    }
    pub fn debug_breakpoint(&mut self, addr: u64, insert: bool) { self.breakpoints.set(addr, insert); self.set_debugging(); }
    /// Watch [addr, addr + len) for accesses of `kind` (1 write, 2 read, 3 either) on every core.
    pub fn debug_watch(&mut self, addr: u64, len: u64, kind: u8, insert: bool) {
        for c in self.cpus.iter_mut() { c.watch.retain(|&w| w != (addr, len, kind)); if insert { c.watch.push((addr, len, kind)); } }
        self.set_debugging();
    }
    /// Execute one instruction on core `k` (interpreter; a sleeping core is woken); a stop it
    /// causes, if any. `run` does it, giving the other cores no turn meanwhile.
    #[cold]
    pub fn debug_step(&mut self, k: usize) -> Option<Stop> {
        if self.state[k] == CoreState::Off { return None; }
        self.state[k] = CoreState::Run;
        let jit_off = std::mem::replace(&mut self.cpus[k].jit_off, true);
        let turn = self.breakpoints.last_turn(self.cur);
        self.breakpoints.begin_step(k, self.cpus[k].pc);
        let stop = self.run(1);
        self.breakpoints.end_step(k);
        self.breakpoints.keep_turn(turn);
        self.cpus[k].jit_off = jit_off;
        (!matches!(stop, Stop::Budget | Stop::Idle(_))).then_some(stop)
    }
    /// Guest RAM at virtual address `va` as core `k` sees it.
    pub fn debug_read(&mut self, k: usize, va: u64, len: usize) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let a = va.wrapping_add(out.len() as u64);
            let pa = self.cpus[k].debug_translate(&mut self.soc, a)? as usize;
            let n = (len - out.len()).min(0x1000 - (a & 0xfff) as usize);
            out.extend_from_slice(self.soc.ram.get(pa..pa.checked_add(n)?)?);
        }
        Some(out)
    }
    /// Write guest RAM at virtual address `va`; compiled code is dropped.
    pub fn debug_write(&mut self, k: usize, va: u64, data: &[u8]) -> bool {
        let mut done = 0;
        while done < data.len() {
            let a = va.wrapping_add(done as u64);
            let Some(pa) = self.cpus[k].debug_translate(&mut self.soc, a) else { return false };
            let n = (data.len() - done).min(0x1000 - (a & 0xfff) as usize);
            let Some(dst) = (pa as usize).checked_add(n).and_then(|e| self.soc.ram.get_mut(pa as usize..e)) else { return false };
            dst.copy_from_slice(&data[done..done + n]);
            done += n;
        }
        for c in self.cpus.iter_mut() { c.jit_invalidate(u64::MAX); }
        true
    }
    /// The core with MPIDR affinity `mpidr` (Aff1 = core, Aff0 = 0).
    fn target(&self, mpidr: u64) -> Option<usize> {
        let a = mpidr & 0xff_00ff_ffff;
        (0..self.cpus.len()).find(|&k| core_mpidr(k) & 0xff_00ff_ffff == a)
    }
    /// PSCI 1.1, as Trusted Firmware-A provides it on the Pi 5, called by core `k`.
    fn psci(&mut self, k: usize) -> Option<Stop> {
        const NOT_SUPPORTED: u64 = -1i64 as u64;
        const INVALID_PARAMETERS: u64 = -2i64 as u64;
        const ALREADY_ON: u64 = -4i64 as u64;
        let x = self.cpus[k].x;
        let supported = |f: u32| matches!(f, 0x8000_0000 | 0x8400_0000 | 0x8400_0002 | 0x8400_0003 | 0xc400_0003 | 0x8400_0004 | 0xc400_0004 | 0x8400_0006 | 0x8400_0008 | 0x8400_0009 | 0x8400_000a);
        let ret = match x[0] as u32 {
            0x8400_0000 => 0x10001,
            0x8400_0002 => { self.state[k] = CoreState::Off; self.cpus[k].set_irq(false, false); return None; }
            0x8400_0003 | 0xc400_0003 => match self.target(x[1]) {
                None => INVALID_PARAMETERS,
                Some(t) if self.state[t] != CoreState::Off => ALREADY_ON,
                Some(t) => { self.cpu_on(k, t, x[2], x[3]); 0 }
            },
            0x8400_0004 | 0xc400_0004 => match self.target(x[1]) { None => INVALID_PARAMETERS, Some(t) => (self.state[t] == CoreState::Off) as u64 },
            0x8400_0006 => 2,
            0x8400_0008 => return Some(Stop::PowerOff),
            0x8400_0009 => return Some(Stop::Reset),
            0x8400_000a => if supported(x[1] as u32) { 0 } else { NOT_SUPPORTED },
            // SMCCC_VERSION 1.1, other SMCCC services unsupported
            0x8000_0000 => 0x10001,
            _ => NOT_SUPPORTED,
        };
        self.cpus[k].x[0] = ret;
        None
    }
    /// Start core `t` at `entry` (MMU off, interrupts masked, x0 = `context`) in the caller's EL.
    fn cpu_on(&mut self, caller: usize, t: usize, entry: u64, context: u64) {
        let (el, now) = (self.cpus[caller].el, self.cpus[caller].now_ns());
        Self::reset_core(&mut self.cpus[t], t, el, entry, context, now);
        self.state[t] = CoreState::Run;
        self.round_end = self.round_end.min(now + quantum());
        self.soc.dirty = true;
    }
    /// Core `k` out of reset at `entry` (PSCI CPU_ON: MMU off, interrupts masked, x0 =
    /// `context`, in EL `el`): RAM, the retired count, the JIT and the shared compiled-pages
    /// map are kept.
    fn reset_core(c: &mut Cpu, k: usize, el: u8, entry: u64, context: u64, now: u64) {
        let mut f = Cpu::new();
        f.profile = CORTEX_A76;
        f.sys.cntfrq = CNTFRQ;
        f.sys.mpidr = core_mpidr(k);
        f.firmware_calls_to_host = true;
        f.ram = c.ram;
        f.ram_len = c.ram_len;
        f.take_code_pages_from(c);
        f.instret = c.instret;
        f.sys.time_base_ns = now;
        f.sys.time_base_instret = c.instret;
        f.el = el;
        f.spsel = true;
        f.daif = 0xf << 6;
        f.pc = entry;
        f.x[0] = context;
        f.sys.cpacr_el1 = 3 << 20;
        f.jit_off = c.jit_off;
        f.watch = c.watch.clone();
        f.crypto = c.crypto;
        f.wall_clock = c.wall_clock;
        let mut old = std::mem::replace(c, f);
        old.hand_jit_to(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A core at `code` (EL1, MMU off) with nothing else running.
    fn one_core(code: &[u32]) -> Machine {
        let mut m = Machine::new(256 << 20, 1).unwrap();
        for (k, w) in code.iter().enumerate() { m.soc.ram[0x10000 + 4 * k..][..4].copy_from_slice(&w.to_le_bytes()); }
        (m.cpus[0].el, m.cpus[0].pc) = (1, 0x10000);
        m.state[0] = CoreState::Run;
        m
    }

    /// A lock-step kernel's horizon: a busy guest stops there (not a run slice later), an idle
    /// one is not skipped past it.
    #[test]
    fn the_machine_does_not_run_past_its_horizon() {
        let mut m = one_core(&[0x1400_0000]); // b .
        m.horizon = 2_000_000;
        assert!(matches!(m.run(100_000_000), Stop::Budget));
        assert!((2_000_000..2_100_000).contains(&m.now()), "stopped at {}", m.now());
        assert_eq!(m.next_wake(), Some(m.now()), "a busy core wants to run on");
        let t = m.now();
        assert!(matches!(m.run(1_000_000), Stop::Budget));
        assert_eq!(m.now(), t, "at the horizon: no further");
        let mut m = one_core(&[0xd503_207f, 0x1400_0000]); // wfi; b .
        m.horizon = 3_000_000;
        match m.run(1_000_000) {
            Stop::Idle(until) => assert!(until <= 3_000_000, "idle until {until}"),
            other => panic!("{other:?}"),
        }
    }

    /// `--net lockstep`: what the guest sends waits with its time; a frame from the wire goes
    /// to the MAC only while its receiver is on.
    #[test]
    fn a_wired_port_keeps_sent_frames_with_their_time() {
        let mut m = Machine::new(256 << 20, 1).unwrap();
        m.connect_wire();
        assert!(!m.wire_receive(&[0; 60]), "the receiver is off");
        m.soc.pcie.rp1.gem.tx_out.push(vec![1; 60]);
        m.soc.service(7_000);
        assert_eq!(m.take_wire_sent(), vec![(7_000, vec![1; 60])]);
        assert!(m.take_wire_sent().is_empty());
        let mut n = Machine::new(256 << 20, 1).unwrap();
        n.soc.pcie.rp1.gem.tx_out.push(vec![1; 60]);
        n.soc.service(7_000);
        assert!(n.take_wire_sent().is_empty() && !n.wire_receive(&[2; 60]));
    }

    /// `--usb-drive`: the stick goes into the first USB host's second USB 2.0 port, next to the
    /// keyboard (or the camera that replaces it); the second host keeps its own device.
    #[test]
    fn a_usb_drive_plugs_in_next_to_the_keyboard() {
        use emu_core::usb::DevId;
        let mut m = Machine::new(256 << 20, 1).unwrap();
        m.attach_usb_drive(Box::new(emu_core::disk::MemDisk::new(64)));
        let usb = &m.soc.pcie.rp1.usb;
        assert_eq!(usb[0].xhci.attached(), vec![DevId::Keyboard, DevId::Storage]);
        assert_eq!(usb[1].xhci.attached(), vec![DevId::Tablet]);
        assert_eq!(usb[0].devs.storage.as_ref().map(|s| s.disk.sectors()), Some(64));
        m.wire_asimov_head();
        m.attach_camera(emu_core::usb::Camera::new());
        let usb = &m.soc.pcie.rp1.usb;
        assert_eq!(usb[0].xhci.attached(), vec![DevId::Camera, DevId::Storage]);
        assert_eq!(usb[1].xhci.attached(), vec![DevId::Audio]);
    }

    #[test]
    fn the_cores_are_a76s_with_a_memory_mapped_gic() {
        let m = Machine::new(256 << 20, 4).unwrap();
        for (k, c) in m.cpus.iter().enumerate() {
            assert_eq!(c.profile.midr, 0x414f_d0b1, "Cortex-A76 r4p1");
            assert!(!c.profile.gic_sysregs, "GIC-400: no GICv3 system registers");
            assert_eq!(c.sys.mpidr, 0x0100_0000 | (k as u64) << 8);
            assert_eq!(c.sys.cntfrq, 54_000_000);
        }
        assert_eq!(m.state, [CoreState::Run, CoreState::Off, CoreState::Off, CoreState::Off]);
        assert!(Machine::new(256 << 20, 5).is_err());
        assert!(Machine::new(128 << 20, 1).is_err());
    }

    #[test]
    fn ticks_of_the_54_mhz_counter_round_up_to_ns() {
        assert_eq!(Machine::ns_of_count(0), 0);
        assert_eq!(Machine::ns_of_count(27), 500);
        assert_eq!(Machine::ns_of_count(1), 19);
        assert_eq!(Machine::ns_of_count(54_000_000), 1_000_000_000);
    }

    /// The PL011 at uart10's address: a byte written comes out, a byte queued is read back and
    /// raises SPI 121 through the GIC-400 to the core.
    #[test]
    fn uart10_reaches_the_console_and_interrupts_through_the_gic() {
        let mut m = Machine::new(256 << 20, 1).unwrap();
        m.soc.write32(UART10, b'P' as u32).unwrap();
        assert_eq!(m.serial_output(), b"P");
        // GIC: distributor and CPU interface on, SPI 121 enabled at priority 0xa0 to CPU 0
        m.soc.write32(GICD, 1).unwrap();
        m.soc.write32(GICC, 1).unwrap();
        m.soc.write32(GICC + 4, 0xf0).unwrap();
        m.soc.write32(GICD + 0x100 + (UART10_IRQ as u64 / 32) * 4, 1 << (UART10_IRQ % 32)).unwrap();
        m.soc.write8(GICD + 0x400 + UART10_IRQ as u64, 0xa0).unwrap();
        m.soc.write8(GICD + 0x800 + UART10_IRQ as u64, 1).unwrap();
        // the UART's receive interrupt unmasked
        m.soc.write32(UART10 + 0x38, 1 << 4).unwrap();
        assert!(m.serial_input(b'5'));
        m.update();
        assert!(m.cpus[0].irq, "the UART's line reaches core 0");
        assert_eq!(m.soc.read32(GICC + 0xc).unwrap(), UART10_IRQ as u32, "acknowledged as SPI 121");
        assert_eq!(m.soc.read32(UART10).unwrap(), b'5' as u32);
        assert_eq!(m.soc.read32(GICD + 0x4).unwrap() & 0x1f, 9, "320 interrupt lines");
    }

    #[test]
    fn unmodelled_peripherals_read_as_zero_and_ram_ends_where_it_ends() {
        let mut m = Machine::new(256 << 20, 1).unwrap();
        assert_eq!(m.soc.read32(SOC + 0x7d50_8500).unwrap(), 0);
        assert_eq!(m.soc.unknown, [SOC + 0x7d50_8000]);
        assert!(m.soc.read32(256 << 20).is_err(), "past RAM, below the peripherals: no device");
        assert!(m.soc.read32(0x10_8000_0000).is_err(), "past the window");
    }

    /// PSCI CPU_ON by MPIDR (Aff1 = core): the core starts at the entry point with x0 = context;
    /// AFFINITY_INFO reports it on; a second CPU_ON is ALREADY_ON.
    #[test]
    fn psci_starts_the_secondaries_by_their_aff1() {
        let mut m = Machine::new(256 << 20, 4).unwrap();
        m.cpus[0].el = 1;
        m.cpus[0].x[..4].copy_from_slice(&[0xc400_0003, 0x200, 0x8_0000, 0x1234]);
        assert!(m.psci(0).is_none());
        assert_eq!(m.cpus[0].x[0], 0);
        assert_eq!(m.state[2], CoreState::Run);
        assert_eq!((m.cpus[2].pc, m.cpus[2].x[0], m.cpus[2].el), (0x8_0000, 0x1234, 1));
        m.cpus[0].x[..2].copy_from_slice(&[0xc400_0004, 0x200]);
        m.psci(0);
        assert_eq!(m.cpus[0].x[0], 0, "on");
        m.cpus[0].x[..4].copy_from_slice(&[0xc400_0003, 0x200, 0x8_0000, 0]);
        m.psci(0);
        assert_eq!(m.cpus[0].x[0], -4i64 as u64, "ALREADY_ON");
        m.cpus[0].x[..4].copy_from_slice(&[0xc400_0003, 0x2, 0x8_0000, 0]);
        m.psci(0);
        assert_eq!(m.cpus[0].x[0], -2i64 as u64, "Aff0 2 is no core here");
    }
}
