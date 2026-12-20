//! Tegra234 direct-boot machine for early Linux bring-up.
pub mod boot;
mod bpmp;
mod ccplex;
mod eth;
mod fan;
pub mod gpu;
mod host1x;
mod hsp;
mod mc;
mod mss_nvlink;
mod pcie;
#[cfg(not(target_arch = "wasm32"))]
mod mt;
mod power;
mod pmc;
mod tcu;
mod uart;
pub use peripherals::usb_pc;
pub mod xudc;

use arm_a64::{Cpu, CpuProfile};
use emu_core::{Bus, Core, Fault, Stop, Trap};
use peripherals::{gicv3::Gic, pl011::Pl011};
use uart::UartA;

/// An access point the Wi-Fi card sees (`Machine::connect_wifi`).
pub use peripherals::bcm43455::Network as WifiNetwork;

pub const RAM_BASE: u64 = 0x8000_0000;
pub const DISPLAY_SIZE: (u32, u32) = (640, 360);
const FRAMEBUFFER: u64 = 0x8ff0_0000;
const FRAMEBUFFER_RESERVATION: u64 = 1 << 20;
const APB_MISC: u64 = 0x0010_0000;
const APB_STRAPS: u64 = 0x0010_f000;
const EFUSE: u64 = 0x0381_0000;
const EFUSE_SIZE: u64 = 0x1_0000;
const CHIP_ID_A01: u32 = 0x0001_2310;
// NVIDIA's QT pre-silicon platform ID (`--gpu qt`), where nvgpu skips the secure boot, the PMU
// and devfreq.
const CHIP_ID_A01_QT: u32 = CHIP_ID_A01 | (1 << 20);
const GICD: u64 = 0x0f40_0000;
const GICD_SIZE: u64 = 0x1_0000;
const GICR: u64 = 0x0f44_0000;
const GICR_SIZE: u64 = 0x20_0000;
const UART: u64 = 0x031d_0000;
const UART_SIZE: u64 = 0x1_0000;
const UART_SPI: u32 = 285;
const UARTA: u64 = 0x0310_0000;
const UARTA_SPI: u32 = 112;
const COUNTER_HZ: u64 = 31_250_000;
/// The xHCI host's place on the real chip (Orin TRM: XUSB_HOST at 0x03610000, SPI 163). Here it is
/// sbc-emu's shared xHCI core behind Linux's generic platform driver, without NVIDIA's XUSB
/// firmware, pad control or falcon.
pub const XHCI: u64 = 0x0361_0000;
pub const XHCI_SIZE: u64 = 0x1_0000;
pub const XHCI_SPI: u32 = 163;

#[derive(Default)]
struct Firmware {
    hsp: hsp::Hsp,
    bpmp: bpmp::Bpmp,
}

struct Soc {
    ram: Vec<u8>,
    gic: Gic,
    uart: Pl011,
    uarta: UartA,
    gpu: gpu::Gpu,
    host1x: host1x::Host1x,
    mss_nvlink: mss_nvlink::MssNvlink,
    gpu_node: bool,
    /// The GPU reports the QT pre-silicon platform instead of production silicon.
    gpu_qt: bool,
    firmware: Option<Firmware>,
    /// thermal sensors, power monitor, fan and CPU clocks (with the BPMP; `power.rs`)
    power: Option<power::Power>,
    /// the Tegra Combined UART (ttyTCU0): AON HSP, TOP0's shared mailboxes, the SPE's side
    tcu: tcu::Tcu,
    /// console input goes to the TCU (the kernel command line names ttyTCU0), else the PL011
    console_tcu: bool,
    pmc_scratch: pmc::Scratch,
    xhci: Option<peripherals::xhci::Xhci>,
    usb: emu_core::usb::Devices,
    /// the USB device-mode port (`--usb-device`): the XUDC, its pad controller, the PC
    xudc: Option<Box<xudc::Xudc>>,
    /// the network behind the USB Ethernet adapter, and when it is next polled
    net: Option<sbc_net::net::VirtualNet>,
    net_next: u64,
    /// PCIe controller C1 with its M.2 Key E card (`--wifi`), and the network behind the
    /// card's access point, polled from `wifi_next` while the card is joined
    pcie: Option<pcie::Pcie>,
    wifi_net: Option<sbc_net::net::VirtualNet>,
    wifi_next: u64,
    wifi_joined: bool,
    /// PCIe controller C8 with the carrier's RTL8111 and its network (`eth.rs`)
    eth: Option<eth::Ethernet>,
    now: u64,
    interrupts_changed: bool,
}

impl Soc {
    fn ram_offset(&self, addr: u64, size: usize) -> Option<usize> {
        let offset = usize::try_from(addr.checked_sub(RAM_BASE)?).ok()?;
        (offset.checked_add(size)? <= self.ram.len()).then_some(offset)
    }

    fn device_read(&mut self, addr: u64) -> Result<u32, Fault> {
        Ok(if (GICD..GICD + GICD_SIZE).contains(&addr) {
            self.gic.dist_read(addr - GICD)
        } else if (GICR..GICR + GICR_SIZE).contains(&addr) {
            self.gic.redist_read(addr - GICR)
        } else if addr == APB_MISC + 4 {
            if self.gpu_node && self.gpu_qt {
                CHIP_ID_A01_QT
            } else {
                CHIP_ID_A01
            }
        } else if addr == APB_STRAPS {
            0
        } else if self.fuse_node() && (EFUSE..EFUSE + EFUSE_SIZE).contains(&addr) {
            // Production mode in the shadow array. HIDREV supplies the SoC ID.
            u32::from(addr == EFUSE + 0x100)
        } else if let Some(value) = mc::read(addr) {
            value
        } else if let Some(value) = self.mss_nvlink.read(addr) {
            value
        } else if let Some(power) = self.power.as_mut().filter(|_| power::Power::contains(addr)) {
            // only the I²C controller has an interrupt (the CPU clocks' activity counters, read
            // in a loop by cpufreq, do not need the devices serviced)
            self.interrupts_changed |= power::Power::i2c_contains(addr);
            power.read(addr, self.now)
        } else if let Some(xhci) = self.xhci.as_mut().filter(|_| (XHCI..XHCI + XHCI_SIZE).contains(&addr)) {
            self.interrupts_changed = true;
            xhci.read(addr - XHCI)
        } else if let Some(xudc) = self.xudc.as_mut().filter(|_| xudc::contains(addr)) {
            xudc.read(addr)
        } else if (UART..UART + UART_SIZE).contains(&addr) {
            self.interrupts_changed = true;
            self.uart.read(addr - UART)
        } else if (UARTA..UARTA + UART_SIZE).contains(&addr) {
            self.interrupts_changed = true;
            self.uarta.read(addr - UARTA, self.now)
        } else if addr == uart::FIXTURE_RESET && self.firmware.is_none() {
            self.uarta
                .reset_asserted()
                .map(u32::from)
                .ok_or(Fault::Unmapped)?
        } else if (tcu::AON_BASE..tcu::AON_BASE + tcu::AON_SIZE).contains(&addr) {
            self.tcu.aon_read(addr - tcu::AON_BASE)
        } else if pmc::Scratch::contains(addr) {
            self.pmc_scratch.read(addr)
        } else if (hsp::BASE..hsp::BASE + hsp::SIZE).contains(&addr) {
            let offset = addr - hsp::BASE;
            match (self.tcu.top0_read(offset), &self.firmware) {
                (Some(value), _) => value,
                (None, Some(firmware)) => firmware.hsp.read(offset),
                // without the BPMP the doorbells have no peer: they read as reset
                (None, None) => hsp::Hsp::default().read(offset),
            }
        } else if self.gpu_node && host1x::contains(addr) {
            self.host1x.read(addr)
        } else if self.gpu_bar_accessible(addr, gpu::BAR0) {
            self.gpu.read(addr - gpu::BAR0, self.now, &mut self.ram)
        } else if self.gpu_bar_accessible(addr, gpu::BAR1) {
            self.gpu.bar1_read(addr - gpu::BAR1, &mut self.ram)
        } else {
            return Err(Fault::Unmapped);
        })
    }

    fn device_write(&mut self, addr: u64, value: u32) -> Result<(), Fault> {
        if (GICD..GICD + GICD_SIZE).contains(&addr) {
            self.gic.dist_write(addr - GICD, value);
        } else if (GICR..GICR + GICR_SIZE).contains(&addr) {
            self.gic.redist_write(addr - GICR, value);
        } else if let Some(xhci) = self.xhci.as_mut().filter(|_| (XHCI..XHCI + XHCI_SIZE).contains(&addr)) {
            self.interrupts_changed = true;
            let mut dma = peripherals::dma::Dma { ram: &mut self.ram, base: RAM_BASE };
            xhci.write(addr - XHCI, value, &mut dma, &mut self.usb);
        } else if let Some(xudc) = self.xudc.as_mut().filter(|_| xudc::contains(addr)) {
            let mut dma = peripherals::dma::Dma { ram: &mut self.ram, base: RAM_BASE };
            xudc.write(addr, value, &mut dma);
        } else if (UART..UART + UART_SIZE).contains(&addr) {
            self.uart.write(addr - UART, value);
        } else if (UARTA..UARTA + UART_SIZE).contains(&addr) {
            self.uarta.write(addr - UARTA, value, self.now);
        } else if addr == uart::FIXTURE_RESET && self.uarta.high_speed() && self.firmware.is_none()
        {
            self.uarta.set_reset(value & 1 != 0);
        } else if let Some(power) = self.power.as_mut().filter(|_| power::Power::contains(addr)) {
            power.write(addr, value, self.now);
        } else if (tcu::AON_BASE..tcu::AON_BASE + tcu::AON_SIZE).contains(&addr) {
            // the console's output buffer is the PL011's: both consoles feed the one host console
            let bytes = self.tcu.aon_write(addr - tcu::AON_BASE, value);
            self.uart.out.extend_from_slice(&bytes);
        } else if pmc::Scratch::contains(addr) {
            self.pmc_scratch.write(addr, value);
        } else if (hsp::BASE..hsp::BASE + hsp::SIZE).contains(&addr) {
            let offset = addr - hsp::BASE;
            // TOP0's shared mailboxes are the TCU's; the doorbells reach the BPMP, if any
            if !self.tcu.top0_write(offset, value) {
                if let Some(firmware) = self.firmware.as_mut() {
                    if let Some(power) = self.power.as_mut() {
                        // the firmware reads its sensors
                        power.advance(self.now);
                        firmware.bpmp.temps = power.temps();
                    }
                    if firmware.hsp.write(offset, value)
                        && firmware.bpmp.service(&mut self.uarta, &mut self.gpu)
                    {
                        firmware.hsp.ring_ccplex();
                    }
                }
            }
        } else if self.mss_nvlink.write(addr, value) {
            return Ok(());
        } else if self.gpu_node && host1x::contains(addr) {
            self.host1x.write(addr, value);
        } else if self.gpu_bar_accessible(addr, gpu::BAR0) {
            self.gpu.write(
                addr - gpu::BAR0,
                value,
                &mut self.ram,
                &mut self.host1x,
                self.now,
            );
        } else if self.gpu_bar_accessible(addr, gpu::BAR1) {
            self.gpu.bar1_write(addr - gpu::BAR1, value, &mut self.ram);
        } else {
            return Err(Fault::Unmapped);
        }
        self.interrupts_changed = true;
        Ok(())
    }

    /// The fuse block is in the device tree: the GPU's driver and the USB pad controller read
    /// their calibration through it.
    fn fuse_node(&self) -> bool {
        self.gpu_node || self.xudc.is_some()
    }

    fn gpu_bar_accessible(&self, addr: u64, base: u64) -> bool {
        (base..base + gpu::SIZE).contains(&addr)
            && self
                .firmware
                .as_ref()
                .is_none_or(|firmware| firmware.bpmp.gpu_available())
    }

    /// The devices' time-driven work at `now` (the network, the xHCI host) and their interrupt
    /// lines to the GIC; the cores' timers are the machine's.
    fn service(&mut self, now: u64) {
        if let Some(firmware) = &self.firmware {
            self.gic.set_line((hsp::SPI + 32) as usize, firmware.hsp.irq());
        }
        for (spi, level) in self.tcu.lines() {
            self.gic.set_line((spi + 32) as usize, level);
        }
        self.pump_network(now);
        self.pump_wifi(now);
        self.pump_ethernet(now);
        if let Some(pcie) = self.pcie.as_mut() {
            pcie.tick(now, &mut self.ram);
            self.gic.set_line((pcie::C1.msi_spi + 32) as usize, pcie.msi_irq());
            self.gic.set_line((pcie::C1.intr_spi + 32) as usize, pcie.intx_irq());
        }
        if let Some(power) = self.power.as_mut() {
            power.advance(now);
            self.gic.set_line((power::I2C2_SPI + 32) as usize, power.i2c_irq());
        }
        if let Some(xhci) = self.xhci.as_mut() {
            let mut dma = peripherals::dma::Dma { ram: &mut self.ram, base: RAM_BASE };
            xhci.tick(now, &mut dma, &mut self.usb);
            let irq = xhci.irq();
            self.gic.set_line((XHCI_SPI + 32) as usize, irq);
        }
        if let Some(xudc) = self.xudc.as_mut() {
            let mut dma = peripherals::dma::Dma { ram: &mut self.ram, base: RAM_BASE };
            xudc.tick(now, &mut dma);
            self.gic.set_line((xudc::SPI + 32) as usize, xudc.irq());
        }
        self.gic.set_line((UART_SPI + 32) as usize, self.uart.irq());
        self.gic.set_line((UARTA_SPI + 32) as usize, self.uarta.irq(now));
        self.gic.set_line((gpu::GSP_STALL_SPI + 32) as usize, self.gpu.stall_irq());
        self.gic.set_line((gpu::NONSTALL_SPI + 32) as usize, self.gpu.nonstall_irq());
        if self.gpu_node {
            let mask = self.host1x.irq_mask();
            for index in 0..host1x::IRQ_COUNT {
                self.gic.set_line(host1x::FIRST_IRQ + index, mask & (1 << index) != 0);
            }
        }
    }

    /// The devices' next timed event after `now` (ns): the rover UART's receive timeout, xHCI
    /// work, the network's next poll.
    fn next_event(&self, now: u64) -> Option<u64> {
        self.uarta
            .next_event(now)
            .into_iter()
            .chain(self.xhci.as_ref().and_then(|x| x.next_event(&self.usb)))
            .chain(self.xudc.as_ref().and_then(|x| x.next_event()))
            .chain((self.net.is_some() && self.usb.net.as_ref().is_some_and(|n| n.up())).then_some(self.net_next))
            .chain((self.wifi_net.is_some() && self.wifi_joined()).then_some(self.wifi_next))
            .chain(self.pcie.as_ref().and_then(|p| p.next_event()))
            .chain(self.ethernet_next_event())
            .min()
    }

    fn wifi_joined(&self) -> bool {
        self.wifi_joined
    }

    /// Exchange the Wi-Fi card's Ethernet frames with the network behind its access point:
    /// what the guest sent goes out at once, the network is polled every millisecond with NAT
    /// (10 ms without) while the card is joined.
    fn pump_wifi(&mut self, now: u64) {
        let (Some(pcie), Some(net)) = (self.pcie.as_mut(), self.wifi_net.as_mut()) else { return };
        let now_us = now / 1000;
        let poll = now >= self.wifi_next;
        let joined = pcie
            .with_card(&mut self.ram, |card: &mut peripherals::bcm4350::Bcm4350, port| {
                let mut replies = Vec::new();
                for frame in card.take_transmitted() {
                    replies.extend(net.handle(&frame, now_us));
                }
                let joined = card.joined().is_some();
                if joined && poll {
                    replies.extend(net.poll(now_us));
                }
                for frame in replies {
                    card.receive(&frame, port);
                }
                joined
            })
            .unwrap_or(false);
        if poll {
            self.wifi_next = now + if net.nat.is_some() { 1_000_000 } else { 10_000_000 };
        }
        self.wifi_joined = joined;
    }

    /// Exchange frames between the USB Ethernet adapter and the network: what the guest sent goes
    /// out at once, the network is polled every millisecond with NAT (10 ms without).
    fn pump_network(&mut self, now: u64) {
        let (Some(net), Some(dev)) = (self.net.as_mut(), self.usb.net.as_mut()) else { return };
        let now_us = now / 1000;
        for frame in dev.take_tx() {
            dev.deliver(net.handle(&frame, now_us));
        }
        if now >= self.net_next {
            dev.deliver(net.poll(now_us));
            self.net_next = now + if net.nat.is_some() { 1_000_000 } else { 10_000_000 };
        }
    }

    fn sram_offset(addr: u64, size: usize) -> Option<usize> {
        let offset = addr.checked_sub(bpmp::SRAM)?;
        (offset.checked_add(size as u64)? <= bpmp::SRAM_SIZE).then_some(offset as usize)
    }

    fn read<const N: usize>(&mut self, addr: u64) -> Result<[u8; N], Fault> {
        let mut bytes = [0; N];
        if let Some(offset) = self.ram_offset(addr, N) {
            bytes.copy_from_slice(&self.ram[offset..offset + N]);
        } else if let Some(offset) = Self::sram_offset(addr, N) {
            let firmware = self.firmware.as_ref().ok_or(Fault::Unmapped)?;
            bytes.copy_from_slice(&firmware.bpmp.sram[offset..offset + N]);
        } else if let Some(pcie) = self.pcie.as_mut().filter(|p| p.contains(addr)) {
            // reads have no side effects on the lines today; a card's read that changed
            // one (or a power change seen now) still gets its service pass
            let lines = (pcie.msi_irq(), pcie.intx_irq());
            pcie.powered = self.firmware.as_ref().is_some_and(|f| f.bpmp.pcie_available(pcie::C1.controller));
            pcie.now = self.now;
            let value = pcie.read(addr, N, &mut self.ram);
            bytes.copy_from_slice(&value.to_le_bytes()[..N]);
            self.interrupts_changed |= (pcie.msi_irq(), pcie.intx_irq()) != lines;
        } else if let Some(pcie) = eth::controller(&mut self.eth, &self.firmware, self.now, addr) {
            let lines = (pcie.msi_irq(), pcie.intx_irq());
            let value = pcie.read(addr, N, &mut self.ram);
            bytes.copy_from_slice(&value.to_le_bytes()[..N]);
            self.interrupts_changed |= (pcie.msi_irq(), pcie.intx_irq()) != lines;
        } else if N == 8 && addr.is_multiple_of(8) {
            bytes[..4].copy_from_slice(&self.device_read(addr)?.to_le_bytes());
            bytes[4..].copy_from_slice(&self.device_read(addr + 4)?.to_le_bytes());
        } else if N <= 4 && (addr as usize & 3) + N <= 4 {
            let word = self.device_read(addr & !3)?.to_le_bytes();
            let offset = addr as usize & 3;
            bytes.copy_from_slice(&word[offset..offset + N]);
        } else {
            return Err(Fault::Unmapped);
        }
        Ok(bytes)
    }

    fn write<const N: usize>(&mut self, addr: u64, bytes: [u8; N]) -> Result<(), Fault> {
        if let Some(offset) = self.ram_offset(addr, N) {
            self.ram[offset..offset + N].copy_from_slice(&bytes);
        } else if let Some(offset) = Self::sram_offset(addr, N) {
            let firmware = self.firmware.as_mut().ok_or(Fault::Unmapped)?;
            firmware.bpmp.sram[offset..offset + N].copy_from_slice(&bytes);
        } else if let Some(pcie) = self.pcie.as_mut().filter(|p| p.contains(addr)) {
            pcie.powered = self.firmware.as_ref().is_some_and(|f| f.bpmp.pcie_available(pcie::C1.controller));
            pcie.now = self.now;
            let mut value = [0; 8];
            value[..N].copy_from_slice(&bytes);
            pcie.write(addr, u64::from_le_bytes(value), N, &mut self.ram);
            self.interrupts_changed = true;
        } else if let Some(pcie) = eth::controller(&mut self.eth, &self.firmware, self.now, addr) {
            let mut value = [0; 8];
            value[..N].copy_from_slice(&bytes);
            pcie.write(addr, u64::from_le_bytes(value), N, &mut self.ram);
            self.interrupts_changed = true;
        } else if N == 8 && addr.is_multiple_of(8) {
            self.device_write(addr, u32::from_le_bytes(bytes[..4].try_into().unwrap()))?;
            self.device_write(addr + 4, u32::from_le_bytes(bytes[4..].try_into().unwrap()))?;
        } else if N <= 4 && (addr as usize & 3) + N <= 4 {
            let aligned = addr & !3;
            let offset = addr as usize & 3;
            let mut word = if N == 4
                || (UART..UART + UART_SIZE).contains(&addr)
                || (UARTA..UARTA + UART_SIZE).contains(&addr)
            {
                [0; 4]
            } else {
                // Linux uses byte writes for the GIC priority registers.
                self.device_read(aligned)?.to_le_bytes()
            };
            word[offset..offset + N].copy_from_slice(&bytes);
            self.device_write(aligned, u32::from_le_bytes(word))?;
        } else {
            return Err(Fault::Unmapped);
        }
        Ok(())
    }
}

macro_rules! bus_access {
    ($read:ident, $write:ident, $ty:ty) => {
        fn $read(&mut self, addr: u64) -> Result<$ty, Fault> {
            self.read(addr).map(<$ty>::from_le_bytes)
        }

        fn $write(&mut self, addr: u64, value: $ty) -> Result<(), Fault> {
            self.write(addr, value.to_le_bytes())
        }
    };
}

impl Bus for Soc {
    bus_access!(read8, write8, u8);
    bus_access!(read16, write16, u16);
    bus_access!(read32, write32, u32);
    bus_access!(read64, write64, u64);

    fn read_sysreg(&mut self, key: u32) -> Option<u64> {
        let result = self.gic.sys_read(key);
        self.interrupts_changed |= result.is_some();
        result
    }

    fn write_sysreg(&mut self, key: u32, value: u64) -> bool {
        let handled = self.gic.sys_write(key, value);
        self.interrupts_changed |= handled;
        handled
    }
}

// Observed on an Orin Nano running all six cores. Aff2 selects the cluster.
pub const AFFINITIES: [u64; 6] = [0, 0x100, 0x200, 0x300, 0x10200, 0x10300];
const QUANTUM_NS: u64 = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreState {
    Off,
    Running,
    Wfi,
    Wfe,
}

pub struct Machine {
    /// the host threads of `--threads multi`; first, so that they are stopped and joined before
    /// the cores and the SoC they point into are dropped
    #[cfg(not(target_arch = "wasm32"))]
    mt: Option<mt::Mt>,
    pub cpus: Vec<Cpu>,
    pub state: Vec<CoreState>,
    soc: Soc,
    current: usize,
    now: u64,
    breakpoint: emu_core::debug::Breakpoints,
    exception_streak: Vec<u32>,
    pub interrupts: u64,
    display: bool,
    /// run the cores on their own host threads (`--threads multi`: faster, not repeatable;
    /// `mt.rs`); a debugger's breakpoints, watchpoints and steps run on one thread
    pub multi: bool,
}

impl Machine {
    pub fn new(ram_bytes: usize, cores: usize) -> Result<Self, String> {
        Self::with_uart_mode(ram_bytes, cores, false)
    }

    pub fn with_uart_mode(
        ram_bytes: usize,
        cores: usize,
        high_speed_uart: bool,
    ) -> Result<Self, String> {
        if !(256 << 20..=4096u64 << 20).contains(&(ram_bytes as u64)) {
            return Err("Orin Nano direct boot needs 256–4096 MiB of RAM".into());
        }
        if !(1..=AFFINITIES.len()).contains(&cores) {
            return Err("Orin Nano requires --smp between 1 and 6".into());
        }
        let mut soc = Soc {
            ram: vec![0; ram_bytes],
            gic: Gic::with_affinities_and_intids(&AFFINITIES[..cores], 512),
            uart: Pl011::new(),
            uarta: UartA::new(high_speed_uart),
            gpu: gpu::Gpu::default(),
            host1x: host1x::Host1x::default(),
            mss_nvlink: Default::default(),
            gpu_node: false,
            gpu_qt: false,
            firmware: None,
            power: None,
            tcu: Default::default(),
            console_tcu: false,
            pmc_scratch: Default::default(),
            xhci: None,
            usb: Default::default(),
            xudc: None,
            net: None,
            net_next: 0,
            pcie: None,
            wifi_net: None,
            wifi_next: 0,
            wifi_joined: false,
            eth: None,
            now: 0,
            interrupts_changed: true,
        };
        let code_pages = Cpu::code_page_map(ram_bytes as u64);
        let cpus = AFFINITIES[..cores]
            .iter()
            .map(|&affinity| {
                let mut cpu = Cpu::new();
                cpu.profile = CpuProfile::CORTEX_A78AE;
                cpu.sys.mpidr = 0x0100_0000 | affinity;
                cpu.sys.cntfrq = COUNTER_HZ;
                cpu.ram = soc.ram.as_mut_ptr();
                cpu.ram_len = ram_bytes as u64;
                cpu.ram_base = RAM_BASE;
                cpu.code_pages = Some(code_pages.clone());
                cpu.firmware_calls_to_host = true;
                cpu
            })
            .collect();
        let mut state = vec![CoreState::Off; cores];
        state[0] = CoreState::Running;
        Ok(Self {
            cpus,
            state,
            soc,
            current: 0,
            now: 0,
            breakpoint: Default::default(),
            exception_streak: vec![0; cores],
            interrupts: 0,
            display: false,
            multi: false,
            #[cfg(not(target_arch = "wasm32"))]
            mt: None,
        })
    }

    pub fn enable_bpmp(&mut self) {
        self.soc.firmware.get_or_insert_with(Firmware::default);
        let cores = self.cpus.len();
        self.soc.power.get_or_insert_with(|| power::Power::new(cores));
    }

    /// The GA10B as on a production module: secure fuses, the ACR, the light-secure falcons and
    /// the PMU, so nvgpu takes its silicon path (with devfreq).
    pub fn enable_gpu(&mut self) {
        self.enable_bpmp();
        self.soc.gpu_node = true;
        self.soc.gpu_qt = false;
        self.soc.gpu.set_silicon(true);
    }

    /// The GA10B on NVIDIA's QT pre-silicon platform: nvgpu boots the falcons non-secure and
    /// without the PMU (and without devfreq).
    pub fn enable_gpu_qt(&mut self) {
        self.enable_gpu();
        self.soc.gpu_qt = true;
        self.soc.gpu.set_silicon(false);
    }

    /// An xHCI host with nothing plugged in; `attach_usb_drive` and `attach_camera` add devices.
    /// Five USB 2.0 root ports (one device each, no hub model) and four USB 3.0 ones (empty).
    pub fn enable_usb(&mut self) {
        if self.soc.xhci.is_none() {
            self.soc.xhci = Some(peripherals::xhci::Xhci::new(peripherals::xhci::Layout { usb2: 0..5, usb3: 5..9 }));
            self.plug_usb();
        }
    }

    pub fn usb_enabled(&self) -> bool {
        self.soc.xhci.is_some()
    }

    /// Plug a USB drive in (port 1).
    pub fn attach_usb_drive(&mut self, disk: Box<dyn emu_core::disk::Disk + Send>) {
        self.soc.usb.storage = Some(emu_core::usb::Storage::new(disk));
        self.enable_usb();
        self.plug_usb();
    }

    /// Plug a USB webcam in (port 2).
    pub fn attach_camera(&mut self, camera: emu_core::usb::Camera) {
        self.soc.usb.camera = Some(camera);
        self.enable_usb();
        self.plug_usb();
    }

    /// Plug a USB Ethernet adapter (CDC-ECM, port 3) into sbc-net's virtual network (DHCP, DNS,
    /// ICMP, as on the other boards); `nat` also relays guest TCP/UDP to the host's network
    /// (native builds only).
    pub fn connect_usb_network(&mut self, nat: bool, log: bool) {
        #[allow(unused_mut)]
        let mut net = sbc_net::net::VirtualNet::new(log);
        #[cfg(not(target_arch = "wasm32"))]
        if nat {
            net.nat = Some(sbc_net::nat::Nat::new(log));
        }
        let _ = nat;
        self.soc.net = Some(net);
        self.soc.usb.net = Some(emu_core::usb::Net::new());
        self.enable_usb();
        self.plug_usb();
    }

    /// A Wi-Fi card in the M.2 Key E slot on PCIe controller C1 (a Broadcom BCM4350, which
    /// the image's brcmfmac drives as wlan0), seeing `networks` as its access points, with
    /// sbc-net's virtual network (DHCP, DNS, ICMP; `nat` also relays TCP/UDP to the host's
    /// network, native builds only) behind them. Needs the BPMP (the controller's clock,
    /// resets, power and UPHY).
    pub fn connect_wifi(&mut self, networks: Vec<peripherals::bcm43455::Network>, nat: bool, log: bool) {
        self.enable_bpmp();
        let mut card = peripherals::bcm4350::Bcm4350::new([0x02, 0x90, 0x4c, 0x43, 0x50, 0x01]);
        card.set_networks(networks);
        self.soc.pcie = Some(pcie::Pcie::new(&pcie::C1, Some(Box::new(card))));
        #[allow(unused_mut)]
        let mut net = sbc_net::net::VirtualNet::new(log);
        #[cfg(not(target_arch = "wasm32"))]
        if nat {
            net.nat = Some(sbc_net::nat::Nat::new(log));
        }
        let _ = nat;
        self.soc.wifi_net = Some(net);
    }

    pub fn wifi_enabled(&self) -> bool {
        self.soc.pcie.is_some()
    }

    /// Forward a host TCP address to a guest port (needs a network with NAT: the onboard
    /// Ethernet's, else the USB adapter's, else the Wi-Fi's). `listener` is bound by the caller,
    /// once per run: the serial runner builds a new machine on a guest reboot while the old one
    /// still exists, so binding the port again would fail.
    pub fn forward_tcp(&mut self, listener: std::net::TcpListener, guest_port: u16) -> Result<(), String> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let net = if self.soc.eth.is_some() {
                self.ethernet_net()
            } else if self.soc.net.is_some() {
                self.soc.net.as_mut()
            } else {
                self.soc.wifi_net.as_mut()
            };
            let nat = net.and_then(|n| n.nat.as_mut()).ok_or("port forwarding needs a network with NAT")?;
            nat.add_forward_listener(listener, guest_port).map_err(|e| e.to_string())
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (listener, guest_port);
            Err("port forwarding needs host sockets".into())
        }
    }

    /// Plug a USB serial port in (CDC-ACM, port 4: `/dev/ttyACM0`).
    pub fn attach_usb_serial(&mut self, serial: emu_core::usb::Serial) {
        self.soc.usb.serial = Some(serial);
        self.enable_usb();
        self.plug_usb();
    }

    /// Bytes for the guest on the USB serial port (dropped while the guest has not opened it).
    pub fn usb_serial_input(&mut self, bytes: &[u8]) {
        if let Some(s) = self.soc.usb.serial.as_mut() {
            s.push_rx(bytes);
        }
    }

    /// How many bytes `usb_serial_input` keeps now (0 without a USB serial port).
    pub fn usb_serial_room(&self) -> usize {
        self.soc.usb.serial.as_ref().map_or(0, |s| s.room())
    }

    /// What the guest wrote to the USB serial port since the last call.
    pub fn take_usb_serial_output(&mut self) -> Vec<u8> {
        self.soc.usb.serial.as_mut().map(|s| s.take_tx()).unwrap_or_default()
    }

    /// Plug a USB sound card in (UAC1 speaker and microphone, port 5).
    pub fn attach_usb_audio(&mut self, audio: emu_core::usb::Audio) {
        self.soc.usb.audio = Some(audio);
        self.enable_usb();
        self.plug_usb();
    }

    /// Keep what the guest plays on the USB sound card (for `take_usb_audio`); false: none plugged in.
    pub fn capture_usb_audio(&mut self) -> bool {
        self.soc.usb.audio.as_mut().map(|a| a.keep_output = true).is_some()
    }

    /// The USB sound card's playback rate and the stereo samples played since the last call.
    pub fn take_usb_audio(&mut self) -> (u32, Vec<i16>) {
        self.soc.usb.audio.as_mut().map(|a| a.take_output()).unwrap_or_default()
    }

    /// Plug a PC into the USB-C device-mode port: the XUDC and the pad controller appear in the
    /// device tree (they need BPMP's clocks, resets and power domains), and the PC enumerates the
    /// board's gadget once Linux sets one up (`usb_pc.rs`).
    pub fn attach_usb_device_pc(&mut self, log: bool) {
        self.enable_bpmp();
        self.soc.xudc.get_or_insert_with(|| Box::new(xudc::Xudc::new(usb_pc::Pc::new(log))));
    }

    pub fn usb_device_enabled(&self) -> bool {
        self.soc.xudc.is_some()
    }

    /// Forward connections accepted on a host TCP `listener` to a TCP port of the board's
    /// 192.168.55.1, through the device-mode port's network (the PC connects once it has its DHCP
    /// lease). As for `forward_tcp`, the caller binds the port once per run and hands each
    /// machine a clone: a guest reboot builds the new machine while the old one still holds it.
    pub fn forward_usb_device_tcp(&mut self, listener: std::net::TcpListener, guest_port: u16) -> Result<(), String> {
        let xudc = self.soc.xudc.as_mut().ok_or("the USB device port is not enabled")?;
        #[cfg(not(target_arch = "wasm32"))]
        {
            xudc.pc.net.nat.add_forward_listener(listener, guest_port).map_err(|e| e.to_string())
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (xudc, listener, guest_port);
            Err("port forwarding needs host sockets".into())
        }
    }

    /// A terminal is attached to the PC's serial port (or went away): the PC reads the board's
    /// gadget serial port only meanwhile.
    pub fn set_usb_device_serial_open(&mut self, open: bool) {
        if let Some(x) = self.soc.xudc.as_mut().filter(|x| x.pc.serial_open != open) {
            x.pc.serial_open = open;
            // the gadget's queued IN transfer is served now
            self.soc.interrupts_changed = true;
        }
    }

    /// What the board wrote to its gadget serial port (`/dev/ttyGS0`) since the last call.
    pub fn take_usb_device_serial_output(&mut self) -> Vec<u8> {
        self.soc.xudc.as_mut().map(|x| std::mem::take(&mut x.pc.serial_rx)).unwrap_or_default()
    }

    /// Bytes the PC types into the board's gadget serial port; false while the PC has no
    /// serial port (not enumerated yet, or no ACM function).
    pub fn usb_device_serial_input(&mut self, bytes: &[u8]) -> bool {
        let sent = self.soc.xudc.as_mut().is_some_and(|x| x.pc.serial_write(bytes));
        self.soc.interrupts_changed |= sent;
        sent
    }

    /// The PC's DHCP lease on the device-mode link, once it has one.
    pub fn usb_device_lease(&self) -> Option<[u8; 4]> {
        self.soc.xudc.as_ref().and_then(|x| x.pc.net.ip.filter(|_| x.pc.net.bound()))
    }

    fn plug_usb(&mut self) {
        use emu_core::usb::DevId;
        let devs = [
            self.soc.usb.storage.is_some().then_some(DevId::Storage),
            self.soc.usb.camera.is_some().then_some(DevId::Camera),
            self.soc.usb.net.is_some().then_some(DevId::Net),
            self.soc.usb.serial.is_some().then_some(DevId::Serial),
            self.soc.usb.audio.is_some().then_some(DevId::Audio),
        ];
        if let Some(xhci) = self.soc.xhci.as_mut() {
            xhci.attach(&devs);
        }
    }

    pub fn enable_display(&mut self) {
        self.display = true;
    }

    pub fn display_size(&self) -> Option<(u32, u32)> {
        self.display.then_some(DISPLAY_SIZE)
    }

    pub fn render(&self, out: &mut Vec<u8>) -> Option<(u32, u32)> {
        let (width, height) = self.display_size()?;
        let start = (FRAMEBUFFER - RAM_BASE) as usize;
        let size = (width * height * 4) as usize;
        // (no picture once `free_ram` has given the RAM back)
        let input = self.soc.ram.get(start..start + size)?;
        out.resize(size, 0);
        for (output, input) in out.chunks_exact_mut(4).zip(input.chunks_exact(4)) {
            output.copy_from_slice(&[input[2], input[1], input[0], 255]);
        }
        Some((width, height))
    }

    /// Give the guest RAM back to the host before this machine is dropped: a reboot in the
    /// browser frees it before building the next machine, so it needs one guest RAM, not two
    /// (wasm32 memory stops at 4 GiB). The machine must not run again; it still renders (no
    /// picture) and takes serial input.
    pub fn free_ram(&mut self) {
        self.soc.ram = Vec::new();
    }

    pub fn gpu_submissions(&self) -> u64 {
        self.soc.gpu.submissions()
    }

    pub fn set_jit(&mut self, enabled: bool) -> bool {
        for cpu in &mut self.cpus {
            cpu.jit_off = !enabled;
        }
        enabled && self.cpus[self.current].enable_jit()
    }

    pub fn current_core(&self) -> usize {
        self.current
    }

    pub fn now(&self) -> u64 {
        self.now
    }

    pub fn instret(&self) -> u64 {
        self.cpus.iter().map(|cpu| cpu.instret).sum()
    }

    pub fn serial_room(&self) -> bool {
        if self.soc.console_tcu {
            self.soc.tcu.rx_room()
        } else {
            self.soc.uart.rx_room()
        }
    }

    /// Route console input to the TCU (ttyTCU0) instead of the PL011; output from both always
    /// reaches the console. `boot::boot_linux` sets it from the command line.
    pub fn set_console_tcu(&mut self, tcu: bool) {
        self.soc.console_tcu = tcu;
    }

    pub fn serial_input(&mut self, byte: u8) -> bool {
        if !self.serial_room() {
            return false;
        }
        if self.soc.console_tcu {
            self.soc.tcu.push_rx(byte);
        } else {
            self.soc.uart.push_rx(byte);
        }
        self.soc.interrupts_changed = true;
        true
    }

    pub fn serial_output(&self) -> &[u8] {
        &self.soc.uart.out
    }

    pub fn take_serial_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.soc.uart.out)
    }

    /// Deliver a byte to the rover's UART, retaining it at the peer on backpressure.
    pub fn rover_uart_input(&mut self, byte: u8) -> bool {
        let accepted = self.soc.uarta.push_rx(byte, self.now);
        self.soc.interrupts_changed |= accepted;
        accepted
    }

    pub fn take_rover_uart_output(&mut self) -> Vec<u8> {
        self.soc.uarta.take_output()
    }

    fn next_event(&self) -> Option<u64> {
        self.cpus
            .iter()
            .zip(&self.state)
            .filter(|(_, state)| **state != CoreState::Off)
            .flat_map(|(cpu, _)| {
                let sys = &cpu.sys;
                [(sys.ptimer, 0), (sys.vtimer, sys.cntvoff)]
            })
            .filter(|(timer, _)| timer.ctl & 3 == 1)
            // 31.25 MHz is one count per 32 ns.
            .map(|(timer, offset)| timer.cval.wrapping_add(offset).saturating_mul(32))
            .filter(|&deadline| deadline > self.now)
            .chain(self.soc.next_event(self.now))
            .min()
    }

    /// Tell the power model which cores are executing from now on (it accounts each core's
    /// executing time between the changes).
    fn note_states(&mut self) {
        if let Some(power) = self.soc.power.as_mut() {
            let busy = self.state.iter().enumerate().filter(|(_, s)| **s == CoreState::Running);
            power.set_busy(busy.fold(0, |mask, (core, _)| mask | 1 << core), self.now);
        }
    }

    fn update_interrupts(&mut self) {
        // (a core that went to sleep since the last call did so in the meantime, at the latest now)
        self.note_states();
        self.soc.service(self.now);
        for (core, (cpu, state)) in self.cpus.iter_mut().zip(&mut self.state).enumerate() {
            if *state == CoreState::Off {
                continue;
            }
            Self::catch_up(cpu, self.now);
            cpu.refresh_counter();
            let sys = &mut cpu.sys;
            sys.timers_changed = false;
            self.soc.gic.set_ppi(core, 30, sys.ptimer.firing(sys.cnt));
            self.soc.gic.set_ppi(
                core,
                27,
                sys.vtimer.firing(sys.cnt.wrapping_sub(sys.cntvoff)),
            );
            let irq = self.soc.gic.irq_out(core);
            cpu.set_irq(irq, false);
            if irq {
                *state = CoreState::Running;
            }
        }
        self.note_states();
        self.soc.interrupts_changed = false;
    }

    fn catch_up(cpu: &mut Cpu, now: u64) {
        if now > cpu.now_ns() {
            cpu.sys.time_base_ns = now;
            cpu.sys.time_base_instret = cpu.instret;
        }
    }

    pub fn idle_until(&mut self, deadline: u64) {
        self.now = self.now.max(deadline);
        self.update_interrupts();
    }

    fn switch_to(&mut self, core: usize) {
        if self.current != core {
            let previous = self.current;
            let [old, next] = self.cpus.get_disjoint_mut([previous, core]).unwrap();
            old.hand_jit_to(next);
            old.clear_exclusive();
            self.current = core;
            self.soc.gic.cur = core;
        }
        Self::catch_up(&mut self.cpus[core], self.now);
    }

    /// Run up to `budget` instructions over all cores (with `multi`, about 10 ms of host time
    /// on a thread per core instead).
    pub fn run(&mut self, budget: u64) -> Stop {
        let debugging = !self.breakpoint.at.is_empty() || !self.cpus[0].watch.is_empty();
        #[cfg(not(target_arch = "wasm32"))]
        if self.multi && !debugging {
            return self.run_threaded(std::time::Duration::from_millis(10));
        }
        self.single_thread();
        let mut remaining = budget;
        let mut attempts = budget;
        while remaining != 0 && attempts != 0 {
            self.update_interrupts();
            // WFE is also allowed to return spuriously. Giving a parked core a
            // new turn lets it recheck the condition after another core runs.
            for state in &mut self.state {
                if *state == CoreState::Wfe {
                    *state = CoreState::Running;
                }
            }
            let count = self.cpus.len();
            let next = (1..=count)
                .map(|offset| (self.current + offset) % count)
                .find(|&core| {
                    self.state[core] == CoreState::Running && self.breakpoint.may_run(core)
                });
            let Some(core) = next else {
                let deadline = self
                    .next_event()
                    .unwrap_or(self.now.saturating_add(10_000_000));
                return Stop::Idle(deadline);
            };
            self.switch_to(core);
            let slice_end = self.now.saturating_add(QUANTUM_NS);
            let mut deadline = self.next_event().unwrap_or(u64::MAX);
            while self.state[core] == CoreState::Running
                && self.now < slice_end
                && remaining != 0
                && attempts != 0
            {
                if self.soc.interrupts_changed
                    || self.cpus[core].sys.timers_changed
                    || self.now >= deadline
                {
                    self.update_interrupts();
                    deadline = self.next_event().unwrap_or(u64::MAX);
                }
                let cpu = &mut self.cpus[core];
                if self.breakpoint.hit(core, cpu.pc) {
                    return Stop::Breakpoint(core);
                }
                let before = cpu.instret;
                let max_instructions = deadline.min(slice_end).saturating_sub(self.now);
                cpu.chain_until = before.saturating_add(remaining.min(max_instructions));
                attempts -= 1;
                let stop = self.execute(core, debugging);
                remaining = remaining.saturating_sub(self.cpus[core].instret - before);
                if let Some(stop) = stop {
                    return stop;
                }
            }
        }
        Stop::Budget
    }

    /// Back on one thread after a threaded run (a debugger is attached): turn-taking
    /// semantics again.
    fn single_thread(&mut self) {
        if self.cpus[0].mt {
            for cpu in &mut self.cpus {
                cpu.mt = false;
            }
        }
    }

    fn execute(&mut self, core: usize, interpreting: bool) -> Option<Stop> {
        let jit_off = self.cpus[core].jit_off;
        self.cpus[core].jit_off |= interpreting;
        self.soc.now = self.now;
        let result = self.cpus[core].step(&mut self.soc);
        let watch_hit = self.cpus[core].watch_hit.take();
        self.cpus[core].jit_off = jit_off;
        self.now = self.now.max(self.cpus[core].now_ns());
        if let Some(op) = self.cpus[core].tlbi_bcast.take() {
            for (index, cpu) in self.cpus.iter_mut().enumerate() {
                if index != core {
                    cpu.tlb_invalidate(op);
                }
            }
        }
        if let Some(op) = self.cpus[core].ic_bcast.take() {
            for (index, cpu) in self.cpus.iter_mut().enumerate() {
                if index != core {
                    cpu.jit_invalidate(op);
                }
            }
        }
        match result {
            Ok(()) => {
                self.exception_streak[core] = 0;
                if let Some((addr, kind)) = watch_hit {
                    return Some(Stop::Watchpoint(core, addr, kind));
                }
            }
            Err(Trap::Interrupt(..)) => {
                self.interrupts += 1;
                self.soc.interrupts_changed = true;
            }
            Err(Trap::Exception(..)) => {
                self.exception_streak[core] += 1;
                if self.exception_streak[core] >= 1_000_000 {
                    self.exception_streak[core] = 0;
                    let el = self.cpus[core].el as usize;
                    return Some(Stop::ExceptionStorm {
                        pc: self.cpus[core].pc,
                        esr: self.cpus[core].esr[el],
                        elr: self.cpus[core].elr[el],
                        far: self.cpus[core].far[el],
                        el: self.cpus[core].el,
                    });
                }
            }
            Err(Trap::Wait) if !self.cpus[core].irq => {
                self.state[core] = if self.cpus[core].last_wfe {
                    CoreState::Wfe
                } else {
                    CoreState::Wfi
                };
            }
            Err(Trap::Wait) => {}
            Err(Trap::HostCall(_)) => return self.psci(core),
            Err(Trap::Unimplemented(pc, word)) => return Some(Stop::Unimplemented(pc, word)),
            Err(Trap::Hlt(code)) => return Some(Stop::Hlt(code)),
            Err(Trap::Brk(code)) => return Some(Stop::Brk(code)),
        }
        None
    }

    /// The PSCI core a call's target affinity names.
    fn psci_target(cores: usize, arg: u64) -> Option<usize> {
        let affinity = arg & 0xff_00ff_ffff;
        AFFINITIES[..cores].iter().position(|&value| value == affinity)
    }

    /// The PSCI calls that need no core or device state: the result for `id` (shared with the
    /// threaded machine's PSCI).
    fn psci_simple(id: u32, arg: u64) -> u64 {
        const NOT_SUPPORTED: u64 = u64::MAX;
        fn supported(id: u32) -> bool {
            matches!(
                id,
                0x8000_0000
                    | 0x8400_0000
                    | 0x8400_0002
                    | 0x8400_0003
                    | 0xc400_0003
                    | 0x8400_0004
                    | 0xc400_0004
                    | 0x8400_0008
                    | 0x8400_0009
                    | 0x8400_000a
            )
        }
        match id {
            0x8000_0000 | 0x8400_0000 => 0x1_0001, // SMCCC / PSCI 1.1
            0x8400_000a if supported(arg as u32) => 0,
            _ => NOT_SUPPORTED,
        }
    }

    fn psci(&mut self, core: usize) -> Option<Stop> {
        const INVALID_PARAMETERS: u64 = -2i64 as u64;
        const ALREADY_ON: u64 = -4i64 as u64;
        let [id, arg, entry, context, ..] = self.cpus[core].x;
        let target = Self::psci_target(self.cpus.len(), arg);
        self.cpus[core].x[0] = match id as u32 {
            0x8400_0002 => {
                self.state[core] = CoreState::Off;
                self.cpus[core].set_irq(false, false);
                self.cpus[core].clear_exclusive();
                return None;
            }
            0x8400_0003 | 0xc400_0003 => match target {
                None => INVALID_PARAMETERS,
                Some(_) if self.soc.ram_offset(entry, 4).is_none() || entry % 4 != 0 => {
                    INVALID_PARAMETERS
                }
                Some(target) if self.state[target] != CoreState::Off => ALREADY_ON,
                Some(target) => {
                    self.start_core(target, entry, context);
                    0
                }
            },
            0x8400_0004 | 0xc400_0004 if entry == 0 => target
                .map_or(INVALID_PARAMETERS, |target| {
                    u64::from(self.state[target] == CoreState::Off)
                }),
            0x8400_0004 | 0xc400_0004 => INVALID_PARAMETERS,
            0x8400_0008 => return Some(Stop::PowerOff),
            0x8400_0009 => return Some(Stop::Reset),
            id => Self::psci_simple(id, arg),
        };
        None
    }

    fn start_core(&mut self, core: usize, entry: u64, context: u64) {
        Self::reset_core(&mut self.cpus[core], entry, context, self.now);
        self.exception_streak[core] = 0;
        self.state[core] = CoreState::Running;
        self.soc.interrupts_changed = true;
    }

    /// Core `old` as PSCI CPU_ON leaves it: at `entry` in EL1 with `context` in X0, its clock
    /// at `now`; it keeps its JIT (threaded runs give each core its own), watchpoints and the
    /// threaded machine's settings.
    fn reset_core(old: &mut Cpu, entry: u64, context: u64, now: u64) {
        let mut cpu = Cpu::new();
        cpu.profile = old.profile;
        cpu.ram = old.ram;
        cpu.ram_base = old.ram_base;
        cpu.ram_len = old.ram_len;
        cpu.take_code_pages_from(old);
        cpu.jit_off = old.jit_off;
        cpu.watch = std::mem::take(&mut old.watch);
        cpu.instret = old.instret;
        cpu.sys.mpidr = old.sys.mpidr;
        cpu.sys.cntfrq = COUNTER_HZ;
        cpu.sys.time_base_ns = now;
        cpu.sys.time_base_instret = cpu.instret;
        cpu.firmware_calls_to_host = true;
        cpu.el = 1;
        cpu.spsel = true;
        cpu.daif = 0x3c0;
        cpu.x[0] = context;
        cpu.pc = entry;
        cpu.mt = old.mt;
        cpu.wall_clock = old.wall_clock;
        old.hand_jit_to(&mut cpu);
        *old = cpu;
    }

    pub fn debug_breakpoint(&mut self, addr: u64, insert: bool) {
        self.breakpoint.set(addr, insert);
    }

    pub fn debug_watch(&mut self, addr: u64, len: u64, kind: u8, insert: bool) {
        for cpu in &mut self.cpus {
            cpu.watch.retain(|&watch| watch != (addr, len, kind));
            if insert {
                cpu.watch.push((addr, len, kind));
            }
        }
    }

    pub fn debug_step(&mut self, core: usize) -> Option<Stop> {
        if self.state[core] == CoreState::Off {
            return None;
        }
        self.single_thread();
        self.switch_to(core);
        self.state[core] = CoreState::Running;
        self.update_interrupts();
        self.execute(core, true)
    }

    fn debug_pages(&mut self, core: usize, addr: u64, len: usize) -> Option<Vec<(usize, usize)>> {
        let mut pages = Vec::new();
        let mut done = 0;
        while done < len {
            let va = addr.checked_add(done as u64)?;
            let pa = self.cpus[core].debug_translate(&mut self.soc, va)?;
            let size = (len - done).min(0x1000 - (va as usize & 0xfff));
            pages.push((self.soc.ram_offset(pa, size)?, size));
            done += size;
        }
        Some(pages)
    }

    pub fn debug_read(&mut self, core: usize, addr: u64, len: usize) -> Option<Vec<u8>> {
        let mut data = Vec::new();
        for (offset, size) in self.debug_pages(core, addr, len)? {
            data.extend_from_slice(&self.soc.ram[offset..offset + size]);
        }
        Some(data)
    }

    pub fn debug_write(&mut self, core: usize, addr: u64, data: &[u8]) -> bool {
        let Some(pages) = self.debug_pages(core, addr, data.len()) else {
            return false;
        };
        let mut written = 0;
        for (offset, size) in pages {
            self.soc.ram[offset..offset + size].copy_from_slice(&data[written..written + size]);
            written += size;
        }
        for cpu in &mut self.cpus {
            cpu.jit_invalidate(u64::MAX);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freed_ram_renders_no_picture() {
        // (a browser reboot frees the old machine's RAM first; if the new one cannot be built,
        // the page still asks the old one for its picture)
        let mut m = Machine::new(256 << 20, 1).unwrap();
        m.enable_display();
        let mut out = Vec::new();
        assert_eq!(m.render(&mut out), Some(DISPLAY_SIZE));
        m.free_ram();
        assert_eq!(m.render(&mut out), None);
    }

    struct BpmpClient {
        tx: u64,
        rx: u64,
        trigger: u64,
        pending: u64,
        count: u32,
    }

    impl BpmpClient {
        fn new(soc: &mut Soc, channel: u64) -> Self {
            let dim = soc.read32(hsp::BASE + 0x380).unwrap();
            assert_ne!(dim & 15, 0); // The Linux mailbox core requires a nonempty controller.
            let bank = (1 + (dim & 15) / 2 + ((dim >> 4) & 15) + ((dim >> 8) & 15)) as u64;
            let ccplex = hsp::BASE + bank * 0x10000 + 0x100;
            let bpmp_db = ccplex + 0x200;
            assert_ne!(soc.read32(bpmp_db + 4).unwrap() & (1 << 17), 0);
            soc.write32(ccplex + 4, 1 << hsp::BPMP_MASTER).unwrap();
            let offset = channel * 256;
            let tx = bpmp::SRAM + bpmp::TX_POOL as u64 + offset;
            let rx = bpmp::SRAM + bpmp::RX_POOL as u64 + offset;

            // Publish SYNC, see the remote ACK, then publish ESTABLISHED.
            soc.write32(tx + 4, 1).unwrap();
            soc.write32(bpmp_db, 1).unwrap();
            assert_eq!(soc.read32(rx + 4).unwrap(), 2);
            assert_eq!(soc.read32(ccplex + 12).unwrap(), 1 << hsp::BPMP_MASTER);
            soc.write32(ccplex + 12, 1 << hsp::BPMP_MASTER).unwrap();
            soc.write32(tx + 4, 0).unwrap();
            soc.write32(bpmp_db, 1).unwrap();
            assert_eq!(soc.read32(rx + 4).unwrap(), 0);
            Self {
                tx,
                rx,
                trigger: bpmp_db,
                pending: ccplex + 12,
                count: 0,
            }
        }

        fn call(&mut self, soc: &mut Soc, mrq: u32, words: &[u32], irq: bool) -> i32 {
            soc.write32(self.tx + 128, mrq).unwrap();
            soc.write32(self.tx + 132, 1 | if irq { 2 } else { 0 })
                .unwrap();
            for (index, value) in words.iter().enumerate() {
                soc.write32(self.tx + 136 + 4 * index as u64, *value)
                    .unwrap();
            }

            self.count = self.count.wrapping_add(1);
            soc.write32(self.tx, self.count).unwrap();
            soc.write32(self.trigger, 1).unwrap();
            assert_eq!(soc.read32(self.tx + 64).unwrap(), self.count);
            assert_eq!(soc.read32(self.rx).unwrap(), self.count);
            assert_eq!(
                soc.read32(self.pending).unwrap(),
                if irq { 1 << hsp::BPMP_MASTER } else { 0 }
            );
            soc.write32(self.pending, 1 << hsp::BPMP_MASTER).unwrap();
            let status = soc.read32(self.rx + 128).unwrap() as i32;
            soc.write32(self.rx + 64, self.count).unwrap();
            status
        }
    }

    #[test]
    fn bpmp_routes_atomic_and_threaded_messages_through_hsp_and_ivc() {
        let mut machine = Machine::with_uart_mode(256 << 20, 1, true).unwrap();
        machine.enable_bpmp();
        let mut atomic = BpmpClient::new(&mut machine.soc, 3);

        // Restart the receive queue and check that its doorbell reaches the GIC.
        let receive_state = bpmp::SRAM + bpmp::TX_POOL as u64 + 13 * 256 + 4;
        let intid = hsp::SPI + 32;
        let gic_pending = GICD + 0x200 + u64::from(intid / 32) * 4;
        let gic_mask = 1 << (intid % 32);
        machine.soc.write32(receive_state, 1).unwrap();
        machine.soc.write32(atomic.trigger, 1).unwrap();
        machine.update_interrupts();
        assert_ne!(machine.soc.read32(gic_pending).unwrap() & gic_mask, 0);
        machine
            .soc
            .write32(atomic.pending, 1 << hsp::BPMP_MASTER)
            .unwrap();
        machine.soc.write32(receive_state, 0).unwrap();
        machine.soc.write32(atomic.trigger, 1).unwrap();
        machine.update_interrupts();
        assert_eq!(machine.soc.read32(gic_pending).unwrap() & gic_mask, 0);

        let soc = &mut machine.soc;
        assert_eq!(atomic.call(soc, 0, &[41], false), 0);
        assert_eq!(soc.read32(atomic.rx + 136).unwrap(), 82);
        assert_eq!(atomic.call(soc, 23, &[71], false), 0);
        assert_eq!(soc.read32(atomic.rx + 136).unwrap(), 0);
        assert_eq!(atomic.call(soc, 71, &[], false), 0);
        assert_eq!(soc.read32(atomic.rx + 136).unwrap().to_le_bytes(), *b"sbc-");

        let mut threaded = BpmpClient::new(soc, 0);
        // Program UART A for a 9600-baud clock and verify the same rate is returned.
        assert_eq!(
            threaded.call(soc, 22, &[(2 << 24) | bpmp::CLK_UARTA, 0, 153_600, 0], true),
            0
        );
        assert_eq!(soc.read64(threaded.rx + 136).unwrap(), 153_600);
        assert_eq!(
            threaded.call(soc, 22, &[(1 << 24) | bpmp::CLK_UARTA], true),
            0
        );
        assert_eq!(soc.read64(threaded.rx + 136).unwrap(), 153_600);

        // Check that the firmware reset changes the physical UART block state.
        soc.write32(UARTA + 0x0c, 3).unwrap();
        assert_eq!(atomic.call(soc, 20, &[1, bpmp::RESET_UARTA], false), 0);
        assert_eq!(soc.read32(UARTA + 0x0c).unwrap(), 0);
        assert!(!soc.uarta.push_rx(b'a', 0));
        assert_eq!(atomic.call(soc, 20, &[2, bpmp::RESET_UARTA], false), 0);
        assert!(soc.uarta.push_rx(b'a', 0));
        assert_eq!(soc.read32(UARTA).unwrap(), b'a' as u32);
        assert_eq!(atomic.call(soc, 0xffff, &[], false), -3);

        // The GPU register aperture is available exactly while its domain is on
        // and the firmware has released its reset.
        assert_eq!(soc.read32(gpu::BAR0), Err(Fault::Unmapped));
        assert_eq!(threaded.call(soc, 66, &[1, 35, 1], true), 0);
        assert_eq!(soc.read32(gpu::BAR0), Ok(0x17b0_00a1));
        let ring_command = gpu::BAR0 + 0x12004c;
        let ring_result = gpu::BAR0 + 0x120050;
        assert_eq!(soc.read32(ring_result), Ok(0));
        soc.write32(ring_command, 4).unwrap();
        assert_eq!(soc.read32(ring_command), Ok(0));
        assert_eq!(soc.read32(ring_result), Ok(1));
        assert_eq!(atomic.call(soc, 20, &[1, 19], false), 0);
        assert_eq!(soc.read32(gpu::BAR0), Err(Fault::Unmapped));
        assert_eq!(atomic.call(soc, 20, &[2, 19], false), 0);
        assert_eq!(soc.read32(gpu::BAR0), Ok(0x17b0_00a1));
        assert_eq!(soc.read32(ring_result), Ok(0));
        soc.write32(ring_command, 4).unwrap();
        assert_eq!(atomic.call(soc, 20, &[3, 19], false), 0);
        assert_eq!(soc.read32(ring_result), Ok(0));
        assert_eq!(threaded.call(soc, 66, &[1, 35, 0], true), 0);
        assert_eq!(soc.read32(gpu::BAR0), Err(Fault::Unmapped));
    }

    #[test]
    fn ga10b_engine_discovery_and_fecs_startup_use_consistent_hardware_state() {
        let mut machine = Machine::new(256 << 20, 1).unwrap();
        let soc = &mut machine.soc;
        let reg = |offset| gpu::BAR0 + offset;

        let discovery = soc.read32(reg(0x0224fc)).unwrap();
        assert_eq!(discovery, (6 << 20) | 2);
        let runlist = u64::from(soc.read32(reg(0x022808)).unwrap() & !0x3);
        assert_eq!(soc.read32(reg(runlist + 0x10)).unwrap(), 0x8004_0000);
        assert_eq!(soc.read32(reg(runlist + 0x08)).unwrap() >> 16, 1);
        let copy_runlist = u64::from(soc.read32(reg(0x022814)).unwrap() & !0x3);
        assert_ne!(runlist, copy_runlist);
        assert_eq!(soc.read32(reg(copy_runlist + 0x228)).unwrap() >> 24, 1);
        assert_eq!(soc.read32(reg(copy_runlist + 0x08)).unwrap() >> 16, 0);
        for status in [0x040108, 0x040148, runlist + 0x220, copy_runlist + 0x220] {
            soc.write32(reg(status), u32::MAX).unwrap();
            assert_eq!(soc.read32(reg(status)), Ok(0));
        }

        for base in [0x01f2_0000, 0x01e0_0000] {
            soc.write32(base + 0x10, 1).unwrap();
            assert_eq!(soc.read32(base + 0x10).unwrap(), 0);
            soc.write32(base + 0x40, 3).unwrap();
            assert_eq!(soc.read32(base + 0x40).unwrap(), 3);
        }
        soc.write32(reg(0x100cbc), 1 << 31).unwrap();
        assert_eq!(soc.read32(reg(0x100cbc)).unwrap(), 0);
        assert_ne!(soc.read32(reg(0x100c80)).unwrap() & (1 << 15), 0);

        soc.write32(reg(0x41a610), 1).unwrap();
        assert_eq!(soc.read32(reg(0x502610)).unwrap(), 1);
        soc.write32(reg(0x409100), 2).unwrap();
        assert_eq!(soc.read32(reg(0x409800)).unwrap(), 0);
        soc.write32(reg(0x409184), 0).unwrap();
        soc.write32(reg(0x41a184), 0).unwrap();
        soc.write32(reg(0x409100), 2).unwrap();
        soc.write32(reg(0x41a100), 2).unwrap();
        assert_eq!(soc.read32(reg(0x409800)).unwrap(), 1);
        soc.write32(reg(0x409504), 0x10).unwrap();
        assert_eq!(soc.read32(reg(0x409800)).unwrap(), 0x20_000);

        soc.write32(reg(0x404170), 0x12).unwrap();
        assert_eq!(soc.read32(reg(0x404170)), Ok(2));
        soc.write32(reg(0x409504), 0x09).unwrap();
        assert_eq!(soc.read32(reg(0x409800)), Ok(0x20_000));
        soc.write32(reg(0x409500), 0xb008_0200).unwrap();
        soc.write32(reg(0x409504), 0x03).unwrap();
        assert_eq!(soc.read32(reg(0x409800)), Ok(0x20_010));
        soc.write32(reg(0x409800), 0).unwrap();
        soc.write32(reg(0x409504), 0x09).unwrap();
        assert_eq!(soc.read32(reg(0x409800)), Ok(1));
        soc.write32(reg(0x41a610), 0).unwrap();
        assert_eq!(soc.read32(reg(0x409800)).unwrap(), 0);
    }

    #[test]
    fn ga10b_gsp_boot_and_scheduler_messages_raise_stall_interrupts() {
        let mut gpu = gpu::Gpu::default();
        let mut ram = [];
        let mut host1x = host1x::Host1x::default();
        gpu.write(0x110100, 2, &mut ram, &mut host1x, 0);
        assert_eq!(gpu.read(0x11165c, 0, &mut ram), 2);
        assert!(!gpu.stall_irq());

        gpu.write(0x111668, 0x11, &mut ram, &mut host1x, 0);
        gpu.write(0x110180, 1 << 24, &mut ram, &mut host1x, 0);
        gpu.write(0x110184, 0x0123_4567, &mut ram, &mut host1x, 0);
        gpu.write(0x110184, 0x89ab_cdef, &mut ram, &mut host1x, 0);
        gpu.write(0x110180, 1 << 25, &mut ram, &mut host1x, 0);
        assert_eq!(gpu.read(0x110184, 0, &mut ram), 0x0123_4567);
        assert_eq!(gpu.read(0x110184, 0, &mut ram), 0x89ab_cdef);
        gpu.write(0x1101c0, 1 << 24, &mut ram, &mut host1x, 0);
        gpu.write(0x1101c4, 1, &mut ram, &mut host1x, 0);
        gpu.write(0x1101c0, 0x7ffc, &mut ram, &mut host1x, 0);
        gpu.write(0x1101c4, 2, &mut ram, &mut host1x, 0);
        gpu.write(0x110100, 2, &mut ram, &mut host1x, 0);
        assert_eq!(gpu.read(0x11165c, 0, &mut ram), 3);
        assert!(!gpu.stall_irq());

        gpu.write(0xb81210, 1 << 27, &mut ram, &mut host1x, 0);
        gpu.write(0xb81608, 1 << 2, &mut ram, &mut host1x, 0);
        assert!(gpu.stall_irq());
        gpu.write(0xb81610, 1 << 2, &mut ram, &mut host1x, 0);
        assert!(!gpu.stall_irq());
        assert_eq!(gpu.read(0xb81600, 0, &mut ram), 1 << 2);
        assert_eq!(gpu.read(0xb81010, 0, &mut ram), 1 << 27);
        gpu.write(0x110004, 1 << 6, &mut ram, &mut host1x, 0);
        gpu.write(0xb81608, 1 << 2, &mut ram, &mut host1x, 0);
        assert!(!gpu.stall_irq());

        assert_eq!(gpu.read(0x110c84, 0, &mut ram), 0x8800);
        gpu.write(0x110ac0, (1 << 25) | 0x800, &mut ram, &mut host1x, 0);
        for word in [0x1802, 0, 0x8000, 0x0800, 0x8800, 0x0100_0800] {
            assert_eq!(gpu.read(0x110ac4, 0, &mut ram), word);
        }
        gpu.write(0x110c84, 0x8818, &mut ram, &mut host1x, 0);
        gpu.write(0x110ac0, 1 << 24, &mut ram, &mut host1x, 0);
        gpu.write(0x110ac4, 0x2a01_040e, &mut ram, &mut host1x, 0);
        gpu.write(0x110c00, 0x8004, &mut ram, &mut host1x, 0);
        assert!(gpu.stall_irq());
        assert_eq!(gpu.read(0x110c04, 0, &mut ram), 0x8004);
        assert_eq!(gpu.read(0x110c80, 0, &mut ram), 0x881c);
        gpu.write(0x110ac0, 0x818, &mut ram, &mut host1x, 0);
        assert_eq!(gpu.read(0x110ac4, 0, &mut ram), 0x2a00_040e);

        gpu.write(0x1103c0, 1, &mut ram, &mut host1x, 0);
        assert_eq!(gpu.read(0x11165c, 0, &mut ram), 0);
        assert!(!gpu.stall_irq());
        assert_eq!(gpu.read(0x110c80, 0, &mut ram), 0);
    }

    #[test]
    fn ga10b_acr_on_the_gsp_checks_the_wpr_blob_and_halts() {
        // RAM offsets: the ACR descriptor and the ucode blob with its WPR header table.
        let desc = 0x1000u64;
        let blob = 0x2000u64;
        // `pointer`: what the driver writes to mailbox 0/1 (the descriptor's address).
        let run_at = |falcons: &[u32], pointer: u64| {
            let mut gpu = gpu::Gpu::default();
            gpu.set_silicon(true);
            let mut ram = vec![0u8; 0x10000];
            let mut host1x = host1x::Host1x::default();
            ram[desc as usize + 68..][..4].copy_from_slice(&0x1000u32.to_le_bytes());
            ram[desc as usize + 72..][..8].copy_from_slice(&(RAM_BASE + blob).to_le_bytes());
            for (i, id) in falcons.iter().chain([&u32::MAX]).enumerate() {
                ram[blob as usize + 24 * i..][..4].copy_from_slice(&id.to_le_bytes());
            }
            // The GSP is fused to RISC-V; the driver stages the ACR and starts it there.
            assert_eq!(gpu.read(0x820b1c, 0, &mut ram), 1);
            gpu.write(0x111668, 0x11, &mut ram, &mut host1x, 0);
            gpu.write(0x110180, 1 << 24, &mut ram, &mut host1x, 0);
            gpu.write(0x110184, 1, &mut ram, &mut host1x, 0);
            gpu.write(0x1101c0, 1 << 24, &mut ram, &mut host1x, 0);
            gpu.write(0x1101c4, 1, &mut ram, &mut host1x, 0);
            gpu.write(0x1101c0, 0x7ffc, &mut ram, &mut host1x, 0);
            gpu.write(0x1101c4, 2, &mut ram, &mut host1x, 0);
            gpu.write(0x110040, pointer as u32, &mut ram, &mut host1x, 0);
            gpu.write(0x110044, (pointer >> 32) as u32, &mut ram, &mut host1x, 0);
            gpu.write(0x111388, 1, &mut ram, &mut host1x, 0);
            assert_eq!(gpu.read(0x11165c, 0, &mut ram), 3, "BROM passed");
            assert_eq!(gpu.read(0x111388, 0, &mut ram) & 1 << 4, 1 << 4, "halted");
            gpu.read(0x110040, 0, &mut ram)
        };
        let run = |falcons: &[u32]| run_at(falcons, RAM_BASE + desc);
        assert_eq!(run(&[13, 2, 3]), 0);
        assert_ne!(run(&[13]), 0);
        // The table holds at most 32 headers: FECS and GPCCS after 32 others are not read.
        let mut long = vec![13u32; 32];
        long.extend([2, 3]);
        assert_ne!(run(&long), 0);
        assert_eq!(run(&long[2..]), 0);
        // A descriptor address that wraps is unmapped: the ACR fails, the host does not panic.
        assert_ne!(run_at(&[2, 3], u64::MAX - 8), 0);
    }

    #[test]
    fn ga10b_bar1_walks_bound_gpu_page_tables() {
        let mut machine = Machine::new(256 << 20, 1).unwrap();
        let soc = &mut machine.soc;
        let instance = RAM_BASE + 0x1000;
        let root = RAM_BASE + 0x2000;
        let page = RAM_BASE + 0x9000;
        let bind = gpu::BAR0 + 0x1704;
        let bar = gpu::BAR1 + 0x1024;

        soc.write64(instance + 0x200, root).unwrap();
        for (entry, next) in [
            (root, root + 0x1000),
            (root + 0x1000, root + 0x2000),
            (root + 0x2000, root + 0x3000),
            (root + 0x3008, root + 0x4000),
        ] {
            soc.write64(entry, (next >> 4) | 4).unwrap();
        }
        soc.write64(root + 0x4008, (page >> 4) | 5).unwrap();
        soc.write32(page + 0x24, 0x1234_5678).unwrap();

        assert_eq!(soc.read32(bar), Ok(0));
        soc.write32(bind, (1 << 31) | (instance >> 12) as u32)
            .unwrap();
        assert_eq!(soc.read32(gpu::BAR0 + 0x1710), Ok(0));
        assert_eq!(soc.read32(bar), Ok(0x1234_5678));
        soc.write8(bar + 1, 0xab).unwrap();
        assert_eq!(soc.read32(page + 0x24), Ok(0x1234_ab78));

        soc.write64(root + 0x4008, (page >> 4) | 0x45).unwrap();
        soc.write32(bar, 0).unwrap();
        assert_eq!(soc.read32(page + 0x24), Ok(0x1234_ab78));
        soc.gpu.reset();
        assert_eq!(soc.read32(bar), Ok(0));
    }

    fn load(machine: &mut Machine, at: u64, code: &[u32]) {
        for (index, word) in code.iter().enumerate() {
            machine.soc.write32(RAM_BASE + at + 4 * index as u64, *word).unwrap();
        }
    }

    fn word(machine: &Machine, offset: usize) -> u32 {
        u32::from_le_bytes(machine.soc.ram[offset..offset + 4].try_into().unwrap())
    }

    /// Run until `done` or 30 s of host time, as the CLI does (an idle machine's time moves on).
    fn run_until(machine: &mut Machine, done: impl Fn(&Machine) -> bool) {
        let start = std::time::Instant::now();
        while !done(machine) && start.elapsed().as_secs() < 30 {
            match machine.run(1_000_000) {
                Stop::Budget => {}
                Stop::Idle(deadline) => machine.idle_until(deadline),
                stop => panic!("{stop:?}"),
            }
        }
    }

    /// Six cores add 100,000 each to one counter with LDXR/STXR (interpreted and compiled), then
    /// sleep; no increment is lost. With `--threads multi` they run on their own host threads.
    #[test]
    fn only_the_power_blocks_i2c_asks_for_a_service() {
        let mut machine = Machine::new(256 << 20, 6).unwrap();
        machine.enable_bpmp();
        let soc = &mut machine.soc;
        // cpufreq polls a core's activity counters in a loop; the fan has no interrupt
        for addr in [ccplex::BASE + 0x3_9000, fan::PWM_BASE, fan::TACH_BASE] {
            soc.interrupts_changed = false;
            soc.device_read(addr).unwrap();
            assert!(!soc.interrupts_changed, "read {addr:#x}");
        }
        // the I²C controller's interrupt changes with its register reads (clearing its status)
        // and writes (a packet completes on its last TX FIFO write; every write asks for one)
        soc.device_read(power::I2C2 + 0x68).unwrap();
        assert!(soc.interrupts_changed);
        soc.interrupts_changed = false;
        soc.device_write(power::I2C2 + 0x50, 0).unwrap();
        assert!(soc.interrupts_changed);
    }

    #[test]
    fn six_cores_count_with_exclusives() {
        for multi in [false, true] {
            if multi && cfg!(target_arch = "wasm32") {
                continue;
            }
            for jit in [false, true] {
                let mut machine = Machine::new(256 << 20, 6).unwrap();
                if machine.set_jit(jit) != jit {
                    continue;
                }
                machine.multi = multi;
                load(&mut machine, 0, &[
                    0xd2b0_0201, // mov x1, #0x80100000
                    0xd290_d402, // mov x2, #0x86a0
                    0xf2a0_0022, // movk x2, #1, lsl #16 (100,000)
                    0x885f_7c23, // 1: ldxr w3, [x1]
                    0x1100_0463, // add w3, w3, #1
                    0x8804_7c23, // stxr w4, w3, [x1]
                    0x35ff_ffa4, // cbnz w4, 1b
                    0xf100_0442, // subs x2, x2, #1
                    0x54ff_ff61, // b.ne 1b
                    0xd503_207f, // 2: wfi
                    0x17ff_ffff, // b 2b
                ]);
                for core in 0..6 {
                    machine.cpus[core].pc = RAM_BASE;
                    machine.cpus[core].el = 1;
                    machine.state[core] = CoreState::Running;
                }
                run_until(&mut machine, |m| m.state.iter().all(|&s| s == CoreState::Wfi));
                assert_eq!(machine.state, [CoreState::Wfi; 6], "multi {multi} jit {jit}");
                assert_eq!(word(&machine, 0x10_0000), 600_000, "multi {multi} jit {jit}");
                // the threaded runs gave every core its own JIT
                assert_eq!(machine.cpus.iter().all(|c| c.mt && (c.jit.is_some() || !jit)), multi);
            }
        }
    }

    /// Interrupts wake cores that sleep in WFI, through the GICv3. Core 0 arms its virtual arch
    /// timer (100 us, PPI 27) and sleeps; when it wakes it sends SGI 1 to core 1 (Aff1 1) through
    /// ICC_SGI1R_EL1; core 1 has slept since it started. Each stores the INTID it acknowledges.
    #[test]
    fn cores_wake_from_wfi_on_the_arch_timer_and_an_sgi() {
        for multi in [false, true] {
            if multi && cfg!(target_arch = "wasm32") {
                continue;
            }
            let mut machine = Machine::new(256 << 20, 2).unwrap();
            machine.multi = multi;
            let core0 = [
                0xd2a1_e800, // movz x0, #0x0f40, lsl #16 (GICD)
                0x5280_0041, // mov w1, #2
                0xb900_0001, // str w1, [x0] (GICD_CTLR: EnableGrp1NS)
                0xd2a1_e882, // movz x2, #0x0f44, lsl #16 (core 0's GICR)
                0xb900_145f, // str wzr, [x2, #0x14] (GICR_WAKER)
                0x9140_4043, // add x3, x2, #0x10, lsl #12 (its SGI frame)
                0x52a1_0001, // mov w1, #0x8000000
                0xb900_8061, // str w1, [x3, #0x80] (IGROUPR0: PPI 27)
                0xb901_0061, // str w1, [x3, #0x100] (ISENABLER0)
                0xd280_1fe1, // mov x1, #0xff
                0xd518_4601, // msr ICC_PMR_EL1, x1
                0xd280_0021, // mov x1, #1
                0xd518_cce1, // msr ICC_IGRPEN1_EL1, x1
                0xd281_86a1, // mov x1, #3125 (100 us at 31.25 MHz)
                0xd51b_e301, // msr cntv_tval_el0, x1
                0xd280_0021, // mov x1, #1
                0xd51b_e321, // msr cntv_ctl_el0, x1
                0xd503_207f, // 1: wfi
                0xd538_cc08, // mrs x8, ICC_IAR1_EL1
                0xf10f_fd1f, // cmp x8, #1023
                0x54ff_ffa0, // b.eq 1b
                0xd2b0_0207, // movz x7, #0x8010, lsl #16
                0xb900_00e8, // str w8, [x7]
                0xd280_0061, // mov x1, #3
                0xd51b_e321, // msr cntv_ctl_el0, x1 (masked)
                0xd2a0_2029, // movz x9, #0x0101, lsl #16
                0xf280_0029, // movk x9, #1 (SGI 1 to Aff1 1, Aff0 0)
                0xd518_cba9, // msr ICC_SGI1R_EL1, x9
                0xd503_207f, // 2: wfi
                0x17ff_ffff, // b 2b
            ];
            let core1 = [
                0xd2a1_e8c2, // movz x2, #0x0f46, lsl #16 (core 1's GICR)
                0xb900_145f, // str wzr, [x2, #0x14] (GICR_WAKER)
                0x9140_4043, // add x3, x2, #0x10, lsl #12
                0x5280_0041, // mov w1, #2
                0xb900_8061, // str w1, [x3, #0x80] (IGROUPR0: SGI 1)
                0xb901_0061, // str w1, [x3, #0x100] (ISENABLER0)
                0xd280_1fe1, // mov x1, #0xff
                0xd518_4601, // msr ICC_PMR_EL1, x1
                0xd280_0021, // mov x1, #1
                0xd518_cce1, // msr ICC_IGRPEN1_EL1, x1
                0xd503_207f, // 1: wfi
                0xd538_cc08, // mrs x8, ICC_IAR1_EL1
                0xf10f_fd1f, // cmp x8, #1023
                0x54ff_ffa0, // b.eq 1b
                0xd2b0_0207, // movz x7, #0x8010, lsl #16
                0xb900_04e8, // str w8, [x7, #4]
                0xd503_207f, // 2: wfi
                0x17ff_ffff, // b 2b
            ];
            for (core, (at, code)) in [(0, &core0[..]), (0x200, &core1[..])].into_iter().enumerate() {
                load(&mut machine, at, code);
                machine.cpus[core].pc = RAM_BASE + at;
                machine.cpus[core].el = 1;
                machine.state[core] = CoreState::Running;
            }
            run_until(&mut machine, |m| word(m, 0x10_0004) != 0);
            assert_eq!((word(&machine, 0x10_0000), word(&machine, 0x10_0004)), (27, 1), "multi {multi}: the INTIDs each core acknowledged");
        }
    }

    #[test]
    fn guest_reads_ampere_identity_and_virtual_timer() {
        let mut machine = Machine::new(256 << 20, 1).unwrap();
        for (offset, word) in [
            0xd2a2_e001, // movz x1, #0x1700, lsl #16
            0xb940_0020, // ldr  w0, [x1]
            0xf292_8001, // movk x1, #0x9400
            0xb940_0022, // ldr  w2, [x1]
            0xb940_1023, // ldr  w3, [x1, #16]
            0xd440_0000, // hlt  #0
        ]
        .into_iter()
        .enumerate()
        {
            machine
                .soc
                .write32(RAM_BASE + (offset * 4) as u64, word)
                .unwrap();
        }
        machine.cpus[0].pc = RAM_BASE;
        machine.idle_until(1 << 32);
        assert_eq!(machine.run(12), Stop::Hlt(0));
        assert_eq!(machine.cpus[0].x[0], 0x17b0_00a1);
        assert_eq!(machine.cpus[0].x[2], 3);
        assert_eq!(machine.cpus[0].x[3], 1);
    }

    /// `--usb-device-fwd` binds its port once per run (the CLI's `BoundForwards`, whose test is
    /// the regression test for a bind per machine) and each machine takes a clone: the new
    /// machine a guest reboot builds accepts it beside the old one, and the port keeps listening
    /// once the old one is gone.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn usb_device_forward_survives_a_new_machine() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap();
        let machine = |listener: &std::net::TcpListener| {
            let mut machine = Machine::new(256 << 20, 1).unwrap();
            machine.attach_usb_device_pc(false);
            machine.forward_usb_device_tcp(listener.try_clone().unwrap(), 22).unwrap();
            machine
        };
        let old = machine(&listener);
        let new = machine(&listener);
        drop(old);
        drop(listener);
        // only the new machine holds the port now
        assert!(std::net::TcpStream::connect(host).is_ok(), "the port still listens");
        drop(new);
        assert!(std::net::TcpStream::connect(host).is_err(), "the new machine held it");
    }
}
