//! The Pi 5 machine: up to four Cortex-A76 cores, their bus, virtual time and devices.
//!
//! Virtual time: one retired instruction = 1 ns, as on the Pi 4. The generic counter runs at
//! 54 MHz (the firmware's CNTFRQ, the Pi 4's too). A core in `wfi` skips to the next timer
//! deadline. The scheduling (cores in turns on one thread, or a thread per core with
//! `--threads multi`) and the PSCI firmware are the Pi 4's (`bcm2711/src/machine.rs`).
//!
//! RAM is contiguous from physical 0 (2, 4 or 8 GiB); the SoC's peripherals are above 64 GiB:
//! the stock device tree's `soc@107c000000` maps its child addresses 0..0x8000_0000 to
//! 0x10_0000_0000. The blocks the BCM2712 shares with the BCM2711 are the `bcm2711` crate's
//! models at this SoC's addresses and interrupt numbers: the GIC-400 (with the BCM2712's 320
//! interrupt IDs), the mailbox (firmware properties), the SD host (as `brcm,bcm2712-sdhci`),
//! the system timer, the PM watchdog, the RNG200; the debug UART is the shared PL011.
//! `pcie2` (`crate::pcie`, its registers at 0x10_0012_0000) has the RP1 (`crate::rp1`) on its
//! bus 1; the CPU reaches PCI memory at 0x1f_0000_0000 (the RP1's BARs), and the RP1's
//! MSI-X messages go to MIP0 (0x10_0013_0000), which raises GIC SPIs 160..223. The RP1's
//! Ethernet is connected to sbc-net's virtual network (`connect_network`), its USB hosts carry
//! the emulated keyboard and tablet, its GPIO lines can be driven from outside (`set_gpio`).
//! `sdio2` carries the CYW43455's Wi-Fi (the Pi 4's model, `bcm2711::wifi`), powered by the
//! main GPIO bank's WL_ON line; its access point's network is an isolated sbc-net network.
//! Only what `crate::fdt` leaves enabled in the stock tree is modelled; the rest of the
//! peripheral window reads as zero and is logged once.
use crate::pcie::{self, mip::Mip, Pcie};
use crate::periph::{BrcmstbGpio, L2Intc, Regs, Thermal};
use arm_a64::{Cpu, CpuProfile};
use bcm2711::gic::Gic;
use bcm2711::mailbox::Mailbox;
use bcm2711::periph::{Pm, Rng200, SysTimer};
use bcm2711::sdhci::Sdhci;
use emu_core::{Bus, Core, Fault, Trap};
use peripherals::pl011::Pl011;

pub const CNTFRQ: u64 = 54_000_000;
/// The SoC bus (`soc@107c000000`): its child address 0 is this CPU address.
pub const SOC: u64 = 0x10_0000_0000;
/// The end of the SoC bus window (2 GiB)
pub const SOC_END: u64 = SOC + 0x8000_0000;
/// `sdio1`, the SD card's host (`brcm,bcm2712-sdhci`): the SDHCI registers (0x260 bytes with
/// the command-queue engine's at +0x200), its `cfg` registers at +0x400
pub const SDIO1: u64 = SOC + 0xfff000;
pub const SDIO1_CFG: u64 = SOC + 0xfff400;
pub const SYSTIMER: u64 = SOC + 0x7c00_3000;
pub const MBOX: u64 = SOC + 0x7c01_3880;
/// `uart10`, the debug UART (the 3-pin header between the HDMI ports): `serial10`, ttyAMA10
pub const UART10: u64 = SOC + 0x7d00_1000;
pub const PM: u64 = SOC + 0x7d20_0000;
pub const RNG: u64 = SOC + 0x7d20_8000;
pub const PINCTRL: u64 = SOC + 0x7d50_4100;
pub const PINCTRL_AON: u64 = SOC + 0x7d51_0700;
/// `gio_aon`, the always-on GPIO bank: SD card detect, SD power and I/O voltage, the status LED
pub const GIO_AON: u64 = SOC + 0x7d51_7c00;
/// `gio`, the main GPIO bank (32 and 4 lines): WL_ON, BT_ON, the power button
pub const GIO: u64 = SOC + 0x7d50_8500;
/// `main_irq`, the L2 interrupt controller `gio` interrupts through (its input 0)
pub const MAIN_IRQ: u64 = SOC + 0x7d50_8400;
/// `sdio2`, the SD host wired to the CYW43455's SDIO (Wi-Fi): the same block as `sdio1`
pub const SDIO2: u64 = SOC + 0x110_0000;
pub const SDIO2_CFG: u64 = SOC + 0x110_0400;
/// the AVS monitor (its temperature register for `brcm,bcm2711-thermal`)
pub const AVS: u64 = SOC + 0x7d54_2000;
pub const GICD: u64 = SOC + 0x7fff_9000;
/// `pcie2`'s registers (`/axi/pcie@1000120000`) and MIP0's (`/axi/msi-controller@1000130000`)
pub const PCIE2: u64 = pcie::BASE;
pub const PCIE2_END: u64 = pcie::BASE + pcie::SIZE;
pub const MIP0: u64 = pcie::mip::BASE;
pub const MIP0_END: u64 = pcie::mip::BASE + pcie::mip::SIZE;
pub const GICC: u64 = SOC + 0x7fff_a000;
const PPI_VTIMER: usize = 27;
const PPI_PTIMER: usize = 30;
/// SPIs from the stock device tree (GIC ID = 32 + the tree's number)
const SPI_MBOX: usize = 32 + 0x21;
const SPI_SYSTIMER: usize = 32 + 0x40;
const SPI_UART10: usize = 32 + 0x79;
const SPI_SDIO1: usize = 32 + 0x111;
const SPI_SDIO2: usize = 32 + 0x112;
const SPI_MAIN_IRQ: usize = 32 + 0xf4;
/// the interrupt IDs of the BCM2712's GIC-400: the tree's highest SPI is 0x114 (ID 308), so
/// 320 (the next multiple of 32; the chip's own GICD_TYPER value is not documented)
pub const GIC_LINES: usize = 320;
/// lines of the always-on GPIO bank (`gpio-line-names` of `gio_aon`)
pub const AON_SD_IOVDD_SEL: usize = 3;
pub const AON_SD_PWR_ON: usize = 4;
pub const AON_SD_CDET_N: usize = 5;
/// lines of the main GPIO bank (`gpio-line-names` of `gio`): the CYW43455's power enables
pub const GIO_WL_ON: usize = 28;
pub const GIO_BT_ON: usize = 29;

pub struct Soc {
    pub ram: Vec<u8>,
    /// the core whose access is on the bus (banked GIC registers)
    pub cur: usize,
    pub gic: Gic,
    /// the debug UART (ttyAMA10)
    pub uart: Pl011,
    pub mbox: Mailbox,
    /// the SD card's host
    pub sd: Sdhci,
    /// its `cfg` registers and its command-queue engine's (host + 0x100..0x260)
    pub sd_cfg: Regs,
    pub sd_cqe: Regs,
    pub gio_aon: BrcmstbGpio,
    /// `sdio2` with the CYW43455 on it (`bcm2711::wifi::Cyw43455`), its `cfg` and command-queue
    /// registers
    pub wifi: Sdhci,
    pub wifi_cfg: Regs,
    pub wifi_cqe: Regs,
    /// the main GPIO bank and its L2 interrupt controller
    pub gio: BrcmstbGpio,
    pub main_irq: L2Intc,
    /// WL_ON as last seen: the chip is powered while it is high
    pub wl_on: bool,
    /// the chip's host-interface trace (`--trace-wifi`), kept over a power cycle
    pub wifi_trace: bool,
    /// the Wi-Fi access point's network (`Machine::connect_network`): isolated, as on the Pi 4
    /// (DHCP, DNS, the gateway; no NAT)
    pub wifi_net: Option<sbc_net::net::VirtualNet>,
    pub pinctrl: Regs,
    pub pinctrl_aon: Regs,
    pub rng: Rng200,
    pub pm: Pm,
    pub systimer: SysTimer,
    pub thermal: Thermal,
    /// `pcie2` and the RP1 behind it (Ethernet, USB, GPIO)
    pub pcie: Pcie,
    /// MIP0, the MSI controller the RP1's interrupts go through
    pub mip: Mip,
    /// the virtual network behind the RP1's Ethernet port (`Machine::connect_network`)
    pub net: Option<sbc_net::net::VirtualNet>,
    /// the Ethernet port wired to something outside the machine (a lock-step kernel's link,
    /// `Machine::connect_wire`) instead of `net`: the frames the guest sent, each with its time
    /// (ns), until the host takes them
    pub wire: Option<Vec<(u64, Vec<u8>)>>,
    /// when the network is next polled (ns)
    pub next_net_poll: u64,
    pub unknown: Vec<u64>,
    /// a device register was touched: interrupt lines must be re-derived
    pub dirty: bool,
    /// the Asimov 1 head's HAT on the GPIO header (`--board asimov-head`, `Machine::wire_asimov_head`)
    pub hat: Option<crate::asimov_head::Hat>,
}

impl Soc {
    pub(crate) fn mmio_read(&mut self, a: u64) -> Result<u32, Fault> {
        self.dirty = true;
        Ok(match a {
            UART10..=0x10_7d00_11ff => self.uart.read(a - UART10),
            MBOX..=0x10_7c01_38bf => self.mbox.read(a - MBOX),
            // the standard SDHCI registers, then the command-queue engine's
            SDIO1..=0x10_00ff_f0ff => self.sd.read(a - SDIO1),
            0x10_00ff_f100..=0x10_00ff_f25f => self.sd_cqe.read(a - SDIO1 - 0x100),
            SDIO1_CFG..=0x10_00ff_f5ff => self.sd_cfg.read(a - SDIO1_CFG),
            GIO_AON..=0x10_7d51_7c3f => self.gio_aon.read(a - GIO_AON),
            SDIO2..=0x10_0110_00ff => self.wifi.read(a - SDIO2),
            0x10_0110_0100..=0x10_0110_025f => self.wifi_cqe.read(a - SDIO2 - 0x100),
            SDIO2_CFG..=0x10_0110_05ff => self.wifi_cfg.read(a - SDIO2_CFG),
            GIO..=0x10_7d50_853f => self.gio.read(a - GIO),
            MAIN_IRQ..=0x10_7d50_840f => self.main_irq.read(a - MAIN_IRQ),
            PINCTRL..=0x10_7d50_412f => self.pinctrl.read(a - PINCTRL),
            PINCTRL_AON..=0x10_7d51_071f => self.pinctrl_aon.read(a - PINCTRL_AON),
            RNG..=0x10_7d20_8027 => self.rng.read(a - RNG),
            PM..=0x10_7d20_0307 => self.pm.read(a - PM),
            SYSTIMER..=0x10_7c00_301b => self.systimer.read(a - SYSTIMER),
            AVS..=0x10_7d54_2eff => self.thermal.read(a - AVS),
            GICD..=0x10_7fff_9fff => self.gic.dist_read(self.cur, a - GICD),
            GICC..=0x10_7fff_bfff => self.gic.cpu_read(self.cur, a - GICC),
            PCIE2..PCIE2_END => self.pcie.read(a - PCIE2),
            MIP0..MIP0_END => self.mip.read(a - MIP0),
            SOC..SOC_END => { self.note(a); 0 }
            // PCI memory behind pcie2's outbound window (the RP1's BARs)
            _ => match Pcie::window(a) {
                Some(p) => self.pcie.mem_read(p),
                None => return Err(Fault::Unmapped),
            },
        })
    }

    /// `size`-byte write of `v` at `a` (unshifted value, any alignment within the word).
    fn mmio_write(&mut self, a: u64, v: u32, size: u32) -> Result<(), Fault> {
        self.dirty = true;
        if (SDIO1..=0x10_00ff_f0ff).contains(&a) { self.sd.write(a - SDIO1, v, size, &mut self.ram); return Ok(()); }
        if (0x10_00ff_f100..=0x10_00ff_f25f).contains(&a) { self.sd_cqe.write(a - SDIO1 - 0x100, v, size); return Ok(()); }
        if (SDIO1_CFG..=0x10_00ff_f5ff).contains(&a) { self.sd_cfg.write(a - SDIO1_CFG, v, size); return Ok(()); }
        if (SDIO2..=0x10_0110_00ff).contains(&a) { self.wifi.write(a - SDIO2, v, size, &mut self.ram); return Ok(()); }
        if (0x10_0110_0100..=0x10_0110_025f).contains(&a) { self.wifi_cqe.write(a - SDIO2 - 0x100, v, size); return Ok(()); }
        if (SDIO2_CFG..=0x10_0110_05ff).contains(&a) { self.wifi_cfg.write(a - SDIO2_CFG, v, size); return Ok(()); }
        if (PCIE2..PCIE2_END).contains(&a) { self.pcie.write(a - PCIE2, v, size); return Ok(()); }
        if let Some(p) = Pcie::window(a) { self.pcie.mem_write(p, v, size, &mut self.ram); return Ok(()); }
        if (GICD..=0x10_7fff_9fff).contains(&a) && size < 4 {
            // byte-accessible registers (priorities, targets): read-modify-write of the word
            let (o, sh) = ((a - GICD) & !3, 8 * (a & 3));
            let mask = if size == 1 { 0xffu32 } else { 0xffff };
            let v = if (0x400..0xc00).contains(&o) { (self.gic.dist_read(self.cur, o) & !(mask << sh)) | ((v & mask) << sh) } else { (v & mask) << sh };
            self.gic.dist_write(self.cur, o, v);
            return Ok(());
        }
        let a = a & !3;
        match a {
            UART10..=0x10_7d00_11ff => self.uart.write(a - UART10, v),
            MBOX..=0x10_7c01_38bf => self.mbox.write(a - MBOX, v, &mut self.ram),
            GIO_AON..=0x10_7d51_7c3f => self.gio_aon.write(a - GIO_AON, v),
            GIO..=0x10_7d50_853f => self.gio.write(a - GIO, v),
            MAIN_IRQ..=0x10_7d50_840f => self.main_irq.write(a - MAIN_IRQ, v),
            PINCTRL..=0x10_7d50_412f => self.pinctrl.write(a - PINCTRL, v, 4),
            PINCTRL_AON..=0x10_7d51_071f => self.pinctrl_aon.write(a - PINCTRL_AON, v, 4),
            RNG..=0x10_7d20_8027 => self.rng.write(a - RNG, v),
            PM..=0x10_7d20_0307 => self.pm.write(a - PM, v),
            SYSTIMER..=0x10_7c00_301b => self.systimer.write(a - SYSTIMER, v),
            AVS..=0x10_7d54_2eff => {}
            GICD..=0x10_7fff_9fff => self.gic.dist_write(self.cur, a - GICD, v),
            GICC..=0x10_7fff_bfff => self.gic.cpu_write(self.cur, a - GICC, v),
            MIP0..MIP0_END => { if let Some(irq) = self.mip.write(a - MIP0, v) { self.gic.pulse(irq); } }
            SOC..SOC_END => self.note(a),
            _ => return Err(Fault::Unmapped),
        }
        Ok(())
    }

    /// Device interrupt lines into the GIC at virtual time `now` (ns).
    pub(crate) fn device_lines(&mut self, now: u64) {
        let u = self.uart.irq();
        self.gic.set_level(SPI_UART10, u);
        let sd = self.sd.irq();
        self.gic.set_level(SPI_SDIO1, sd);
        self.wifi_power();
        let w = self.wifi.irq();
        self.gic.set_level(SPI_SDIO2, w);
        let g = self.gio.irq();
        self.main_irq.set_input(0, g);
        let l2 = self.main_irq.irq();
        self.gic.set_level(SPI_MAIN_IRQ, l2);
        let mb = self.mbox.irq();
        self.gic.set_level(SPI_MBOX, mb);
        self.pm.now = now;
        self.systimer.set_now(now);
        for k in 0..4 { let l = self.systimer.irq(k); self.gic.set_level(SPI_SYSTIMER + k, l); }
        self.rp1_messages();
        // the HAT watches its lines after every device access (each GPIO register write is one),
        // so a toggled buzzer's edges are all seen, with one thread or a thread per core
        if let Some(h) = self.hat.as_mut() { h.observe(now, &self.pcie.rp1.gpio); }
        self.dirty = false;
    }

    /// WL_ON (`gio` 28, the `wl-on-reg` regulator the SD host's driver switches as the card's
    /// vmmc): taken low, the chip loses power; raised again, it is a fresh chip, as after
    /// power-on (the driver downloads its firmware again). Reset on both edges, so nothing
    /// written to the unpowered chip survives.
    fn wifi_power(&mut self) {
        let on = self.gio.level(GIO_WL_ON);
        if self.wl_on != on {
            if let Some(c) = self.wifi.sdio.as_mut() {
                let mut fresh = bcm2711::wifi::Cyw43455::new();
                fresh.trace = self.wifi_trace;
                *c = Box::new(fresh);
            }
        }
        self.wl_on = on;
    }

    /// The RP1's interrupts: its MSI-X messages due now, written where the device tree's
    /// `dma-ranges` send them: MIP0's RAISE register (an edge on its GIC SPI), else RAM.
    fn rp1_messages(&mut self) {
        if !self.pcie.link_up() { return; }
        for (addr, data) in self.pcie.rp1.signal() {
            if let Some(o) = addr.checked_sub(pcie::MSI_PCI).filter(|&o| o < 0x1000) {
                if let Some(irq) = self.mip.write(o, data) { self.gic.pulse(irq); }
            } else if let Some(r) = addr.checked_sub(crate::rp1::gem::DMA_BASE).and_then(|o| usize::try_from(o).ok())
                .and_then(|o| self.ram.get_mut(o..o.checked_add(4)?))
            {
                // a message to RAM (no driver asks for that, but it is where it would go)
                r.copy_from_slice(&data.to_le_bytes());
            }
        }
    }

    /// Device work up to time `now` (ns): the RP1's Ethernet frames to and from the network
    /// (its timers: a poll every millisecond), the USB hosts' transfers.
    pub(crate) fn service(&mut self, now: u64) {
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
                if !rp1.gem.rx_queue.is_empty() { rp1.gem.deliver(&mut self.ram); self.dirty = true; }
            }
            None => match self.wire.as_mut() {
                Some(wire) => {
                    // sent now: the guest's start of transmission made the machine look at its devices
                    wire.extend(std::mem::take(&mut rp1.gem.tx_out).into_iter().map(|f| (now, f)));
                    if !rp1.gem.rx_queue.is_empty() {
                        rp1.gem.deliver(&mut self.ram);
                        self.dirty = true;
                        // a full ring is tried again a millisecond on, as with `net`
                        if now >= self.next_net_poll { self.next_net_poll = now.saturating_add(1_000_000); }
                    }
                }
                None => rp1.gem.tx_out.clear(),
            },
        }
        for u in rp1.usb.iter_mut() { u.tick(now, &mut self.ram); }
        // Wi-Fi: the associated interface's frames go to the access point's network
        if let (Some(card), Some(wnet)) = (self.wifi.sdio.as_mut(), self.wifi_net.as_mut()) {
            let now_us = now / 1000;
            let mut replies = Vec::new();
            for f in card.take_tx() { replies.extend(wnet.handle(&f, now_us)); }
            replies.extend(wnet.poll(now_us));
            // the Wi-Fi's own NAT (forwards in, under a live lock-step run): its host sockets are
            // looked at every millisecond, the schedule the Ethernet's NAT keeps, which it then lacks
            if wnet.nat.is_some() && self.net.is_none() && now >= self.next_net_poll {
                self.next_net_poll = now.saturating_add(1_000_000);
            }
            if !replies.is_empty() { self.dirty = true; }
            for r in replies { card.deliver(&r); }
        } else if let Some(card) = self.wifi.sdio.as_mut() {
            // no network behind the access points (--net none or lockstep): what the chip
            // sends goes nowhere, as the Ethernet port's frames
            card.take_tx();
        }
    }

    /// The next device deadline (the watchdog, the system timer's compares, the network's poll
    /// with NAT or frames waiting, also from a lock-step wire; USB).
    pub(crate) fn next_event(&self) -> Option<u64> {
        let rp1 = &self.pcie.rp1;
        let waiting = !rp1.gem.rx_queue.is_empty();
        let wifi_nat = self.net.is_none() && self.wifi_net.as_ref().is_some_and(|n| n.nat.is_some());
        let net = (self.net.as_ref().is_some_and(|n| n.nat.is_some() || waiting) || (self.wire.is_some() && waiting) || wifi_nat).then_some(self.next_net_poll);
        // a tone on the HAT's buzzer ends after a silence: time must stop there to say so
        let tone = self.hat.as_ref().and_then(|h| h.buzzer.deadline());
        [self.pm.next_event(), self.systimer.next_event(), net, rp1.usb[0].next_event(), rp1.usb[1].next_event(), tone].into_iter().flatten().min()
    }

    fn note(&mut self, a: u64) {
        let page = a & !0xfff;
        if !self.unknown.contains(&page) {
            self.unknown.push(page);
            eprintln!("[sbc-emu] unmodelled peripheral access at {a:#x}");
        }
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

pub use emu_core::Stop;

/// What a core is doing between rounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreState {
    /// powered off (PSCI CPU_OFF, or a secondary never started)
    Off,
    Run,
    /// `wfi`: asleep until its interrupt line rises
    Wfi,
    /// `wfe` with no other core running: asleep until another core runs or time is skipped
    Wfe,
}

/// Virtual time each core runs per round while several cores are runnable (ns = instructions);
/// `SBC_QUANTUM` overrides it (experiments).
fn quantum() -> u64 {
    static Q: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *Q.get_or_init(|| std::env::var("SBC_QUANTUM").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000))
}

/// Counter ticks to the first virtual ns at which the 54 MHz counter reaches them.
pub(crate) fn ns_of_count(c: u64) -> u64 { (c / 27 * 500) + (c % 27 * 500).div_ceil(27) }

/// The earliest enabled timer deadline of a core (ns).
pub(crate) fn timer_deadline(cpu: &Cpu) -> Option<u64> {
    let s = &cpu.sys;
    [(s.vtimer, s.cntvoff), (s.ptimer, 0)].iter().filter(|(t, _)| t.ctl & 3 == 1).map(|(t, off)| ns_of_count(t.cval.wrapping_add(*off))).min()
}

pub struct Machine {
    pub cpus: Vec<Cpu>,
    pub state: Vec<CoreState>,
    pub soc: Soc,
    /// the board revision code the firmware reports (by the RAM size: `crate::revision`)
    pub revision: u32,
    /// virtual time in ns: the latest time any core or device has seen
    pub now: u64,
    pub exceptions: u64,
    pub irqs: u64,
    /// the core running now (or last): it holds the shared JIT
    cur: usize,
    /// instruction count of the current core at which interrupt lines must be re-evaluated
    next_check: u64,
    /// virtual time at which the current round ends (u64::MAX: one core runs alone)
    round_end: u64,
    /// virtual time (ns) `run` does not go past: a lock-step kernel's next input or step end
    /// (u64::MAX: none; one host thread only, as lock-step runs are)
    pub horizon: u64,
    /// a debugger's breakpoints (interpreter only, see `set_debugging`)
    pub breakpoints: emu_core::debug::Breakpoints,
    /// the deadline of the last idle stop (`idle_until` wakes sleeping cores there, not before)
    idle_target: u64,
    /// run the cores on their own host threads (faster with several busy cores, not repeatable);
    /// false: one thread, cores in turns, deterministic
    pub multi: bool,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) mt: Option<crate::mt::Mt>,
}

impl Machine {
    /// A Pi 5 with `ram` bytes of RAM (2, 4 or 8 GiB on the board; any size from 64 MiB for
    /// tests) and `ncpu` Cortex-A76 cores (the board has 4); only core 0 starts.
    pub fn new(ram: usize, ncpu: usize) -> Self {
        let ncpu = ncpu.clamp(1, 4);
        // no framebuffer: the firmware's is not modelled (the tree's `fb` node is off)
        let mut mbox = Mailbox::new(0, 0, 1024, 768);
        let revision = crate::revision(ram as u64);
        mbox.revision = revision;
        // the firmware clocks Linux may ask for: the ARM cores (one operating point, the
        // board's 2.4 GHz) and the core clock
        mbox.clocks = &[3, 4];
        mbox.rates[3] = crate::ARM_HZ;
        let mut gio_aon = BrcmstbGpio::new(2);
        // no card until one is attached (`attach_sd`): the card-detect switch is open (high)
        gio_aon.set_input(AON_SD_CDET_N, true);
        // the main bank: 32 and 4 lines; WL_ON and BT_ON are pulled low (the chip off) until
        // their drivers drive them
        let mut gio = BrcmstbGpio::new(2);
        gio.set_input(GIO_WL_ON, false);
        gio.set_input(GIO_BT_ON, false);
        let mut wifi = Sdhci::new(None);
        wifi.sdio = Some(Box::new(bcm2711::wifi::Cyw43455::new()));
        let soc = Soc {
            ram: vec![0; ram], cur: 0, gic: Gic::with_lines(ncpu, GIC_LINES), uart: Pl011::new(), mbox,
            sd: Sdhci::new(None), sd_cfg: Regs::new(0x200), sd_cqe: Regs::new(0x160), gio_aon,
            wifi, wifi_cfg: Regs::new(0x200), wifi_cqe: Regs::new(0x160), gio, main_irq: L2Intc::default(), wl_on: false, wifi_trace: false, wifi_net: None,
            pinctrl: Regs::new(0x30), pinctrl_aon: Regs::new(0x20), rng: Rng200::new(), pm: Pm::new(), systimer: SysTimer::new(),
            thermal: Thermal { temp_mc: 45_000 }, pcie: Pcie::new(), mip: Mip::default(), net: None, wire: None, next_net_poll: 0, unknown: Vec::new(), dirty: true, hat: None,
        };
        let mut m = Machine { cpus: Vec::new(), state: vec![CoreState::Off; ncpu], soc, revision, now: 0, exceptions: 0, irqs: 0, cur: 0, next_check: 0,
                              round_end: u64::MAX, horizon: u64::MAX, breakpoints: Default::default(), idle_target: 0, multi: false,
                              #[cfg(not(target_arch = "wasm32"))] mt: None };
        for k in 0..ncpu { let c = m.fresh_cpu(k); m.cpus.push(c); }
        m.state[0] = CoreState::Run;
        m
    }

    /// The SD hosts' and the Wi-Fi chip's traces (`--trace-sdio`, `--trace-wifi`).
    pub fn trace_wifi(&mut self, sdio: bool, wifi: bool) {
        self.soc.wifi.trace = sdio;
        self.soc.wifi_trace = wifi;
        if let Some(c) = self.soc.wifi.sdio.as_mut() { c.set_trace(wifi); }
    }

    /// Put an SD card into the slot: the SD host has it and the card-detect line (`gio_aon` 5,
    /// active low) says so.
    pub fn attach_sd(&mut self, disk: Box<dyn bcm2711::sdhci::Disk>) {
        let trace = self.soc.sd.trace;
        self.soc.sd = Sdhci::new(Some(disk));
        self.soc.sd.trace = trace;
        self.soc.gio_aon.set_input(AON_SD_CDET_N, false);
    }

    fn fresh_cpu(&mut self, k: usize) -> Cpu {
        let mut cpu = Cpu::new();
        cpu.profile = CpuProfile::CORTEX_A76_GIC400;
        cpu.sys.cntfrq = CNTFRQ;
        // MPIDR: one cluster, Aff1 = core (the tree's `reg = <0x100>` for cpu@1), as the A76's
        // MT bit (24) says
        cpu.sys.mpidr = mpidr(k);
        cpu.firmware_calls_to_host = true;
        cpu.ram = self.soc.ram.as_mut_ptr();
        cpu.ram_len = self.soc.ram.len() as u64;
        // one compiled-pages map for all cores (IC IVAU broadcasts only where code was compiled)
        cpu.code_pages = Some(match self.cpus.first().and_then(|c| c.code_pages.clone()) {
            Some(m) => m,
            None => Cpu::code_page_map(cpu.ram_len),
        });
        cpu
    }

    /// Core 0 (status displays; the boot core).
    pub fn cpu(&self) -> &Cpu { &self.cpus[0] }

    /// Instructions retired by all cores.
    pub fn instret(&self) -> u64 { self.cpus.iter().map(|c| c.instret).sum() }

    /// Turn the block JIT on (one code cache shared by all cores); returns whether it is active.
    pub fn enable_jit(&mut self) -> bool { self.cpus[self.cur].enable_jit() }
    pub fn disable_jit(&mut self) { for c in self.cpus.iter_mut() { c.jit = None; } }

    pub fn load(&mut self, addr: u64, data: &[u8]) {
        self.soc.ram[addr as usize..addr as usize + data.len()].copy_from_slice(data);
    }

    /// The debug UART's input; false if its FIFO is full.
    pub fn serial_input(&mut self, b: u8) -> bool {
        if !self.soc.uart.rx_room() { return false; }
        self.soc.uart.push_rx(b);
        self.soc.dirty = true;
        true
    }
    pub fn serial_output(&self) -> &[u8] { &self.soc.uart.out }
    pub fn take_serial_output(&mut self) -> Vec<u8> { std::mem::take(&mut self.soc.uart.out) }

    /// Plug the Ethernet port into sbc-net's virtual network (gateway, DHCP, DNS); `nat` also
    /// relays guest TCP/UDP to the host's network (native builds only).
    pub fn connect_network(&mut self, nat: bool, log: bool) {
        #[allow(unused_mut)]
        let mut net = sbc_net::net::VirtualNet::new(log);
        #[cfg(not(target_arch = "wasm32"))]
        if nat { net.nat = Some(sbc_net::nat::Nat::new(log)); }
        let _ = nat;
        self.soc.net = Some(net);
        self.soc.pcie.rp1.gem.trace = log;
        // the Wi-Fi access point's network (isolated: DHCP, DNS and local services)
        self.soc.wifi_net = Some(sbc_net::net::VirtualNet::new(log));
    }

    /// The Wi-Fi access points' network on its own, the Ethernet port left as it is (a lock-step
    /// kernel's wire): gateway, DHCP and DNS, and a NAT that carries only host connections in
    /// (`forward_tcp_wifi`); the guest opens nothing towards the host's network. For a live
    /// lock-step run (`--lockstep-live`), where the Wi-Fi is how the host reaches the guest.
    pub fn connect_wifi_network(&mut self, log: bool) {
        #[allow(unused_mut)]
        let mut net = sbc_net::net::VirtualNet::new(log);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut nat = sbc_net::nat::Nat::new(log);
            nat.outbound = false;
            net.nat = Some(nat);
        }
        self.soc.wifi_net = Some(net);
    }

    /// Relay connections to a bound host TCP `listener` to the guest's `guest_port` over the
    /// Wi-Fi (the address the access points' DHCP gave it); needs `connect_wifi_network` first.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn forward_tcp_wifi(&mut self, listener: std::net::TcpListener, guest_port: u16) -> Result<(), String> {
        let nat = self.soc.wifi_net.as_mut().and_then(|n| n.nat.as_mut()).ok_or("forwarding into the Wi-Fi needs its network (--lockstep-live)")?;
        nat.add_forward_listener(listener, guest_port).map_err(|e| format!("--hostfwd: {e}"))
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

    /// The earliest virtual time (ns) the machine needs to run again: now while a core is
    /// runnable, else the next timer or device deadline; None: nothing is scheduled. What a
    /// lock-step kernel is told as the node's `wake`.
    pub fn next_wake(&self) -> Option<u64> {
        if self.state.contains(&CoreState::Run) { return Some(self.now.max(self.cpus[self.cur].now_ns())); }
        self.next_deadline()
    }

    /// Relay connections to a bound host TCP `listener` to the guest's TCP `guest_port` over
    /// Ethernet (QEMU's hostfwd); needs `connect_network` with NAT first.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn forward_tcp(&mut self, listener: std::net::TcpListener, guest_port: u16) -> Result<(), String> {
        let nat = self.soc.net.as_mut().and_then(|n| n.nat.as_mut()).ok_or("port forwarding needs --net nat")?;
        nat.add_forward_listener(listener, guest_port).map_err(|e| format!("--hostfwd: {e}"))
    }

    /// Drive RP1 GPIO `n` (0..53, the 40-pin header's GPIO0..27 among them) from outside;
    /// `None` lets it float to its pad's pull.
    pub fn set_gpio(&mut self, n: usize, level: Option<bool>) -> Result<(), String> {
        if n >= crate::rp1::gpio::NGPIO { return Err(format!("the RP1 has GPIO0..{}", crate::rp1::gpio::NGPIO - 1)); }
        self.soc.pcie.rp1.gpio.set_input(n, level);
        self.soc.dirty = true;
        Ok(())
    }

    /// Make this the Asimov 1's head computer (`crate::asimov_head`): the HAT on the GPIO header
    /// (its button's pull-up, its lines watched), the PCM2900C codec on the second USB host's
    /// USB 2.0 port in place of the tablet. Before the guest starts.
    pub fn wire_asimov_head(&mut self) {
        let rp1 = &mut self.soc.pcie.rp1;
        crate::asimov_head::Hat::wire(&mut rp1.gpio);
        self.soc.hat = Some(crate::asimov_head::Hat::new());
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
        crate::asimov_head::Hat::press(&mut self.soc.pcie.rp1.gpio, down);
        self.soc.dirty = true;
        true
    }

    /// What happened on the HAT's lines since the last call.
    pub fn take_hat_events(&mut self) -> Vec<crate::asimov_head::HatEvent> {
        self.soc.hat.as_mut().map(|h| h.take_events()).unwrap_or_default()
    }

    /// The USB sound card (the PCM2900C), if one is plugged in.
    pub fn usb_audio(&mut self) -> Option<&mut emu_core::usb::Audio> {
        self.soc.pcie.rp1.usb.iter_mut().find_map(|u| u.devs.audio.as_mut())
    }

    /// Physical inputs: the SoC temperature (`cpu-temp`, degrees C).
    pub fn set_sensor(&mut self, what: &str, v: f64) {
        if matches!(what, "cpu-temp" | "soc-temp") { self.soc.thermal.temp_mc = (v * 1000.0) as i32; self.soc.mbox.temp_mc = (v * 1000.0).max(0.0) as u32; }
    }

    /// Linux arm64 boot protocol: enter at EL1h (as the Pi 4 machine does), MMU off,
    /// interrupts masked, x0 = DTB.
    pub fn boot_linux(&mut self, entry: u64, dtb: u64) {
        let cpu = &mut self.cpus[0];
        cpu.el = 1;
        cpu.spsel = true;
        cpu.daif = 0xf << 6;
        cpu.pc = entry;
        cpu.x = [0; 31];
        cpu.x[0] = dtb;
        cpu.sys.cpacr_el1 = 3 << 20;
    }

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

    fn update_irqs(&mut self) {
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
            let cnt = cpu.sys.cnt;
            let v = cpu.sys.vtimer.firing(cnt.wrapping_sub(cpu.sys.cntvoff));
            let p = cpu.sys.ptimer.firing(cnt);
            self.soc.gic.set_ppi(k, PPI_VTIMER, v);
            self.soc.gic.set_ppi(k, PPI_PTIMER, p);
        }
        self.soc.service(now);
        self.soc.device_lines(now);
        for k in 0..self.cpus.len() {
            if self.state[k] == CoreState::Off { continue; }
            let irq = self.soc.gic.irq_out(k);
            self.cpus[k].set_irq(irq, false);
            if irq && matches!(self.state[k], CoreState::Wfi | CoreState::Wfe) {
                // woken: from now on the cores take turns
                self.state[k] = CoreState::Run;
                self.round_end = self.round_end.min(t + quantum());
            }
        }
        self.soc.dirty = false;
        // next forced re-evaluation: the earliest deadline still ahead, at most 1 ms ahead
        let horizon = t + 1_000_000;
        let due = self.deadline_after(t, c).unwrap_or(horizon).min(horizon);
        self.next_check = self.cpus[c].instret + (due - t);
    }

    /// The earliest deadline after `t` that core `c` running alone must notice: its own timers,
    /// those of sleeping cores, devices.
    fn deadline_after(&self, t: u64, c: usize) -> Option<u64> {
        let mut d: Option<u64> = self.soc.next_event().filter(|&x| x > t);
        for (k, cpu) in self.cpus.iter().enumerate() {
            if self.state[k] == CoreState::Off || (k != c && self.state[k] == CoreState::Run) { continue; }
            if let Some(ns) = timer_deadline(cpu).filter(|&ns| ns > t) { d = Some(d.map_or(ns, |x| x.min(ns))); }
        }
        d
    }

    /// Next timer (of any core that is on) or device deadline in ns.
    fn next_deadline(&self) -> Option<u64> {
        let mut d = self.soc.next_event();
        for (k, cpu) in self.cpus.iter().enumerate() {
            if self.state[k] == CoreState::Off { continue; }
            let s = &cpu.sys;
            for (t, off) in [(s.vtimer, s.cntvoff), (s.ptimer, 0)] {
                if t.ctl & 3 == 1 {
                    let ns = ns_of_count(t.cval.wrapping_add(off));
                    // an expired timer whose interrupt is off wakes nobody: it must not stop time
                    if ns > self.now { d = Some(d.map_or(ns, |x: u64| x.min(ns))); }
                }
            }
        }
        d
    }

    /// Run until the cores have retired `budget` instructions between them (see the Pi 4's
    /// `Machine::run`: rounds of 20 µs while several cores run, one core alone without rounds).
    pub fn run(&mut self, budget: u64) -> Stop {
        #[cfg(not(target_arch = "wasm32"))]
        if self.multi && self.breakpoints.at.is_empty() && !self.cpus.iter().any(|c| c.jit_off || !c.watch.is_empty()) {
            return self.run_threaded(std::time::Duration::from_millis(10));
        }
        if self.cpus[0].mt {
            // back on one thread (a debugger is attached): turn-taking semantics again
            for c in self.cpus.iter_mut() { c.mt = false; }
        }
        let end = self.instret().saturating_add(budget);
        let mut total = self.instret();
        // steps, not retired instructions, bound the call: faults do not retire
        let mut steps = budget;
        let mut storm = 0u32;
        let stop = 'run: loop {
            if total >= end || steps == 0 { break Stop::Budget; }
            self.update_irqs();
            if let Some(halt) = self.soc.pm.expired() { break if halt { Stop::PowerOff } else { Stop::Reset }; }
            if self.now >= self.horizon { break Stop::Budget; }
            let any_run = self.state.contains(&CoreState::Run);
            if any_run { for s in self.state.iter_mut() { if *s == CoreState::Wfe { *s = CoreState::Run; } } }
            let runnable = self.state.iter().filter(|s| **s == CoreState::Run).count();
            if runnable == 0 {
                let until = self.next_deadline().unwrap_or(self.now + 10_000_000).max(self.now);
                self.idle_target = until;
                // a lock-step kernel's horizon comes first (time is not skipped past its inputs);
                // the cores wake at their own deadline only, as without one
                break Stop::Idle(until.min(self.horizon.max(self.now)));
            }
            let round_start = self.now;
            self.round_end = if runnable == 1 { u64::MAX } else { round_start + quantum() };
            self.round_end = self.round_end.min(self.horizon);
            let (last, n) = (self.breakpoints.last_turn(self.cur), self.cpus.len());
            let watching = !self.cpus[0].watch.is_empty();
            for i in 0..n {
                let k = self.breakpoints.turn(i, last, n, watching);
                if self.state[k] != CoreState::Run { continue; }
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
        let breaks = !self.breakpoints.at.is_empty();
        loop {
            let t = self.cpus[k].now_ns();
            if t >= self.round_end || *total >= end || *steps == 0 { return None; }
            if breaks && self.breakpoints.hit(k, self.cpus[k].pc) { return Some(Stop::Breakpoint(k)); }
            *steps -= 1;
            if self.soc.dirty || self.cpus[k].sys.timers_changed || self.cpus[k].instret >= self.next_check {
                self.update_irqs();
                if let Some(halt) = self.soc.pm.expired() { return Some(if halt { Stop::PowerOff } else { Stop::Reset }); }
            }
            let cpu = &mut self.cpus[k];
            let i0 = cpu.instret;
            // compiled code may chain blocks until the slice or budget ends or a device needs a look
            cpu.chain_until = i0.saturating_add(self.round_end - t).min(self.next_check).min(i0 + (end - *total));
            let r = cpu.step(&mut self.soc);
            *total += self.cpus[k].instret - i0;
            if let Some((a, kind)) = self.cpus[k].watch_hit.take() { if r.is_ok() { return Some(Stop::Watchpoint(k, a, kind)); } }
            if let Some(op) = self.cpus[k].tlbi_bcast.take() {
                for (j, o) in self.cpus.iter_mut().enumerate() { if j != k { o.tlb_invalidate(op); } }
            }
            if let Some(op) = self.cpus[k].ic_bcast.take() {
                for (j, o) in self.cpus.iter_mut().enumerate() { if j != k { o.jit_invalidate(op); } }
            }
            match r {
                Ok(()) => *storm = 0,
                Err(Trap::Exception(_, el)) => {
                    self.exceptions += 1;
                    *storm += 1;
                    if *storm >= 1_000_000 {
                        let (e, cpu) = (el as usize, &self.cpus[k]);
                        return Some(Stop::ExceptionStorm { pc: cpu.pc, esr: cpu.esr[e], elr: cpu.elr[e], far: cpu.far[e], el });
                    }
                }
                Err(Trap::Interrupt(..)) => { self.irqs += 1; self.soc.dirty = true; }
                Err(Trap::Wait) => {
                    self.update_irqs();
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
                    if let Some(stop) = self.psci(k) { return Some(stop); }
                    if self.state[k] != CoreState::Run { return None; }
                }
                Err(Trap::Unimplemented(pc, i)) => return Some(Stop::Unimplemented(pc, i)),
                Err(Trap::Hlt(n)) => return Some(Stop::Hlt(n)),
                Err(Trap::Brk(n)) => return Some(Stop::Brk(n)),
            }
        }
    }

    /// PSCI 1.1 as the Pi 5's Trusted Firmware-A provides it (the tree says 1.0 and 0.2; 1.1
    /// answers both), called by core `k`.
    fn psci(&mut self, k: usize) -> Option<Stop> {
        let x = self.cpus[k].x;
        let r = match psci_call(x[0] as u32, x[1], self.cpus.len(), |t| self.state[t] == CoreState::Off) {
            Psci::Ret(r) => r,
            Psci::CpuOff => {
                self.state[k] = CoreState::Off;
                self.cpus[k].set_irq(false, false);
                return None;
            }
            Psci::CpuOn(t) => { self.cpu_on(k, t, x[2], x[3]); 0 }
            Psci::Stop(s) => return Some(s),
        };
        self.cpus[k].x[0] = r;
        None
    }

    /// Start core `t` at `entry` (MMU off, interrupts masked, x0 = `context`) in the caller's EL.
    /// (public for tests that start a second core without PSCI)
    #[doc(hidden)]
    pub fn cpu_on(&mut self, caller: usize, t: usize, entry: u64, context: u64) {
        let (el, now) = (self.cpus[caller].el, self.cpus[caller].now_ns());
        let jit_off = self.cpus[caller].jit_off;
        let c = &mut self.cpus[t];
        Self::reset_core(c, t, el, entry, context, now);
        c.jit_off = jit_off;
        self.state[t] = CoreState::Run;
        self.round_end = self.round_end.min(now + quantum());
        self.soc.dirty = true;
    }

    /// Core `k` out of reset at `entry` (PSCI CPU_ON): RAM, retired count and JIT are kept.
    pub(crate) fn reset_core(c: &mut Cpu, k: usize, el: u8, entry: u64, context: u64, now: u64) {
        let mut f = Cpu::new();
        f.profile = CpuProfile::CORTEX_A76_GIC400;
        f.sys.cntfrq = CNTFRQ;
        f.sys.mpidr = mpidr(k);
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
        f.mt = c.mt;
        f.wall_clock = c.wall_clock;
        let mut old = std::mem::replace(c, f);
        old.hand_jit_to(c);
    }

    /// Debugging: interpreter only on all cores (needed while breakpoints are set).
    pub fn set_debugging(&mut self, on: bool) { for c in self.cpus.iter_mut() { c.jit_off = on; } }

    /// Debugging: set or clear a breakpoint at `addr` (every core).
    pub fn breakpoint(&mut self, addr: u64, insert: bool) {
        self.breakpoints.set(addr, insert);
        let on = !self.breakpoints.at.is_empty() || !self.cpus[0].watch.is_empty();
        self.set_debugging(on);
    }

    /// Debugging: set or clear (`insert` false) a watchpoint on [addr, addr + len) for
    /// accesses of `kind` (1 write, 2 read, 3 either), on every core.
    pub fn watchpoint(&mut self, addr: u64, len: u64, kind: u8, insert: bool) {
        for c in self.cpus.iter_mut() {
            c.watch.retain(|&w| w != (addr, len, kind));
            if insert { c.watch.push((addr, len, kind)); }
        }
        let on = !self.breakpoints.at.is_empty() || !self.cpus[0].watch.is_empty();
        self.set_debugging(on);
    }

    /// Debugging: execute one instruction on core `k` (interpreter); a stop it causes, if any.
    pub fn debug_step(&mut self, k: usize) -> Option<Stop> {
        if self.state[k] == CoreState::Off { return None; }
        self.state[k] = CoreState::Run;
        let jit_off = self.cpus[k].jit_off;
        self.cpus[k].jit_off = true;
        let turn = self.breakpoints.last_turn(self.cur);
        self.breakpoints.begin_step(k, self.cpus[k].pc);
        self.round_end = u64::MAX;
        let (mut total, mut steps, mut storm) = (self.instret(), 1, 0);
        let t = self.cpus[k].now_ns().max(self.now);
        let r = self.slice(k, t, &mut total, u64::MAX, &mut steps, &mut storm);
        self.breakpoints.end_step(k);
        self.breakpoints.keep_turn(turn);
        self.cpus[k].jit_off = jit_off;
        let t = self.cpus[k].now_ns();
        if t > self.now { self.now = t; }
        r
    }

    /// Debugging: read guest memory at virtual address `va` as core `k` sees it (RAM only).
    pub fn debug_read(&mut self, k: usize, va: u64, len: usize) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let a = va.wrapping_add(out.len() as u64);
            let pa = self.cpus[k].debug_translate(&mut self.soc, a)?;
            let n = (len - out.len()).min(0x1000 - (a & 0xfff) as usize);
            out.extend_from_slice(self.soc.ram.get(pa as usize..pa as usize + n)?);
        }
        Some(out)
    }

    /// Debugging: write guest memory at virtual address `va` (RAM only); compiled code is dropped.
    pub fn debug_write(&mut self, k: usize, va: u64, data: &[u8]) -> bool {
        let mut done = 0;
        while done < data.len() {
            let a = va.wrapping_add(done as u64);
            let Some(pa) = self.cpus[k].debug_translate(&mut self.soc, a) else { return false };
            let n = (data.len() - done).min(0x1000 - (a & 0xfff) as usize);
            let Some(dst) = self.soc.ram.get_mut(pa as usize..pa as usize + n) else { return false };
            dst.copy_from_slice(&data[done..done + n]);
            done += n;
        }
        for c in self.cpus.iter_mut() { c.jit_invalidate(u64::MAX); }
        true
    }

    /// Advance idle time to `t` (after an `Idle` stop) and re-evaluate interrupts.
    pub fn idle_until(&mut self, t: u64) {
        if t > self.now { self.now = t; }
        let now = self.now;
        // waking happens at the idle stop's own deadline only (runs stay repeatable)
        let reached = now >= self.idle_target;
        for k in 0..self.cpus.len() {
            if self.state[k] == CoreState::Off { continue; }
            self.catch_up(k, now);
            if reached && self.state[k] == CoreState::Wfe { self.state[k] = CoreState::Run; }
        }
        self.update_irqs();
        if !reached { return; }
        // an idle stop ends at a deadline, and `wfi` may wake spuriously: a core whose own
        // timer deadline has passed resumes
        for k in 0..self.cpus.len() {
            if self.state[k] != CoreState::Wfi { continue; }
            if timer_deadline(&self.cpus[k]).is_some_and(|d| d <= now) { self.state[k] = CoreState::Run; }
        }
    }
}

/// Core `k`'s MPIDR affinity: Aff1 = `k`, as the tree's `cpu@N` `reg` values (0x000, 0x100,
/// 0x200, 0x300) say, with the MT bit (24) the Cortex-A76 sets.
pub(crate) fn mpidr(k: usize) -> u64 { (1 << 24) | ((k as u64) << 8) }

/// The core a PSCI target affinity names (CPU_ON, AFFINITY_INFO), if it is one of `n`.
pub(crate) fn core_of(target: u64, n: usize) -> Option<usize> {
    let (aff0, aff1) = (target & 0xff, (target >> 8) & 0xff);
    (aff0 == 0 && target >> 16 & 0xff == 0 && target >> 32 & 0xff == 0 && (aff1 as usize) < n).then_some(aff1 as usize)
}

/// What a PSCI call asks of the machine.
pub(crate) enum Psci {
    /// the value for x0
    Ret(u64),
    CpuOff,
    CpuOn(usize),
    Stop(Stop),
}

/// PSCI 1.1 function `f` with argument `x1` on a machine of `n` cores (`off(t)`: core `t` is
/// off): the Pi 4's set (version, CPU_ON/OFF, AFFINITY_INFO, MIGRATE_INFO_TYPE, SYSTEM_OFF,
/// SYSTEM_RESET, FEATURES), with the BCM2712's MPIDR affinities.
pub(crate) fn psci_call(f: u32, x1: u64, n: usize, off: impl Fn(usize) -> bool) -> Psci {
    const NOT_SUPPORTED: u64 = -1i64 as u64;
    const INVALID_PARAMETERS: u64 = -2i64 as u64;
    const ALREADY_ON: u64 = -4i64 as u64;
    Psci::Ret(match f {
        0x8400_0000 => 0x0001_0001, // PSCI_VERSION 1.1
        0x8400_0002 => return Psci::CpuOff,
        0x8400_0003 | 0xc400_0003 => match core_of(x1, n) { // CPU_ON(target, entry, context)
            None => INVALID_PARAMETERS,
            Some(t) if !off(t) => ALREADY_ON,
            Some(t) => return Psci::CpuOn(t),
        },
        0x8400_0004 | 0xc400_0004 => match core_of(x1, n) { // AFFINITY_INFO: 0 on, 1 off
            None => INVALID_PARAMETERS,
            Some(t) => off(t) as u64,
        },
        0x8400_0006 => 2,                                    // MIGRATE_INFO_TYPE: no migration needed
        0x8400_0008 => return Psci::Stop(Stop::PowerOff),    // SYSTEM_OFF
        0x8400_0009 => return Psci::Stop(Stop::Reset),       // SYSTEM_RESET
        0x8400_000a => match x1 as u32 {                     // PSCI_FEATURES
            0x8400_0000 | 0x8400_0002 | 0x8400_0003 | 0xc400_0003 | 0x8400_0004 | 0xc400_0004 | 0x8400_0006 | 0x8400_0008 | 0x8400_0009 | 0x8400_000a => 0,
            _ => NOT_SUPPORTED,
        },
        _ => NOT_SUPPORTED,
    })
}

const SNAP_MAGIC: &[u8; 8] = b"SBCPI5S1";
/// The layout inside (raise it when what is saved changes). v2: `pcie2`, the RP1, MIP0 and the
/// network. v3: each USB host's second USB 2.0 root port (and a USB stick on it, `--usb-drive`,
/// with its copy-on-write overlay). v4: the Asimov 1 head's HAT and its USB sound card (when
/// the machine has them), and what each core last read from the counter, and its floor. v5:
/// `sdio2` with the CYW43455, the main GPIO bank and its L2 controller, the Wi-Fi network.
const SNAP_TAG: &str = "pi5-machine-v5";

impl Machine {
    /// Serialize the whole machine (deflate-compressed; RAM keeps only non-zero pages).
    pub fn save(&self) -> Result<Vec<u8>, String> {
        let mut w = emu_core::snap::W::default();
        w.tag(SNAP_TAG);
        w.u32(self.revision);
        w.u64(self.now); w.u64(self.exceptions); w.u64(self.irqs);
        w.u32(self.cpus.len() as u32);
        for (c, st) in self.cpus.iter().zip(&self.state) {
            w.u8(match st { CoreState::Off => 0, CoreState::Run => 1, CoreState::Wfi => 2, CoreState::Wfe => 3 });
            c.save_state(&mut w);
        }
        // the counter's reads (a core never reads behind another core's last read): restored,
        // the cores read the counter as they would have
        for c in &self.cpus { w.u64(c.sys.counter_read_ns); w.u64(c.sys.counter_floor_ns); }
        self.soc.gic.save_state(&mut w);
        self.soc.uart.save_state(&mut w);
        self.soc.mbox.save_state(&mut w);
        self.soc.mbox.save_firmware_state(&mut w);
        self.soc.sd.save_state(&mut w);
        self.soc.sd_cfg.save_state(&mut w);
        self.soc.sd_cqe.save_state(&mut w);
        self.soc.gio_aon.save_state(&mut w);
        self.soc.wifi.save_state(&mut w);
        self.soc.wifi_cfg.save_state(&mut w);
        self.soc.wifi_cqe.save_state(&mut w);
        self.soc.gio.save_state(&mut w);
        self.soc.main_irq.save_state(&mut w);
        emu_core::snap::save_fitted(&mut w, &self.soc.wifi_net);
        self.soc.pinctrl.save_state(&mut w);
        self.soc.pinctrl_aon.save_state(&mut w);
        self.soc.rng.save_state(&mut w);
        self.soc.pm.save_state(&mut w);
        self.soc.systimer.save_state(&mut w);
        self.soc.pcie.save_state(&mut w);
        self.soc.mip.save_state(&mut w);
        emu_core::snap::save_fitted(&mut w, &self.soc.net);
        w.u64(self.soc.next_net_poll);
        emu_core::snap::save_fitted(&mut w, &self.soc.hat);
        emu_core::snap::save_ram(&mut w, &self.soc.ram);
        let mut out = SNAP_MAGIC.to_vec();
        out.extend_from_slice(&miniz_oxide::deflate::compress_to_vec(&w.0, 1));
        Ok(out)
    }

    /// Restore a snapshot into a machine made with the same options (RAM, cores, card).
    pub fn restore(&mut self, snap: &[u8]) -> Result<(), String> {
        if snap.len() < 8 || &snap[..8] != SNAP_MAGIC { return Err("not a Raspberry Pi 5 snapshot".into()); }
        // an image written through (--sd-persist) since it was opened is not what any snapshot has seen
        if self.soc.sd.disk.as_ref().is_some_and(|d| d.written_through()) {
            return Err("the guest has written to the image since it was opened (--sd-persist): going back would corrupt it".into());
        }
        let raw = miniz_oxide::inflate::decompress_to_vec(&snap[8..]).map_err(|e| format!("the snapshot is damaged ({:?})", e.status))?;
        let e = |e: emu_core::snap::SnapError| e.0;
        let mut r = emu_core::snap::R::new(&raw);
        r.tag(SNAP_TAG).map_err(|_| "the snapshot is from another version of the Raspberry Pi 5 machine (an older layout): boot again and save a new one".to_string())?;
        let revision = r.u32().map_err(e)?;
        if revision != self.revision { return Err(format!("the snapshot is of a board with revision {revision:x} (this machine: {:x}; --ram-mb decides)", self.revision)); }
        let (now, exceptions, irqs) = (r.u64().map_err(e)?, r.u64().map_err(e)?, r.u64().map_err(e)?);
        let n = r.u32().map_err(e)? as usize;
        if n != self.cpus.len() { return Err(format!("snapshot has {n} cores, machine has {} (use --smp {n})", self.cpus.len())); }
        let mut jit = self.cpus[self.cur].jit.take();
        if let Some(j) = jit.as_mut() { j.flush(); }
        (self.now, self.exceptions, self.irqs) = (now, exceptions, irqs);
        self.cur = 0;
        self.soc.cur = 0;
        for k in 0..n {
            let mut c = self.fresh_cpu(k);
            c.jit_off = self.cpus[k].jit_off;
            c.watch = std::mem::take(&mut self.cpus[k].watch);
            // the old core's code is gone (the one JIT was flushed above): the new one takes its
            // lane of the compiled-pages map, so loads do not use up the lanes
            c.take_code_pages_from(&self.cpus[k]);
            self.cpus[k] = c;
            self.state[k] = match r.u8().map_err(e)? { 0 => CoreState::Off, 2 => CoreState::Wfi, 3 => CoreState::Wfe, _ => CoreState::Run };
            self.cpus[k].load_state(&mut r).map_err(e)?;
        }
        for c in self.cpus.iter_mut() { (c.sys.counter_read_ns, c.sys.counter_floor_ns) = (r.u64().map_err(e)?, r.u64().map_err(e)?); }
        self.cpus[0].jit = jit;
        self.soc.gic.load_state(&mut r).map_err(e)?;
        self.soc.uart.load_state(&mut r).map_err(e)?;
        self.soc.mbox.load_state(&mut r).map_err(e)?;
        self.soc.mbox.load_firmware_state(&mut r).map_err(e)?;
        self.soc.sd.load_state(&mut r).map_err(e)?;
        self.soc.sd_cfg.load_state(&mut r).map_err(e)?;
        self.soc.sd_cqe.load_state(&mut r).map_err(e)?;
        self.soc.gio_aon.load_state(&mut r).map_err(e)?;
        self.soc.wifi.load_state(&mut r).map_err(e)?;
        self.soc.wifi_cfg.load_state(&mut r).map_err(e)?;
        self.soc.wifi_cqe.load_state(&mut r).map_err(e)?;
        self.soc.gio.load_state(&mut r).map_err(e)?;
        self.soc.main_irq.load_state(&mut r).map_err(e)?;
        self.soc.wl_on = self.soc.gio.level(GIO_WL_ON);
        emu_core::snap::load_fitted(&mut r, &mut self.soc.wifi_net, "a network (--net local or nat)").map_err(e)?;
        self.soc.pinctrl.load_state(&mut r).map_err(e)?;
        self.soc.pinctrl_aon.load_state(&mut r).map_err(e)?;
        self.soc.rng.load_state(&mut r).map_err(e)?;
        self.soc.pm.load_state(&mut r).map_err(e)?;
        self.soc.systimer.load_state(&mut r).map_err(e)?;
        self.soc.pcie.load_state(&mut r).map_err(e)?;
        self.soc.mip.load_state(&mut r).map_err(e)?;
        emu_core::snap::load_fitted(&mut r, &mut self.soc.net, "a network (--net local or nat)").map_err(e)?;
        self.soc.next_net_poll = r.u64().map_err(e)?;
        emu_core::snap::load_fitted(&mut r, &mut self.soc.hat, "the Asimov 1 head's HAT (--board asimov-head)").map_err(e)?;
        emu_core::snap::load_ram(&mut r, &mut self.soc.ram).map_err(e)?;
        for c in self.cpus.iter_mut() { c.ram = self.soc.ram.as_mut_ptr(); c.ram_len = self.soc.ram.len() as u64; }
        self.next_check = 0;
        self.soc.dirty = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movz(rd: u32, imm: u32, hw: u32) -> u32 { 0xd280_0000 | hw << 21 | (imm & 0xffff) << 5 | rd }
    fn movk(rd: u32, imm: u32, hw: u32) -> u32 { 0xf280_0000 | hw << 21 | (imm & 0xffff) << 5 | rd }
    /// x`rd` = `v` (four MOVZ/MOVK)
    fn mov64(rd: u32, v: u64) -> [u32; 4] { [movz(rd, v as u32, 0), movk(rd, (v >> 16) as u32, 1), movk(rd, (v >> 32) as u32, 2), movk(rd, (v >> 48) as u32, 3)] }
    const SMC: u32 = 0xd400_0003;
    const STR_W2_X1: u32 = 0xb900_0000 | 1 << 5 | 2;
    const SELF_LOOP: u32 = 0x1400_0000;

    fn load_words(m: &mut Machine, at: u64, words: &[u32]) {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        m.load(at, &bytes);
    }

    /// A lock-step kernel's horizon: a busy guest stops there (not a run slice later), an idle
    /// one is not skipped past it.
    #[test]
    fn the_machine_does_not_run_past_its_horizon() {
        let mut m = Machine::new(64 << 20, 1);
        load_words(&mut m, 0x8_0000, &[SELF_LOOP]);
        m.boot_linux(0x8_0000, 0);
        m.horizon = 2_000_000;
        assert_eq!(m.run(100_000_000), Stop::Budget);
        assert!((2_000_000..2_100_000).contains(&m.now), "stopped at {}", m.now);
        assert_eq!(m.next_wake(), Some(m.now), "a busy core wants to run on");
        let t = m.now;
        assert_eq!(m.run(1_000_000), Stop::Budget);
        assert_eq!(m.now, t, "at the horizon: no further");
        let mut m = Machine::new(64 << 20, 1);
        load_words(&mut m, 0x8_0000, &[0xd503_207f, SELF_LOOP]); // wfi; b .
        m.boot_linux(0x8_0000, 0);
        m.horizon = 3_000_000;
        match m.run(1_000_000) {
            Stop::Idle(until) => assert!(until <= 3_000_000, "idle until {until}"),
            other => panic!("{other:?}"),
        }
    }

    /// The Wi-Fi on `sdio2`: the CYW43455 answers CMD5 with two I/O functions; its function 1
    /// registers keep what is written while WL_ON (`gio` 28) is high, and a power cycle through
    /// WL_ON brings the chip back as after power-on.
    #[test]
    fn the_wifi_chip_on_sdio2_and_its_power() {
        let mut m = Machine::new(64 << 20, 1);
        let cmd = |m: &mut Machine, idx: u32, arg: u32| -> u32 {
            m.soc.write32(SDIO2 + 0x08, arg).unwrap();
            m.soc.write32(SDIO2 + 0x0c, idx << 24 | 2 << 16).unwrap();
            m.soc.read32(SDIO2 + 0x10).unwrap()
        };
        // the regulator's driver: WL_ON an output, high
        let wl = 1 << GIO_WL_ON;
        m.soc.write32(GIO + 0x08, !wl).unwrap();
        m.soc.write32(GIO + 0x04, wl).unwrap();
        m.soc.device_lines(0);
        assert!(m.soc.wl_on);
        assert_eq!(cmd(&mut m, 5, 0) >> 28 & 7, 2, "two I/O functions");
        let window_mid = |m: &mut Machine| cmd(m, 52, 1 << 28 | 0x1000b << 9) as u8;
        let fresh = window_mid(&mut m);
        cmd(&mut m, 52, 1 << 31 | 1 << 28 | 0x1000b << 9 | 0x12);
        assert_eq!(window_mid(&mut m), 0x12);
        // WL_ON low and high again: the chip lost what was written, also what was written
        // while it had no power
        m.soc.write32(GIO + 0x04, 0).unwrap();
        m.soc.device_lines(1_000);
        assert!(!m.soc.wl_on);
        cmd(&mut m, 52, 1 << 31 | 1 << 28 | 0x1000b << 9 | 0x34);
        m.soc.write32(GIO + 0x04, wl).unwrap();
        m.soc.device_lines(2_000);
        assert_eq!(window_mid(&mut m), fresh);
        // the main bank has no interrupt pending: the L2 controller's input 0 is low
        m.soc.write32(MAIN_IRQ + 0xc, 1).unwrap();
        m.soc.device_lines(3_000);
        assert_eq!(m.soc.read32(MAIN_IRQ).unwrap(), 0);
        assert!(!m.soc.main_irq.irq());
    }

    /// Without a network behind the access points, the frames the chip sends are dropped, not
    /// kept for the whole run.
    #[test]
    fn wifi_frames_without_a_network_are_dropped() {
        let mut m = Machine::new(64 << 20, 1);
        let mut card = bcm2711::wifi::Cyw43455::new();
        card.tx_out.push(vec![0; 60]);
        m.soc.wifi.sdio = Some(Box::new(card));
        m.soc.service(1_000);
        assert!(m.soc.wifi.sdio.as_mut().unwrap().take_tx().is_empty());
    }

    /// `--net lockstep`: what the guest sends waits with its time; a frame from the wire goes
    /// to the MAC only while its receiver is on.
    #[test]
    fn a_wired_port_keeps_sent_frames_with_their_time() {
        let mut m = Machine::new(64 << 20, 1);
        m.connect_wire();
        assert!(!m.wire_receive(&[0; 60]), "the receiver is off");
        m.soc.pcie.rp1.gem.tx_out.push(vec![1; 60]);
        m.soc.service(7_000);
        assert_eq!(m.take_wire_sent(), vec![(7_000, vec![1; 60])]);
        assert!(m.take_wire_sent().is_empty());
        let mut n = Machine::new(64 << 20, 1);
        n.soc.pcie.rp1.gem.tx_out.push(vec![1; 60]);
        n.soc.service(7_000);
        assert!(n.take_wire_sent().is_empty() && !n.wire_receive(&[2; 60]));
    }

    /// Bare-metal code on the emulated Pi 5: core 0 writes to the debug UART at its BCM2712
    /// address (above 64 GiB) and starts core 1 through PSCI CPU_ON with the MPIDR affinity the
    /// device tree gives it (0x100); core 1 writes too and powers the board off (SYSTEM_OFF).
    #[test]
    fn two_cores_through_psci_to_the_debug_uart() {
        let mut m = Machine::new(64 << 20, 4);
        let mut core0 = Vec::new();
        core0.extend(mov64(1, UART10));
        core0.extend([movz(2, b'A' as u32, 0), STR_W2_X1]);
        core0.extend(mov64(0, 0xc400_0003)); // CPU_ON (SMC64)
        core0.extend(mov64(1, 0x100));       // cpu@1's affinity
        core0.extend(mov64(2, 0x8_1000));    // its entry
        core0.extend(mov64(3, 0));
        core0.extend([SMC, SELF_LOOP]);
        load_words(&mut m, 0x8_0000, &core0);
        let mut core1 = Vec::new();
        core1.extend(mov64(1, UART10));
        core1.extend([movz(2, b'B' as u32, 0), STR_W2_X1]);
        core1.extend(mov64(0, 0x8400_0008)); // SYSTEM_OFF
        core1.extend([SMC, SELF_LOOP]);
        load_words(&mut m, 0x8_1000, &core1);
        m.boot_linux(0x8_0000, 0);
        let stop = m.run(1_000_000);
        assert_eq!(stop, Stop::PowerOff);
        assert_eq!(m.serial_output(), b"AB");
        assert_eq!(m.state[1], CoreState::Run);
        assert_eq!((m.cpus[1].sys.mpidr, m.cpus[0].x[0]), (0x0100_0100, 0), "core 1's MPIDR affinity; CPU_ON succeeded");
    }

    /// The same program with a host thread per core (`--threads multi`): core 1 is started by
    /// the threaded PSCI and powers the board off.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn two_cores_threaded() {
        let mut m = Machine::new(64 << 20, 4);
        let mut core0 = Vec::new();
        core0.extend(mov64(0, 0xc400_0003));
        core0.extend(mov64(1, 0x300));
        core0.extend(mov64(2, 0x8_1000));
        core0.extend(mov64(3, 0));
        core0.extend([SMC, SELF_LOOP]);
        load_words(&mut m, 0x8_0000, &core0);
        let mut core3 = Vec::new();
        core3.extend(mov64(1, UART10));
        core3.extend([movz(2, b'3' as u32, 0), STR_W2_X1]);
        core3.extend(mov64(0, 0x8400_0008));
        core3.extend([SMC, SELF_LOOP]);
        load_words(&mut m, 0x8_1000, &core3);
        m.boot_linux(0x8_0000, 0);
        m.multi = true;
        let mut stop = Stop::Budget;
        for _ in 0..500 {
            stop = m.run(1_000_000);
            if stop == Stop::PowerOff { break; }
        }
        assert_eq!(stop, Stop::PowerOff);
        assert_eq!(m.serial_output(), b"3");
    }

    /// PSCI targets are MPIDR affinities: Aff1 is the core; anything else is not a core.
    #[test]
    fn psci_targets_are_affinities() {
        assert_eq!(core_of(0x300, 4), Some(3));
        assert_eq!(core_of(0x0, 4), Some(0));
        assert_eq!(core_of(0x1, 4), None, "Aff0 is not the core here");
        assert_eq!(core_of(0x300, 2), None, "past --smp");
        assert!(matches!(psci_call(0x8400_0004, 0x200, 4, |_| true), Psci::Ret(1)));
        assert!(matches!(psci_call(0xc400_0003, 0x100, 4, |_| false), Psci::Ret(r) if r == -4i64 as u64));
    }

    /// The SD host at its BCM2712 address answers as the SDHCI model does, the card-detect line
    /// on the always-on GPIO bank follows the slot, and a snapshot round trip keeps the machine.
    #[test]
    fn sd_slot_card_detect_and_snapshot() {
        let mut m = Machine::new(64 << 20, 2);
        assert_eq!(m.soc.read32(GIO_AON + 4).unwrap() >> AON_SD_CDET_N & 1, 1, "no card: card detect high");
        m.attach_sd(Box::new(emu_core::disk::MemDisk::new(2048)));
        assert_eq!(m.soc.read32(GIO_AON + 4).unwrap() >> AON_SD_CDET_N & 1, 0, "card in: low");
        // SDHCI host version at 0xfe, present state's card-inserted bit (16)
        assert_eq!(m.soc.read32(SDIO1 + 0xfc).unwrap() >> 16 & 0xff, 2, "SD host spec 3.00");
        assert!(m.soc.read32(SDIO1 + 0x24).unwrap() & (1 << 16) != 0);
        // the command-queue engine's and cfg registers are their own, not aliases of the host's
        m.soc.write32(SDIO1 + 0x208, 0x1234).unwrap();
        m.soc.write32(SDIO1_CFG + 0x4c, 0x30c8).unwrap();
        assert_eq!((m.soc.read32(SDIO1 + 0x208).unwrap(), m.soc.read32(SDIO1 + 0x08).unwrap()), (0x1234, 0));
        m.soc.write32(PINCTRL + 0x4, 0x55).unwrap();
        m.soc.write32(GIO_AON + 0x8, !(1 << AON_SD_PWR_ON)).unwrap();
        m.soc.write32(GIO_AON + 0x4, 1 << AON_SD_PWR_ON).unwrap();
        m.load(0x8_0000, &SELF_LOOP.to_le_bytes());
        m.boot_linux(0x8_0000, 0);
        assert_eq!(m.run(10_000), Stop::Budget);
        let snap = m.save().unwrap();
        let mut n = Machine::new(64 << 20, 2);
        n.attach_sd(Box::new(emu_core::disk::MemDisk::new(2048)));
        n.restore(&snap).unwrap();
        assert_eq!((n.now, n.cpus[0].pc), (m.now, m.cpus[0].pc));
        assert_eq!(n.soc.read32(SDIO1 + 0x208).unwrap(), 0x1234);
        assert_eq!(n.soc.read32(SDIO1_CFG + 0x4c).unwrap(), 0x30c8);
        assert_eq!(n.soc.read32(PINCTRL + 0x4).unwrap(), 0x55);
        assert!(n.soc.gio_aon.level(AON_SD_PWR_ON));
        assert_eq!(n.save().unwrap(), snap, "the restored machine saves the same snapshot");
        // another RAM size is another board revision
        let mut big = Machine::new(128 << 20, 2);
        big.revision = crate::revision(4 << 30);
        assert!(big.restore(&snap).unwrap_err().contains("revision"));
    }

    /// The RP1 through this machine's buses, as Linux sets it up: pcie2's link, the RP1's
    /// configuration space through EXT_CFG, BAR1 at PCI 0 behind the outbound window at
    /// 0x1f_0000_0000, an MSI-X vector aimed at MIP0; the Ethernet MAC's interrupt arrives as
    /// GIC SPI 160 + vector. A GPIO line driven from outside reads back through the window. A
    /// snapshot keeps all of it and the network; a machine without a network refuses it.
    #[test]
    fn the_rp1_through_pcie2_and_its_msi_through_mip0() {
        let mut m = Machine::new(64 << 20, 1);
        m.connect_network(false, false);
        let s = &mut m.soc;
        s.write32(PCIE2 + 0x9210, 0).unwrap(); // RGR1_SW_INIT_1: bridge out of reset
        s.write32(PCIE2 + 0x4064, 4).unwrap(); // PERST# released
        assert_eq!(s.read32(PCIE2 + 0x4068).unwrap() & 0x30, 0x30, "link up");
        s.write32(PCIE2 + 0x18, 0x0001_0100).unwrap(); // secondary bus 1
        s.write32(PCIE2 + 0x9000, 1 << 20).unwrap(); // EXT_CFG_INDEX: bus 1, device 0
        assert_eq!(s.read32(PCIE2 + 0x8000).unwrap(), 0x0001_1de4);
        s.write32(PCIE2 + 0x8014, 0).unwrap(); // BAR1 at PCI 0
        s.write32(PCIE2 + 0x8010, 0x41_0000).unwrap(); // BAR0 (the MSI-X table)
        s.write16(PCIE2 + 0x8004, 6).unwrap(); // memory, bus master
        s.write16(PCIE2 + 0x80b2, 0x8000).unwrap(); // MSI-X on
        let win = pcie::MEM_CPU;
        assert_eq!(s.read32(win).unwrap(), crate::rp1::CHIP_ID);
        // vector 6 (the MAC's) to MIP0's message address, data 6; unmasked
        let e = win + 0x41_0000 + 16 * 6;
        s.write64(e, pcie::MSI_PCI).unwrap();
        s.write32(e + 8, 6).unwrap();
        s.write32(e + 12, 0).unwrap();
        s.write32(win + 0x10_8000 + 0x800 + 8 + 4 * 6, 1 | 8).unwrap(); // MSIX_CFG: enable, level (IACK_EN)
        // the GIC: SPI 160 + 6 enabled, to core 0
        let irq = 32 + pcie::mip::SPI_BASE + 6;
        s.write32(GICD, 1).unwrap();
        s.write32(GICC, 1).unwrap();
        s.write32(GICC + 4, 0xff).unwrap();
        s.write32(GICD + 0x100 + (irq as u64 / 32) * 4, 1 << (irq % 32)).unwrap();
        s.write8(GICD + 0x800 + irq as u64, 1).unwrap();
        // MDIO done, enabled: the MAC's line rises
        s.write32(win + 0x10_0028, 1).unwrap();
        s.write32(win + 0x10_0034, 1 << 30 | 2 << 28 | 1 << 23 | 2 << 18).unwrap();
        s.device_lines(0);
        assert_eq!(s.read32(MIP0 + 0x80).unwrap(), 1 << 6, "MIP0's status");
        assert!(s.gic.irq_out(0));
        assert_eq!(s.read32(GICC + 0xc).unwrap(), irq as u32);
        // a GPIO line through BAR1: RIO IN of bank 0
        m.set_gpio(17, Some(true)).unwrap();
        assert!(m.set_gpio(54, None).is_err());
        assert_eq!(m.soc.read32(win + 0xe_0008).unwrap() >> 17 & 1, 1);
        // a snapshot round trip
        m.load(0x8_0000, &SELF_LOOP.to_le_bytes());
        m.boot_linux(0x8_0000, 0);
        let snap = m.save().unwrap();
        let mut n = Machine::new(64 << 20, 1);
        n.connect_network(false, false);
        n.restore(&snap).unwrap();
        assert_eq!(n.soc.read32(win).unwrap(), crate::rp1::CHIP_ID);
        assert_eq!(n.soc.read32(win + 0xe_0008).unwrap() >> 17 & 1, 1);
        assert_eq!(n.soc.read32(MIP0 + 0x80).unwrap(), 1 << 6);
        assert_eq!(n.save().unwrap(), snap, "the restored machine saves the same snapshot");
        assert!(Machine::new(64 << 20, 1).restore(&snap).unwrap_err().contains("network"));
    }

    /// `--usb-drive`: the stick goes into the first USB host's second USB 2.0 port, next to the
    /// keyboard (or the camera that replaces it); the second host keeps its own device.
    #[test]
    fn a_usb_drive_plugs_in_next_to_the_keyboard() {
        use emu_core::usb::DevId;
        let mut m = Machine::new(64 << 20, 1);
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

    /// A snapshot keeps the stick's written sectors (its copy-on-write overlay): restored into a
    /// machine with the stick from the same image, the guest's writes are back and the machine
    /// saves the same snapshot; a machine without a stick refuses it.
    #[test]
    fn a_snapshot_keeps_the_usb_drives_writes() {
        use emu_core::disk::Disk;
        let mut m = Machine::new(64 << 20, 1);
        m.attach_usb_drive(Box::new(emu_core::disk::MemDisk::new(64)));
        m.soc.pcie.rp1.usb[0].devs.storage.as_mut().unwrap().disk.write(5, &[0xa5; 512]);
        m.load(0x8_0000, &SELF_LOOP.to_le_bytes());
        m.boot_linux(0x8_0000, 0);
        let snap = m.save().unwrap();
        let mut n = Machine::new(64 << 20, 1);
        n.attach_usb_drive(Box::new(emu_core::disk::MemDisk::new(64)));
        n.restore(&snap).unwrap();
        let mut sector = [0u8; 512];
        n.soc.pcie.rp1.usb[0].devs.storage.as_mut().unwrap().disk.read(5, &mut sector);
        assert!(sector.iter().all(|&b| b == 0xa5));
        assert_eq!(n.save().unwrap(), snap, "the restored machine saves the same snapshot");
        assert!(Machine::new(64 << 20, 1).restore(&snap).unwrap_err().contains("--usb-drive"));
    }

    /// The Asimov 1 head (`wire_asimov_head`): the HAT sees each GPIO register write the guest
    /// makes through the RP1's BAR1, at the time of the device access that made it (as each
    /// core thread's access calls `device_lines` with `--threads multi`); a tone's silence is a
    /// device deadline; the button's pull-up and its press; the PCM2900C on the second USB host;
    /// a snapshot round trip.
    #[test]
    fn the_asimov_head_hat_on_the_rp1s_gpio() {
        let mut m = Machine::new(64 << 20, 1);
        m.wire_asimov_head();
        assert!(m.soc.pcie.rp1.usb[1].devs.audio.as_ref().is_some_and(|a| a.chip() == emu_core::usb::AudioChip::Pcm2900c));
        let s = &mut m.soc;
        s.write32(PCIE2 + 0x9210, 0).unwrap();
        s.write32(PCIE2 + 0x4064, 4).unwrap();
        s.write32(PCIE2 + 0x18, 0x0001_0100).unwrap();
        s.write32(PCIE2 + 0x9000, 1 << 20).unwrap();
        s.write32(PCIE2 + 0x8014, 0).unwrap();
        s.write16(PCIE2 + 0x8004, 6).unwrap();
        let gpio = pcie::MEM_CPU + 0xd_0000;
        let (rio_set, rio_clr) = (pcie::MEM_CPU + 0xe_2000, pcie::MEM_CPU + 0xe_3000);
        s.device_lines(0);
        assert_eq!(s.read32(pcie::MEM_CPU + 0xe_0008).unwrap() >> 4 & 1, 1, "the button released reads high (the HAT's pull-up)");
        // GPIO17 (the LED) and GPIO27 (the buzzer) as outputs
        for pin in [17u64, 27] { s.write32(gpio + pin * 8 + 4, 5).unwrap(); s.write32(rio_set + 4, 1 << pin).unwrap(); }
        s.write32(rio_set, 1 << 17).unwrap();
        s.device_lines(1_000);
        s.write32(rio_clr, 1 << 17).unwrap();
        s.device_lines(2_000);
        // the buzzer toggled every 179 us (2.8 kHz) for 20 ms
        let mut t = 1_000_000;
        for k in 0..112 {
            s.write32(if k % 2 == 0 { rio_set } else { rio_clr }, 1 << 27).unwrap();
            s.device_lines(t);
            t += 179_000;
        }
        let deadline = s.next_event().unwrap();
        assert!(deadline > t && deadline <= t + 50_000_001, "the tone's end is a deadline: {deadline} after {t}");
        s.device_lines(deadline);
        let ev: Vec<(&str, crate::asimov_head::Change)> = m.take_hat_events().into_iter().map(|e| (e.name, e.change)).collect();
        use crate::asimov_head::Change::{Level, Tone};
        assert_eq!(ev.iter().filter(|e| e.0 == "led").map(|e| e.1).collect::<Vec<_>>(), [Level(true), Level(false)]);
        let tones: Vec<_> = ev.iter().filter(|e| matches!(e.1, Tone(_))).map(|e| e.1).collect();
        assert!(matches!(tones[..], [Tone(2793), Tone(0)]), "{ev:?}");
        // the button: pressed reads low, an event
        assert!(m.press_button(true));
        m.soc.device_lines(deadline + 1_000);
        assert_eq!(m.soc.read32(pcie::MEM_CPU + 0xe_0008).unwrap() >> 4 & 1, 0, "pressed: low");
        assert_eq!(m.take_hat_events().iter().map(|e| (e.name, e.change)).collect::<Vec<_>>(), [("button", Level(false))]);
        // a snapshot keeps the HAT (its lines, the button's pull) and the sound card: restored
        // into a fresh head it saves the same; the plain pi5 (no HAT) refuses it, and the other way
        let snap = m.save().unwrap();
        let mut n = Machine::new(64 << 20, 1);
        n.wire_asimov_head();
        n.restore(&snap).unwrap();
        assert_eq!(n.save().unwrap(), snap, "the restored head saves the same snapshot");
        assert_eq!(n.soc.read32(pcie::MEM_CPU + 0xe_0008).unwrap() >> 4 & 1, 0, "still pressed");
        assert!(n.press_button(false));
        n.soc.device_lines(deadline + 2_000);
        assert_eq!(n.take_hat_events().iter().map(|e| (e.name, e.change)).collect::<Vec<_>>(), [("button", Level(true))], "the restored HAT knows the last level");
        let e = Machine::new(64 << 20, 1).restore(&snap).unwrap_err();
        assert!(e.contains("sound card"), "{e}");
        let e = n.restore(&Machine::new(64 << 20, 1).save().unwrap()).unwrap_err();
        assert!(e.contains("sound card"), "{e}");
        assert!(!Machine::new(64 << 20, 1).press_button(true), "the plain pi5 has no button");
    }
}
