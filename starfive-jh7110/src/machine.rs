//! The JH7110 machine: four U74 harts (hart 0, the S7 monitor core, is held in reset as
//! the board's firmware leaves it) on one physical bus, scheduled round-robin in virtual
//! time.
use crate::devices::{sys_syscon, Clint, Crg, Plic, Pmu, Regs, TempSensor, Trng, HARTS};
use crate::i2c::{At24c04, Axp15060, DwI2c, PowerRequest};
use crate::audio::{AxiDmac, I2s, Pwmdac, Sinks, DMA_BASE, DMA_SIZE, I2S0_BASE, I2S_SIZE, IRQ_DMA, PWMDAC_BASE, PWMDAC_SIZE};
use crate::crypto::Sec;
use crate::display::{Display, Mode, DC_BASE, DC_SIZE, HDMI_BASE, HDMI_SIZE, IRQ_DC, IRQ_HDMI};
use crate::dwmmc::DwMmc;
use crate::pcie::Port;
use emu_core::usb::{DevId, Devices};
use crate::gmac::{Gmac, Yt8531};
use emu_core::{FlatRam, Stop};
use peripherals::Uart;
use riscv64::{irq, Bus, Hart, Identity};
use std::collections::BTreeMap;

/// The boards built on the JH7110, as far as the machine differs between them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Board {
    /// Xunlong Orange Pi RV: a PHY on GMAC0 only, the AP6256 Wi-Fi/Bluetooth module on SDIO0
    /// and UART1, the microSD card detect active high
    #[default]
    OrangePiRv,
    /// StarFive VisionFive 2 v1.3B: a PHY on each GMAC, the eMMC socket on SDIO0 (empty), the
    /// microSD card detect active low
    VisionFive2,
}

impl Board {
    /// The CLI's board ID, also the snapshots' board name.
    pub fn id(self) -> &'static str {
        match self {
            Board::OrangePiRv => "orangepi-rv",
            Board::VisionFive2 => "visionfive2",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Board::OrangePiRv => "Orange Pi RV",
            Board::VisionFive2 => "VisionFive 2",
        }
    }
    /// The board's RAM when `--ram-mb` doesn't say: the Orange Pi RV's 4 GiB, and the
    /// VisionFive 2's 8 GiB, as on a real 8 GB v1.3B (`VF7110B1-2253-D008E000-…`).
    pub fn default_ram(self) -> usize {
        match self {
            Board::OrangePiRv => RAM_SIZE,
            Board::VisionFive2 => 8 << 30,
        }
    }
}

/// The board's two audio outputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioSource {
    /// the headphone jack (PWM DAC)
    Dac,
    /// HDMI (I2S into the Inno HDMI)
    Hdmi,
}

pub const RAM_BASE: u64 = 0x4000_0000;
/// The U74 cluster's 2 MiB L2 loosely-integrated memory, where the boot ROM puts U-Boot SPL.
pub const SRAM_BASE: u64 = 0x0800_0000;
pub const SRAM_SIZE: usize = 0x20_0000;
/// The DDR controller and its PHY (`starfive,jh7110-dmc`), which U-Boot SPL brings up.
pub const DMC_CTRL: u64 = 0x1570_0000;
pub const DMC_PHY: u64 = 0x1300_0000;
/// The AON syscon register with the boot-mode straps.
pub const BOOT_MODE_REG: u64 = 0x1702_002c;
/// Boot-mode strap values (AON syscon 0x2c bits 1:0, as U-Boot's `spl_boot_device` reads
/// them): the QSPI NOR flash or the microSD card (SDIO1).
pub const BOOT_MODE_SPI: u32 = 0;
pub const BOOT_MODE_SD: u32 = 1;
/// The DRAM's uncached alias (`uncached-offset = <0x4 0x0>` in StarFive's jh7110.dtsi): the
/// same memory at +16 GiB, which the vendor kernel maps for DMA-coherent buffers.
pub const DRAM_UNCACHED: u64 = 0x4_0000_0000;
/// The Orange Pi RV's 4 GiB variant.
pub const RAM_SIZE: usize = 4 << 30;

/// `timebase-frequency` of the JH7110 device trees: `mtime` counts at 4 MHz.
pub const MTIME_HZ: u64 = 4_000_000;
const NS_PER_TICK: u64 = 1_000_000_000 / MTIME_HZ;

/// PLIC source numbers.
pub const IRQ_UART0: usize = 32;
pub const IRQ_UART1: usize = 33;
pub const UART1: u64 = 0x1001_0000;
pub const IRQ_SEC: usize = 28;
/// The STG syscon: the PCIe ports' link status (DATA_LINK_ACTIVE, bit 5) lives here.
pub const STG_SYSCON: u64 = 0x1024_0000;
const STG_PCIE_LNKSTA: [u64; 2] = [0x48 + 0x170, 0x1f8 + 0x170];
/// USB0, the Cadence USB 3.0 dual-role controller behind the VisionFive 2's USB-C port: its
/// OTG registers (DRD v1). The rest of it (the xHCI and the device controller) reads back.
pub const USB0_OTG: u64 = 0x1010_0000;
/// USB0's OTGSTS ready bits: DEV_READY (27) and XHCI_READY (26).
const USB0_READY: u32 = 3 << 26;
/// The STG syscon word with USB0's mode straps (bits 18:16), which the glue driver
/// (`cdns3-starfive`) sets from the device tree's `dr_mode`.
const STG_USB_MODE: u64 = STG_SYSCON + 4;
pub const IRQ_TEMP: usize = 81;
pub const TEMP: u64 = 0x120e_0000;
/// The true random number generator and its interrupt.
pub const TRNG: u64 = 0x1600_c000;
pub const IRQ_TRNG: usize = 30;
/// The GPU (`crate::boot::GPU_BASE`) and its interrupt.
use crate::boot::GPU_BASE;
pub const IRQ_GPU: usize = crate::boot::IRQ_GPU as usize;
pub const IRQ_GMAC0: usize = 7;
pub const IRQ_GMAC1: usize = 78;
pub const GMAC0: u64 = 0x1603_0000;
pub const GMAC1: u64 = 0x1604_0000;
pub const IRQ_SDIO0: usize = 74;
pub const IRQ_SDIO1: usize = 75;
pub const SEC: u64 = 0x1600_0000;
pub const SDIO0: u64 = 0x1601_0000;
pub const SDIO1: u64 = 0x1602_0000;
/// The microSD slot's card-detect input (`cd-gpios = <&sysgpio 41 ..>`: active high on the
/// Orange Pi RV, active low on the VisionFive 2).
pub const SD_CD_GPIO: u64 = 41;
/// The AP6256's WL_HOST_WAKE (out-of-band Wi-Fi interrupt) input.
pub const WIFI_WAKE_GPIO: u64 = 21;
/// The system GPIO block's interrupt.
pub const IRQ_SYSGPIO: usize = 86;

/// Instructions a hart runs before the next one gets its turn.
const QUANTUM: u64 = 1000;

pub const CLINT: u64 = 0x0200_0000;
pub const PLIC: u64 = 0x0c00_0000;
pub const UART0: u64 = 0x1000_0000;
/// The seven DesignWare I²C controllers and their PLIC sources; the PMIC and the board
/// EEPROM are on I2C5.
pub const I2C: [(u64, usize); 7] = [
    (0x1003_0000, 35),
    (0x1004_0000, 36),
    (0x1005_0000, 37),
    (0x1203_0000, 48),
    (0x1204_0000, 49),
    (0x1205_0000, 50),
    (0x1206_0000, 51),
];
pub const EEPROM_ADDR: u8 = 0x50;
/// The AXP15060 PMIC's address on I2C5.
pub const PMIC_ADDR: u8 = 0x36;
pub const STGCRG: u64 = 0x1023_0000;
pub const SYSCRG: u64 = 0x1302_0000;
pub const SYS_SYSCON: u64 = 0x1303_0000;
pub const SYSGPIO: u64 = 0x1304_0000;
/// The board's `gpio-restart` line: GPIO35 resets the board through the PMIC.
pub const RESTART_GPIO: u64 = 35;
pub const AONCRG: u64 = 0x1700_0000;
pub const PMU: u64 = 0x1703_0000;
/// The U74-MC's L2 cache controller (`sifive,ccache0`): its Config register (the rest of
/// its registers are read-back stubs).
const CCACHE: u64 = 0x0201_0000;
/// Config: 8 banks, 16 ways, 2^8 sets per bank, 2^6-byte blocks (2 MiB), as the JH7110
/// reports (StarFive's kernel prints "8 banks, 16 ways, sets/bank=256, bytes/block=64").
/// Its flush-by-way loop sizes itself from this.
const CCACHE_CONFIG: u32 = 8 | 16 << 8 | 8 << 16 | 6 << 24;
/// The L2 "zero device" (the cache-controller node's third region): stores there allocate
/// zeroed lines without a memory read, which StarFive's kernel uses to evict a way. Without
/// a cache to model it reads 0 and takes stores.
const CCACHE_ZERO: u64 = 0x0a00_0000;
const CCACHE_ZERO_SIZE: u64 = 0x0200_0000;
pub const ISPCRG: u64 = 0x1981_0000;
pub const VOUTCRG: u64 = 0x295c_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HartState {
    /// held in reset (the S7) or not yet started
    Off,
    Run,
}

pub struct Soc {
    /// which board's wiring this is
    pub board: Board,
    pub ram: FlatRam,
    /// the L2 LIM (U-Boot SPL's code, data and stack)
    pub sram: FlatRam,
    /// reads of the DDR controller's training status (0x518) since SPL started training
    /// (its write to 0x514)
    dmc_status_reads: u32,
    pub clint: Clint,
    pub plic: Plic,
    pub uart: Uart,
    /// UART1 with the AP6256's Bluetooth controller on it (the Orange Pi RV; nothing reaches
    /// it on the VisionFive 2, which has no driver for it)
    pub uart1: Uart,
    pub bt: crate::bluetooth::Bluetooth,
    pub syscrg: Crg,
    pub aoncrg: Crg,
    pub stgcrg: Crg,
    pub ispcrg: Crg,
    pub voutcrg: Crg,
    pub sys_syscon: Regs,
    pub pmu: Pmu,
    pub i2c: [DwI2c; I2C.len()],
    /// SDIO0 (the Wi-Fi module's slot, empty here) and SDIO1 (the microSD slot)
    pub sec: Sec,
    /// the AXI DMA controller and the PWM DAC (the board's audio output)
    pub dmac: AxiDmac,
    pub pwmdac: Pwmdac,
    /// I2STX_4CH0: the HDMI audio path
    pub i2s: I2s,
    /// PCIe0 (the VL805 USB 3.0 controller) and PCIe1 (the empty M.2 slot)
    pub pcie: [Port; 2],
    /// the USB devices: keyboard and tablet on the VL805's ports, an optional USB drive
    pub usb: Devices,
    pub temp: TempSensor,
    /// the output `--audio-out` records (the first to play)
    pub audio_source: Option<AudioSource>,
    /// the PowerVR BXE-4-32 GPU
    pub gpu: powervr::Gpu,
    pub trng: Trng,
    /// the DC8200 display controller and the Inno HDMI transmitter with its monitor
    pub display: Display,
    /// GMAC0 with the YT8531C PHY (MDIO address 0) and GMAC1 (the VisionFive 2: a YT8531C,
    /// with no cable; the Orange Pi RV: no PHY)
    pub gmac0: Gmac,
    pub gmac1: Gmac,
    /// the network GMAC0's port is plugged into (None: no cable)
    pub net: Option<sbc_net::net::VirtualNet>,
    /// the network behind the virtual Wi-Fi access point
    pub wifi_net: Option<sbc_net::net::VirtualNet>,
    /// when the network is polled next (ns)
    net_next: u64,
    pub sdio0: DwMmc,
    pub sdio1: DwMmc,
    /// GPIO35 was driven high as an output (`gpio-restart`)
    pub gpio_reset: bool,
    /// GPIO interrupts: the inputs at the last update and the latched edges
    gpio_prev: u64,
    gpio_edges: u64,
    /// the interrupt configuration words SYSGPIO+0xe0..0x108 (IS, IC, IBE, IEV, IE pairs),
    /// kept here so the per-quantum interrupt update needs no register-page lookups
    gpio_cfg: [u32; 10],
    /// read-back stand-ins for unmodelled device pages
    pub stubs: BTreeMap<u64, Vec<u32>>,
    /// the Cadence QSPI controller and the board's SPI NOR flash (`--spi-flash`)
    pub qspi: crate::qspi::Qspi,
    /// the boot-mode straps: `BOOT_MODE_SD`, or `BOOT_MODE_SPI` when the flash holds firmware
    pub boot_mode: u32,
    /// virtual time (ns), kept here for `mtime`
    pub now: u64,
    /// the hart whose accesses are being executed
    pub cur: usize,
    irq_dirty: bool,
    /// a device register was read or written since `update_devices` last ran (device
    /// interrupt levels change only then, or when time moves between rounds)
    dev_touched: bool,
}

impl Soc {
    pub fn new(ram_size: usize) -> Self {
        Self::with_board(Board::OrangePiRv, ram_size)
    }

    pub fn with_board(board: Board, ram_size: usize) -> Self {
        Soc {
            board,
            ram: FlatRam::new(RAM_BASE, ram_size),
            sram: FlatRam::new(SRAM_BASE, SRAM_SIZE),
            dmc_status_reads: 0,
            clint: Clint::default(),
            plic: Plic::default(),
            uart: Uart::default(),
            uart1: Uart::default(),
            bt: crate::bluetooth::Bluetooth::new(),
            syscrg: Crg::new(0x10000, 0x2f8, 0x308, 4).with_dividers(&[
                // the bus clocks under PLL2 (1188 MHz): nocstg_bus /3, axi_cfg0 /2,
                // stg_axiahb /2, apb_bus /6, so the APB peripherals run at 49.5 MHz as on the
                // board (U-Boot's DesignWare I2C timing overflows at the undivided rate)
                (6, 3),
                (7, 2),
                (8, 2),
                (11, 6),
            ]),
            aoncrg: Crg::new(0x10000, 0x38, 0x3c, 1),
            stgcrg: Crg::new(0x10000, 0x74, 0x78, 1),
            ispcrg: Crg::new(0x10000, 0x38, 0x3c, 1),
            voutcrg: Crg::new(0x10000, 0x48, 0x4c, 1),
            sys_syscon: sys_syscon(),
            pmu: Pmu::default(),
            i2c: std::array::from_fn(|k| {
                let mut bus = DwI2c::default();
                if k == 5 {
                    bus.attach(PMIC_ADDR, Box::new(Axp15060::default()));
                    let (lo, hi) = At24c04::pair(crate::boot::board_eeprom(board, ram_size as u64));
                    bus.attach(EEPROM_ADDR, Box::new(lo));
                    bus.attach(EEPROM_ADDR + 1, Box::new(hi));
                }
                bus
            }),
            stubs: BTreeMap::new(),
            qspi: Default::default(),
            boot_mode: BOOT_MODE_SD,
            gpio_reset: false,
            gpio_prev: 0,
            gpio_edges: 0,
            gpio_cfg: [0; 10],
            sec: Sec::default(),
            dmac: AxiDmac::default(),
            pwmdac: Pwmdac::default(),
            i2s: I2s::default(),
            pcie: [
                {
                    let mut p = Port::new(0x2b00_0000, 0x9_4000_0000, 56, true);
                    if let Some(x) = p.xhci.as_mut() {
                        x.attach(&[DevId::Keyboard, DevId::Tablet]);
                    }
                    p
                },
                Port::new(0x2c00_0000, 0x9_c000_0000, 57, false),
            ],
            usb: Devices::default(),
            temp: TempSensor::default(),
            audio_source: None,
            gpu: powervr::Gpu::default(),
            trng: Trng::default(),
            display: Display::new(Mode::MODES[0]),
            gmac0: Gmac::new(Some((0, Yt8531::default()))),
            gmac1: Gmac::new((board == Board::VisionFive2).then(|| (0, Yt8531::default()))),
            net: None,
            wifi_net: None,
            net_next: 0,
            sdio0: {
                // the Orange Pi RV's AP6256 Wi-Fi module (BCM43456); the VisionFive 2's eMMC socket, empty
                let mut host = DwMmc::new(SDIO0, IRQ_SDIO0, 32);
                if board == Board::OrangePiRv {
                    let mut chip = crate::wifi::Bcm43456::new();
                    crate::sdio::SdioCard::set_trace(&mut chip, std::env::var_os("SBC_WIFI_TRACE").is_some());
                    host.sdio = Some(Box::new(chip));
                }
                host
            },
            sdio1: DwMmc::new(SDIO1, IRQ_SDIO1, 32),
            now: 0,
            cur: 1,
            irq_dirty: false,
            dev_touched: false,
        }
    }

    pub fn mtime(&self) -> u64 {
        self.now / NS_PER_TICK
    }

    /// Device interrupt levels into the PLIC.
    pub fn update_devices(&mut self) {
        let u = self.uart.irq();
        self.plic.set_level(IRQ_UART0, u);
        let u1 = self.uart1.irq();
        self.plic.set_level(IRQ_UART1, u1);
        let (m0, m1) = (self.sdio0.irq_level(), self.sdio1.irq_level());
        self.plic.set_level(IRQ_SDIO0, m0);
        self.plic.set_level(IRQ_SDIO1, m1);
        let c = self.sec.irq();
        self.plic.set_level(IRQ_SEC, c);
        let d = self.dmac.irq();
        self.plic.set_level(IRQ_DMA, d);
        self.gpio_update();
        let g = self.gpio_mis() != 0;
        self.plic.set_level(IRQ_SYSGPIO, g);
        let (dc, hdmi) = (self.display.irq(), self.display.hdmi_irq());
        self.plic.set_level(IRQ_DC, dc);
        self.plic.set_level(IRQ_HDMI, hdmi);
        for k in 0..2 {
            self.pcie[k].update();
            let l = self.pcie[k].irq_level();
            self.plic.set_level(self.pcie[k].irq, l);
        }
        let q = self.qspi.irq();
        self.plic.set_level(crate::qspi::IRQ_QSPI, q);
        let (g0, g1) = (self.gmac0.irq(), self.gmac1.irq());
        self.plic.set_level(IRQ_GMAC0, g0);
        self.plic.set_level(IRQ_GMAC1, g1);
        for (k, &(_, irq)) in I2C.iter().enumerate() {
            let l = self.i2c[k].irq();
            self.plic.set_level(irq, l);
        }
    }

    /// Run the VL805's periodic work (retrying IN transfers of devices with input); returns
    /// its next deadline (ns).
    pub fn usb_tick(&mut self) -> u64 {
        let now = self.now;
        let Some(x) = self.pcie[0].xhci.as_mut() else { return u64::MAX };
        x.tick(now, &mut self.ram.mem, &mut self.usb);
        let next = x.next_event(&self.usb).unwrap_or(u64::MAX);
        self.update_devices();
        next
    }

    /// Fit an NVMe SSD backed by `disk` in the M.2 slot (PCIe1).
    pub fn attach_nvme(&mut self, disk: Box<dyn emu_core::disk::Disk + Send>) {
        self.pcie[1].attach_nvme(crate::nvme::Nvme::new(Some(disk)));
    }

    /// Plug a USB drive into the next free port of the VL805.
    pub fn attach_usb_drive(&mut self, disk: Box<dyn emu_core::disk::Disk + Send>) {
        self.usb.storage = Some(emu_core::usb::Storage::new(disk));
        if let Some(x) = self.pcie[0].xhci.as_mut() {
            x.attach(&[DevId::Keyboard, DevId::Tablet, DevId::Storage]);
        }
    }

    /// Bluetooth on UART1: what the host sent goes to the controller; what it answers
    /// fills the receive FIFO.
    /// Returns whether any byte reached UART1's receive FIFO.
    fn bt_pump(&mut self) -> bool {
        if self.board != Board::OrangePiRv {
            // nothing on the VisionFive 2's UART1 (no Wi-Fi/Bluetooth module): bytes go nowhere
            self.uart1.out.clear();
            return false;
        }
        if !self.uart1.out.is_empty() {
            let b = std::mem::take(&mut self.uart1.out);
            self.bt.receive(&b);
        }
        let mut moved = false;
        while let Some(&b) = self.bt.tx.front() {
            if !self.uart1.push_rx(b) {
                break;
            }
            self.bt.tx.pop_front();
            moved = true;
        }
        moved
    }

    /// Bluetooth time (LE advertising reports); returns the next deadline.
    pub fn bt_tick(&mut self) -> u64 {
        if self.board != Board::OrangePiRv {
            return u64::MAX;
        }
        self.bt.tick(self.now);
        if !self.bt.tx.is_empty() && self.bt_pump() {
            self.update_devices();
        }
        self.bt.next_event().unwrap_or(u64::MAX)
    }

    /// The PWM DAC's sample rate, from the SYSCRG's audio_root and pwmdac_core dividers
    /// (PLL2 at 1188 MHz) and the DAC's CNT_N.
    pub fn sample_rate(&self) -> u32 {
        let div = |index: u64| self.syscrg.read(4 * index) & 0xff_ffff;
        crate::audio::sample_rate(1_188_000_000, div(16), div(158), (self.pwmdac.read(4) >> 4) & 0x1ff)
    }

    /// I2STX_4CH0's sample rate: its bit clock (MCLK / i2stx0_bclk_mst divider; MCLK is
    /// mclk_inner = PLL2 / audio_root / mclk_inner dividers, or the board's 12.288 MHz
    /// mclk_ext) / (2 * the word length), snapped to the standard rate.
    pub fn i2s_rate(&self) -> u32 {
        let reg = |index: u64| self.syscrg.read(4 * index);
        let div = |index: u64| (reg(index) & 0xff_ffff).max(1) as u64;
        let mclk = if (reg(18) >> 24) & 0x3f == 1 { 12_288_000 } else { 1_188_000_000 / div(16) / div(17) };
        crate::audio::snap_rate(mclk / div(162) / (2 * self.i2s.word_bits() as u64))
    }

    /// Move audio samples due by now into the DAC and the I2S; returns the next audio
    /// deadline.
    pub fn audio_tick(&mut self) -> u64 {
        let (dac_rate, i2s_rate) = (self.sample_rate(), self.i2s_rate());
        let mut sinks = Sinks { dac: &mut self.pwmdac, dac_rate, i2s: &mut self.i2s, i2s_rate };
        let next = self.dmac.update(self.now, &mut self.ram.mem, RAM_BASE, &mut sinks);
        if self.dmac.irq() {
            self.update_devices();
        }
        next.unwrap_or(u64::MAX)
    }

    /// The HDMI picture as RGBA.
    pub fn render(&self, out: &mut Vec<u8>) -> Option<(u32, u32)> {
        self.display.render(&self.ram.mem, self.ram.base, out)
    }

    /// Exchange frames between GMAC0 and the network. Returns when to poll next (ns): soon
    /// while frames wait or the NAT relays connections, otherwise in 10 ms.
    pub fn pump_network(&mut self) {
        if self.now < self.net_next {
            return;
        }
        let now_us = self.now / 1000;
        match self.net.as_mut() {
            Some(net) => {
                for frame in std::mem::take(&mut self.gmac0.tx_out) {
                    let replies = net.handle(&frame, now_us);
                    self.gmac0.deliver(replies);
                }
                let polled = net.poll(now_us);
                self.gmac0.deliver(polled);
            }
            None => self.gmac0.tx_out.clear(),
        }
        self.gmac0.service(&mut self.ram);
        // Wi-Fi: the associated interface's frames go to the network behind the access point
        if let (Some(card), Some(wnet)) = (self.sdio0.sdio.as_mut(), self.wifi_net.as_mut()) {
            let mut replies = Vec::new();
            for f in card.take_tx() {
                replies.extend(wnet.handle(&f, now_us));
            }
            replies.extend(wnet.poll(now_us));
            for r in replies {
                card.deliver(&r);
            }
        }
        let busy = !self.gmac0.rx_queue.is_empty() || self.net.as_ref().is_some_and(|n| n.nat.is_some()) || self.wifi_net.is_some();
        self.net_next = self.now + if busy { 1_000_000 } else { 10_000_000 };
        self.update_devices();
    }

    /// The next network poll, while a network is connected (ns).
    pub fn network_deadline(&self) -> u64 {
        if self.net.is_some() && (self.gmac0.receiving() || !self.gmac0.tx_out.is_empty()) {
            self.net_next
        } else {
            u64::MAX
        }
    }

    /// The GPIO inputs the board wires: the SD card-detect switch and the Wi-Fi host wake.
    fn gpio_inputs(&self) -> u64 {
        let wake = self.sdio0.sdio.as_ref().is_some_and(|c| c.oob_irq());
        let cd = self.sdio1.card.present() != (self.board == Board::VisionFive2);
        (cd as u64) << SD_CD_GPIO | (wake as u64) << WIFI_WAKE_GPIO
    }

    /// A 64-bit GPIO interrupt register pair (low word at `off`, high word at `off + 4`).
    fn gpio_reg(&self, off: u64) -> u64 {
        let i = ((off - 0xe0) / 4) as usize;
        self.gpio_cfg[i] as u64 | (self.gpio_cfg[i + 1] as u64) << 32
    }

    /// Latch the edges the inputs made since the last update (IS = 1: edge; IBE: both;
    /// IEV = 1: rising, 0: falling).
    fn gpio_update(&mut self) {
        let now = self.gpio_inputs();
        let (is, ibe, iev) = (self.gpio_reg(0xe0), self.gpio_reg(0xf0), self.gpio_reg(0xf8));
        let (rise, fall) = (now & !self.gpio_prev, !now & self.gpio_prev);
        self.gpio_edges |= is & ((ibe & (rise | fall)) | (!ibe & ((iev & rise) | (!iev & fall))));
        self.gpio_prev = now;
    }

    /// Raw interrupt status: level-triggered pins (IS = 0) are active at the level IEV
    /// selects (0 high, 1 low); edge-triggered pins report their latched edges.
    fn gpio_ris(&self) -> u64 {
        let now = self.gpio_inputs();
        let (is, iev) = (self.gpio_reg(0xe0), self.gpio_reg(0xf8));
        (!is & (now ^ iev)) | (is & self.gpio_edges)
    }

    fn gpio_mis(&self) -> u64 {
        let ie = self.gpio_reg(0x100);
        self.gpio_ris() & ie
    }

    /// The interrupt lines of hart `h`.
    pub fn lines(&self, h: usize) -> u64 {
        let mut l = 0;
        if self.clint.msip[h] {
            l |= irq::MSIP;
        }
        if self.mtime() >= self.clint.mtimecmp[h] {
            l |= irq::MTIP;
        }
        if Plic::context(h, false).is_some_and(|c| self.plic.asserted(c)) {
            l |= irq::MEIP;
        }
        if Plic::context(h, true).is_some_and(|c| self.plic.asserted(c)) {
            l |= irq::SEIP;
        }
        l
    }

    fn stub(&mut self, addr: u64) -> &mut u32 {
        let page = self.stubs.entry(addr & !0xfff).or_insert_with(|| vec![0; 1024]);
        &mut page[((addr & 0xfff) / 4) as usize]
    }

    /// What U-Boot SPL leaves in the L2 controller for a kernel loaded directly: all 16 ways
    /// enabled (WayEnable holds the largest way's index; it resets to 0, one way).
    pub fn firmware_l2_ways(&mut self) {
        *self.stub(CCACHE + 8) = 15;
    }

    /// What `stub` holds, without creating its page.
    fn stub_value(&self, addr: u64) -> u32 {
        self.stubs.get(&(addr & !0xfff)).map_or(0, |p| p[((addr & 0xfff) / 4) as usize])
    }

    fn dev_read(&mut self, a: u64, size: u8) -> Result<u64, ()> {
        self.dev_touched = true;
        let r32 = |v: u32| Ok(v as u64);
        for k in 0..2 {
            let p = &mut self.pcie[k];
            if p.in_bar(a) {
                let v = p.mem_read(a & !3);
                self.update_devices();
                self.irq_dirty = true;
                return r32(v);
            }
            if (p.apb..p.apb + 0x100_0000).contains(&a) {
                return r32(p.bridge_read(a - p.apb));
            }
            if (p.cfg..p.cfg + 0x1000_0000).contains(&a) {
                let v = p.cfg_read((a - p.cfg) & !3);
                return Ok(((v as u64) >> (8 * (a & 3))) & (u64::MAX >> (64 - 8 * size.min(4) as u64)));
            }
        }
        if let Some(k) = STG_PCIE_LNKSTA.iter().position(|&o| a == STG_SYSCON + o) {
            let link = (self.pcie[k].link_up() as u32) << 5;
            return r32(*self.stub(a) | link);
        }
        match a {
            // USB0's OTG block: DID and RID of a DRD v1, and a status with the straps the glue
            // set, the ID pin high (no OTG adapter), no VBUS (no host on the port), and the
            // controller ready for the role OTGCMD asked for (latched in OTGSTS's own word)
            // (VisionFive 2 only: the Orange Pi RV's block reads zeros, as before)
            _ if self.board == Board::VisionFive2 && a == USB0_OTG => r32(0x0004_024e),
            _ if self.board == Board::VisionFive2 && a == USB0_OTG + 4 => r32(0x200),
            _ if self.board == Board::VisionFive2 && a == USB0_OTG + 0x14 => {
                let strap = (self.stub_value(STG_USB_MODE) >> 16) & 7;
                r32(strap << 12 | self.stub_value(a) & USB0_READY | 1)
            }
            _ if (SRAM_BASE..SRAM_BASE + SRAM_SIZE as u64).contains(&a) => {
                let o = (a - SRAM_BASE) as usize;
                let n = (size as usize).min(SRAM_SIZE - o);
                let mut b = [0u8; 8];
                b[..n].copy_from_slice(&self.sram.mem[o..o + n]);
                Ok(u64::from_le_bytes(b))
            }
            // AON syscon: the boot-mode straps (bits 1:0): the SPI NOR flash or the microSD card
            _ if a == BOOT_MODE_REG => r32((*self.stub(a) & !3) | self.boot_mode),
            // (Config is the low word of the controller's first doubleword)
            _ if a & !7 == CCACHE && a + size as u64 <= CCACHE + 4 => {
                Ok((CCACHE_CONFIG >> (8 * (a - CCACHE))) as u64 & (u64::MAX >> (64 - 8 * size as u32)))
            }
            _ if a == CCACHE && size == 8 => Ok(CCACHE_CONFIG as u64 | (self.stub_value(CCACHE + 4) as u64) << 32),
            _ if (CCACHE_ZERO..CCACHE_ZERO + CCACHE_ZERO_SIZE).contains(&a) => Ok(0),
            _ if (crate::qspi::QSPI_BASE..crate::qspi::QSPI_BASE + crate::qspi::QSPI_SIZE).contains(&a) => {
                r32(self.qspi.read(a - crate::qspi::QSPI_BASE))
            }
            _ if (crate::qspi::QSPI_AHB..crate::qspi::QSPI_AHB + crate::qspi::QSPI_AHB_SIZE).contains(&a) => {
                let v = self.qspi.ahb_read(a - crate::qspi::QSPI_AHB, size);
                let l = self.qspi.irq();
                self.plic.set_level(crate::qspi::IRQ_QSPI, l);
                self.irq_dirty = true;
                Ok(v)
            }
            // DDR controller: the PHY's init is done (0x504 bit 31). Training (0x518 bit 1),
            // started by SPL's write to 0x514, shows as running for the first read after the
            // start (SPL's start check), then complete. The PHY's frequency-change request
            // word (PHY register 1) reads 0: no requests, so no clock switches.
            _ if a == DMC_CTRL + 0x504 => r32(*self.stub(a) | 1 << 31),
            _ if a == DMC_CTRL + 0x518 => {
                self.dmc_status_reads = self.dmc_status_reads.saturating_add(1);
                r32(if self.dmc_status_reads == 1 { 2 } else { 0 })
            }
            _ if a == DMC_PHY + 4 => r32(0),
            _ if (CLINT..CLINT + 0x10000).contains(&a) => {
                let t = self.mtime();
                Ok(self.clint.read(a - CLINT, size, t))
            }
            _ if (PLIC..PLIC + 0x400_0000).contains(&a) => {
                let v = self.plic.read(a - PLIC);
                self.irq_dirty = true;
                r32(v)
            }
            _ if (UART0..UART0 + 0x10000).contains(&a) => {
                let v = self.uart.read(a - UART0);
                self.update_devices();
                self.irq_dirty = true;
                r32(v)
            }
            _ if self.sdio1.contains(a) => {
                let v = self.sdio1.read(a - SDIO1);
                self.update_devices();
                self.irq_dirty = true;
                r32(v)
            }
            _ if self.sdio0.contains(a) => r32(self.sdio0.read(a - SDIO0)),
            _ if (SEC..SEC + 0x4000).contains(&a) => r32(self.sec.read(a - SEC)),
            _ if (DMA_BASE..DMA_BASE + DMA_SIZE).contains(&a) => r32(self.dmac.read(a - DMA_BASE)),
            _ if (PWMDAC_BASE..PWMDAC_BASE + PWMDAC_SIZE).contains(&a) => r32(self.pwmdac.read(a - PWMDAC_BASE)),
            _ if (I2S0_BASE..I2S0_BASE + I2S_SIZE).contains(&a) => r32(self.i2s.read(a - I2S0_BASE)),
            _ if (TEMP..TEMP + 0x10000).contains(&a) => r32(self.temp.read(a - TEMP)),
            _ if (TRNG..TRNG + 0x4000).contains(&a) => r32(self.trng.read(a - TRNG)),
            _ if (GPU_BASE..GPU_BASE + 0x10_0000).contains(&a) => Ok(self.gpu.read(a - GPU_BASE, size)),
            _ if (GMAC0..GMAC0 + 0x10000).contains(&a) => r32(self.gmac0.read(a - GMAC0)),
            _ if (DC_BASE..DC_BASE + DC_SIZE).contains(&a) => {
                let v = self.display.dc_read(a - DC_BASE);
                self.update_devices();
                self.irq_dirty = true;
                r32(v)
            }
            _ if (HDMI_BASE..HDMI_BASE + HDMI_SIZE).contains(&a) => {
                let v = self.display.hdmi_read(a - HDMI_BASE);
                self.update_devices();
                self.irq_dirty = true;
                r32(v)
            }
            _ if (GMAC1..GMAC1 + 0x10000).contains(&a) => r32(self.gmac1.read(a - GMAC1)),
            // GPIOIN: the inputs the board wires (the SD card-detect switch, Wi-Fi host wake)
            _ if a & !4 == SYSGPIO + 0x118 => {
                let inputs = self.gpio_inputs();
                r32((inputs >> (8 * (a - SYSGPIO - 0x118))) as u32)
            }
            _ if a & !4 == SYSGPIO + 0x108 => {
                let v = self.gpio_ris();
                r32((v >> (8 * (a - SYSGPIO - 0x108))) as u32)
            }
            _ if a & !4 == SYSGPIO + 0x110 => {
                let v = self.gpio_mis();
                r32((v >> (8 * (a - SYSGPIO - 0x110))) as u32)
            }
            _ if (UART1..UART1 + 0x10000).contains(&a) => {
                let v = self.uart1.read(a - UART1);
                self.bt_pump();
                self.update_devices();
                self.irq_dirty = true;
                r32(v)
            }
            _ if (SYSCRG..SYSCRG + 0x10000).contains(&a) => r32(self.syscrg.read(a - SYSCRG)),
            _ if (AONCRG..AONCRG + 0x10000).contains(&a) => r32(self.aoncrg.read(a - AONCRG)),
            _ if (STGCRG..STGCRG + 0x10000).contains(&a) => r32(self.stgcrg.read(a - STGCRG)),
            _ if (ISPCRG..ISPCRG + 0x10000).contains(&a) => r32(self.ispcrg.read(a - ISPCRG)),
            _ if (VOUTCRG..VOUTCRG + 0x10000).contains(&a) => r32(self.voutcrg.read(a - VOUTCRG)),
            _ if (SYS_SYSCON..SYS_SYSCON + 0x1000).contains(&a) => r32(self.sys_syscon.read(a - SYS_SYSCON)),
            _ if (PMU..PMU + 0x1000).contains(&a) => r32(self.pmu.read(a - PMU)),
            _ if I2C.iter().any(|&(b, _)| (b..b + 0x10000).contains(&a)) => {
                let k = I2C.iter().position(|&(b, _)| (b..b + 0x10000).contains(&a)).unwrap();
                let v = self.i2c[k].read(a - I2C[k].0);
                self.update_devices();
                self.irq_dirty = true;
                r32(v)
            }
            _ if a < RAM_BASE || (0x9_0000_0000..0xa_0000_0000).contains(&a) => {
                let lo = *self.stub(a & !3) as u64;
                Ok(match size {
                    8 => lo | (*self.stub((a & !3) + 4) as u64) << 32,
                    _ => (lo >> (8 * (a & 3))) & (u64::MAX >> (64 - 8 * size as u64)),
                })
            }
            _ => Err(()),
        }
    }

    fn dev_write(&mut self, a: u64, size: u8, v: u64) -> Result<(), ()> {
        self.dev_touched = true;
        let v32 = v as u32;
        for k in 0..2 {
            if self.pcie[k].in_bar(a) {
                self.pcie[k].mem_write(a & !3, v32, &mut self.ram.mem, &mut self.usb);
                self.update_devices();
                self.irq_dirty = true;
                return Ok(());
            }
            let (apb, cfg) = (self.pcie[k].apb, self.pcie[k].cfg);
            if (apb..apb + 0x100_0000).contains(&a) {
                self.pcie[k].bridge_write(a - apb, v32);
                self.update_devices();
                self.irq_dirty = true;
                return Ok(());
            }
            if (cfg..cfg + 0x1000_0000).contains(&a) {
                let o = (a - cfg) & !3;
                let v = if size >= 4 {
                    v32
                } else {
                    let sh = 8 * (a & 3);
                    let mask = ((1u64 << (8 * size as u64)) - 1) as u32;
                    (self.pcie[k].cfg_read(o) & !(mask << sh)) | ((v32 & mask) << sh)
                };
                self.pcie[k].cfg_write(o, v);
                return Ok(());
            }
        }
        match a {
            _ if a & !3 == CCACHE || (CCACHE_ZERO..CCACHE_ZERO + CCACHE_ZERO_SIZE).contains(&a) => {}
            _ if a == DMC_CTRL + 0x514 => {
                self.dmc_status_reads = 0;
                *self.stub(a) = v32;
            }
            // USB0's OTGCMD on the VisionFive 2: DEV_BUS_REQ (bit 0) and HOST_BUS_REQ (1) make
            // the controller ready as a device (OTGSTS bit 27) or a host (26); DEV_BUS_DROP (8)
            // and HOST_BUS_DROP (9) take that back; other commands leave it. OTGSTS is read-only.
            _ if self.board == Board::VisionFive2 && a == USB0_OTG + 0x10 => {
                *self.stub(a) = v32;
                let sts = self.stub(USB0_OTG + 0x14);
                *sts &= !((v32 >> 8 & 1) << 27 | (v32 >> 9 & 1) << 26);
                *sts |= (v32 & 1) << 27 | (v32 >> 1 & 1) << 26;
            }
            _ if self.board == Board::VisionFive2 && a == USB0_OTG + 0x14 => {}
            _ if (SRAM_BASE..SRAM_BASE + SRAM_SIZE as u64).contains(&a) => {
                let o = (a - SRAM_BASE) as usize;
                let n = (size as usize).min(SRAM_SIZE - o);
                self.sram.mem[o..o + n].copy_from_slice(&v.to_le_bytes()[..n]);
            }
            _ if (crate::qspi::QSPI_BASE..crate::qspi::QSPI_BASE + crate::qspi::QSPI_SIZE).contains(&a) => {
                self.qspi.write(a - crate::qspi::QSPI_BASE, v32);
                let l = self.qspi.irq();
                self.plic.set_level(crate::qspi::IRQ_QSPI, l);
                self.irq_dirty = true;
            }
            _ if (crate::qspi::QSPI_AHB..crate::qspi::QSPI_AHB + crate::qspi::QSPI_AHB_SIZE).contains(&a) => {
                self.qspi.ahb_write(size, v);
                let l = self.qspi.irq();
                self.plic.set_level(crate::qspi::IRQ_QSPI, l);
                self.irq_dirty = true;
            }
            _ if (CLINT..CLINT + 0x10000).contains(&a) => {
                self.clint.write(a - CLINT, size, v);
                self.irq_dirty = true;
            }
            _ if (PLIC..PLIC + 0x400_0000).contains(&a) => {
                self.plic.write(a - PLIC, v32);
                self.irq_dirty = true;
            }
            _ if (UART0..UART0 + 0x10000).contains(&a) => {
                self.uart.write(a - UART0, v32);
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if self.sdio1.contains(a) => {
                self.sdio1.write_dma(a - SDIO1, v32, &mut crate::dwmmc::DmaMem { dram: &mut self.ram, sram: Some(&mut self.sram) });
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if (DMA_BASE..DMA_BASE + DMA_SIZE).contains(&a) => {
                let (dac_rate, i2s_rate) = (self.sample_rate(), self.i2s_rate());
                let mut sinks = Sinks { dac: &mut self.pwmdac, dac_rate, i2s: &mut self.i2s, i2s_rate };
                self.dmac.write(a - DMA_BASE, v32, &mut self.ram.mem, RAM_BASE, &mut sinks);
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if (I2S0_BASE..I2S0_BASE + I2S_SIZE).contains(&a) => {
                let rate = self.i2s_rate();
                self.i2s.write(a - I2S0_BASE, v32, rate);
            }
            _ if (PWMDAC_BASE..PWMDAC_BASE + PWMDAC_SIZE).contains(&a) => {
                let rate = self.sample_rate();
                self.pwmdac.write(a - PWMDAC_BASE, v32, rate);
            }
            _ if (GPU_BASE..GPU_BASE + 0x10_0000).contains(&a) => {
                self.gpu.write(a - GPU_BASE, size, v, &mut self.ram);
                let g = self.gpu.irq();
                self.plic.set_level(IRQ_GPU, g);
                self.irq_dirty = true;
            }
            _ if (TRNG..TRNG + 0x4000).contains(&a) => {
                self.trng.write(a - TRNG, v32);
                let t = self.trng.irq();
                self.plic.set_level(IRQ_TRNG, t);
                self.irq_dirty = true;
            }
            _ if (TEMP..TEMP + 0x10000).contains(&a) => {
                if self.temp.write(a - TEMP, v32) {
                    self.plic.trigger(IRQ_TEMP);
                    self.irq_dirty = true;
                }
            }
            // GPIOIC: a 0 -> 1 pulse on a bit clears that pin's latched edge
            _ if a & !4 == SYSGPIO + 0xe8 => {
                let old = *self.stub(a);
                let shift = 8 * (a - SYSGPIO - 0xe8);
                self.gpio_edges &= !(((v32 & !old) as u64) << shift);
                *self.stub(a) = v32;
                self.gpio_cfg[((a - SYSGPIO - 0xe0) / 4) as usize] = v32;
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if (SYSGPIO + 0xe0..SYSGPIO + 0x108).contains(&a) => {
                *self.stub(a & !3) = v32;
                self.gpio_cfg[(((a & !3) - SYSGPIO - 0xe0) / 4) as usize] = v32;
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if (DC_BASE..DC_BASE + DC_SIZE).contains(&a) => {
                self.display.dc_write(a - DC_BASE, v32);
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if (HDMI_BASE..HDMI_BASE + HDMI_SIZE).contains(&a) => {
                self.display.hdmi_write(a - HDMI_BASE, v32);
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if (GMAC0..GMAC0 + 0x10000).contains(&a) => {
                if self.gmac0.write(a - GMAC0, v32) {
                    self.gmac0.service(&mut self.ram);
                    if !self.gmac0.tx_out.is_empty() {
                        self.net_next = self.now; // hand the frames to the network soon
                    }
                }
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if (GMAC1..GMAC1 + 0x10000).contains(&a) => {
                if self.gmac1.write(a - GMAC1, v32) {
                    self.gmac1.service(&mut self.ram);
                    self.gmac1.tx_out.clear(); // nothing is connected to GMAC1
                }
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if (SEC..SEC + 0x4000).contains(&a) => {
                self.sec.write(a - SEC, v32);
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if self.sdio0.contains(a) => {
                self.sdio0.write_dma(a - SDIO0, v32, &mut crate::dwmmc::DmaMem { dram: &mut self.ram, sram: Some(&mut self.sram) });
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if (UART1..UART1 + 0x10000).contains(&a) => {
                self.uart1.write(a - UART1, v32);
                self.bt_pump();
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if (SYSCRG..SYSCRG + 0x10000).contains(&a) => self.syscrg.write(a - SYSCRG, v32),
            _ if (AONCRG..AONCRG + 0x10000).contains(&a) => self.aoncrg.write(a - AONCRG, v32),
            _ if (STGCRG..STGCRG + 0x10000).contains(&a) => self.stgcrg.write(a - STGCRG, v32),
            _ if (ISPCRG..ISPCRG + 0x10000).contains(&a) => self.ispcrg.write(a - ISPCRG, v32),
            _ if (VOUTCRG..VOUTCRG + 0x10000).contains(&a) => self.voutcrg.write(a - VOUTCRG, v32),
            _ if (SYS_SYSCON..SYS_SYSCON + 0x1000).contains(&a) => self.sys_syscon.write(a - SYS_SYSCON, v32),
            _ if (PMU..PMU + 0x1000).contains(&a) => {
                let was = self.pmu.on;
                self.pmu.write(a - PMU, v32);
                if was & crate::devices::PMU_VOUT != 0 && self.pmu.on & crate::devices::PMU_VOUT == 0 {
                    // the domain's devices lose their state: the DC8200, the HDMI transmitter
                    // and the VOUT clock and reset generator
                    self.display.power_off();
                    self.voutcrg = Crg::new(0x10000, 0x48, 0x4c, 1);
                    self.update_devices();
                    self.irq_dirty = true;
                }
            }
            _ if I2C.iter().any(|&(b, _)| (b..b + 0x10000).contains(&a)) => {
                let k = I2C.iter().position(|&(b, _)| (b..b + 0x10000).contains(&a)).unwrap();
                self.i2c[k].write(a - I2C[k].0, v32);
                self.update_devices();
                self.irq_dirty = true;
            }
            _ if a < RAM_BASE || (0x9_0000_0000..0xa_0000_0000).contains(&a) => match size {
                8 => {
                    *self.stub(a & !3) = v as u32;
                    *self.stub((a & !3) + 4) = (v >> 32) as u32;
                }
                4 => *self.stub(a & !3) = v32,
                _ => {
                    let sh = 8 * (a & 3);
                    let mask = ((1u64 << (8 * size as u64)) - 1) as u32;
                    let w = self.stub(a & !3);
                    *w = (*w & !(mask << sh)) | ((v32 & mask) << sh);
                }
            },
            _ => return Err(()),
        }
        if a & !3 == SYSGPIO + 0x40 + 4 * (RESTART_GPIO / 4) || a & !3 == SYSGPIO + 4 * (RESTART_GPIO / 4) {
            // the pin's output signal (DOUT, 7 bits) is 1 (high) and its output enable
            // (DOEN, 6 bits) is 0 (enabled)
            let shift = 8 * (RESTART_GPIO % 4);
            let dout = (*self.stub(SYSGPIO + 0x40 + 4 * (RESTART_GPIO / 4)) >> shift) & 0x7f;
            let doen = (*self.stub(SYSGPIO + 4 * (RESTART_GPIO / 4)) >> shift) & 0x3f;
            if dout == 1 && doen == 0 {
                self.gpio_reset = true;
            }
        }
        Ok(())
    }
}

impl Bus for Soc {
    #[inline(always)]
    fn ram_base(&self) -> u64 {
        RAM_BASE
    }
    #[inline(always)]
    fn ram(&mut self) -> &mut [u8] {
        &mut self.ram.mem
    }
    fn read(&mut self, addr: u64, size: u8) -> Result<u64, ()> {
        let mut o = addr.wrapping_sub(RAM_BASE);
        if o >= self.ram.mem.len() as u64 {
            o = addr.wrapping_sub(RAM_BASE + DRAM_UNCACHED);
        }
        if o + size as u64 <= self.ram.mem.len() as u64 {
            let o = o as usize;
            let mut b = [0u8; 8];
            b[..size as usize].copy_from_slice(&self.ram.mem[o..o + size as usize]);
            return Ok(u64::from_le_bytes(b));
        }
        self.dev_read(addr, size)
    }
    fn write(&mut self, addr: u64, size: u8, v: u64) -> Result<(), ()> {
        let mut o = addr.wrapping_sub(RAM_BASE);
        if o >= self.ram.mem.len() as u64 {
            o = addr.wrapping_sub(RAM_BASE + DRAM_UNCACHED);
        }
        if o + size as u64 <= self.ram.mem.len() as u64 {
            let o = o as usize;
            self.ram.mem[o..o + size as usize].copy_from_slice(&v.to_le_bytes()[..size as usize]);
            return Ok(());
        }
        self.dev_write(addr, size, v)
    }
    fn mtime(&mut self) -> u64 {
        Soc::mtime(self)
    }
    #[inline(always)]
    fn irq_update(&mut self) -> Option<u64> {
        if self.irq_dirty {
            self.irq_dirty = false;
            Some(self.lines(self.cur))
        } else {
            None
        }
    }
}

pub struct Machine {
    pub harts: Vec<Hart>,
    pub state: [HartState; HARTS],
    pub soc: Soc,
    /// virtual nanoseconds not yet added to `soc.now` (1 ns per instruction per hart)
    rr: usize,
    /// the block JIT (shared by the harts: compiled code is keyed by physical address)
    jit: Option<Box<riscv64::jit::Jit>>,
    /// a debugger's breakpoints (`debug_breakpoint`)
    pub breakpoints: emu_core::debug::Breakpoints,
}

impl Machine {
    /// An Orange Pi RV.
    pub fn new(ram_size: usize) -> Self {
        Self::with_board(Board::OrangePiRv, ram_size)
    }

    pub fn with_board(board: Board, ram_size: usize) -> Self {
        let harts = (0..HARTS as u64).map(|h| Hart::new(Identity::sifive_u74(h))).collect();
        Machine { harts, state: [HartState::Off; HARTS], soc: Soc::with_board(board, ram_size), rr: 0, jit: None, breakpoints: Default::default() }
    }

    pub fn load(&mut self, addr: u64, bytes: &[u8]) -> Result<(), String> {
        let o = addr.checked_sub(RAM_BASE).ok_or("below RAM")? as usize;
        let end = o + bytes.len();
        if end > self.soc.ram.mem.len() {
            return Err(format!("{:#x}+{:#x} is beyond RAM", addr, bytes.len()));
        }
        self.soc.ram.mem[o..end].copy_from_slice(bytes);
        Ok(())
    }

    /// Virtual time in nanoseconds.
    pub fn now(&self) -> u64 {
        self.soc.now
    }

    pub fn instret(&self) -> u64 {
        self.harts.iter().map(|h| h.instret).sum()
    }

    /// The earliest timer deadline of a running hart, in ns.
    fn next_deadline(&self) -> u64 {
        (0..HARTS)
            .filter(|&h| self.state[h] == HartState::Run)
            .map(|h| self.soc.clint.mtimecmp[h].saturating_mul(NS_PER_TICK))
            // an expired timer whose interrupt is off wakes nobody: it must not stop time
            .filter(|&t| t > self.soc.now)
            .min()
            .unwrap_or(u64::MAX)
    }

    pub fn idle_until(&mut self, time_ns: u64) {
        if time_ns > self.soc.now && time_ns != u64::MAX {
            self.soc.now = time_ns;
        }
    }

    /// Run up to `budget` instructions across the harts. `Stop::Idle(deadline)` when every
    /// running hart waits for an interrupt that nothing raises before `deadline`.
    pub fn run(&mut self, budget: u64) -> Stop {
        let mut left = budget;
        while left > 0 {
            let mut ran = 0;
            let mut debug_stop = None;
            // time moved (or devices ticked) since the last round
            self.soc.dev_touched = true;
            for _ in 0..HARTS {
                let h = self.rr;
                self.rr = (self.rr + 1) % HARTS;
                if self.state[h] != HartState::Run {
                    continue;
                }
                if std::mem::take(&mut self.soc.dev_touched) {
                    self.soc.update_devices();
                }
                let lines = self.soc.lines(h);
                let hart = &mut self.harts[h];
                hart.irq_lines = lines;
                if hart.wfi && !hart.interrupt_pending() {
                    continue;
                }
                self.soc.cur = h;
                // another hart may have written the reserved location since
                hart.reservation = u64::MAX;
                let debugging = !self.breakpoints.at.is_empty() || !hart.watch.is_empty();
                let n = match self.jit.as_mut() {
                    _ if debugging => {
                        let (n, stop) = hart.run_debug(&mut self.soc, QUANTUM.min(left), h, &mut self.breakpoints);
                        debug_stop = stop;
                        n
                    }
                    Some(jit) => riscv64::jit::run(hart, &mut self.soc, jit, QUANTUM.min(left)),
                    None => hart.run(&mut self.soc, QUANTUM.min(left)),
                };
                ran = ran.max(n);
                if debug_stop.is_some() {
                    break;
                }
            }
            if let Some(stop) = self.power_request() {
                return stop;
            }
            if self.soc.net.is_some() {
                self.soc.pump_network();
            }
            let vblank = self.soc.display.update(self.soc.now).unwrap_or(u64::MAX);
            let usb = self.soc.usb_tick();
            let audio = self.soc.audio_tick();
            self.soc.sdio0.tick(self.soc.now);
            let wifi = self.soc.sdio0.next_event();
            let bt = self.soc.bt_tick();
            if let Some(stop) = debug_stop {
                self.soc.now += ran;
                return stop;
            }
            if ran == 0 {
                return Stop::Idle(self.next_deadline().min(self.soc.network_deadline()).min(vblank).min(usb).min(audio).min(bt).min(wifi));
            }
            self.soc.now += ran;
            left = left.saturating_sub(ran);
        }
        Stop::Budget
    }

    /// A debugger's breakpoint at `addr` (the harts are interpreted while any is set).
    pub fn debug_breakpoint(&mut self, addr: u64, insert: bool) {
        self.breakpoints.set(addr, insert);
    }

    /// Watch [addr, addr + len) for accesses of `kind` (`emu_core::debug::WATCH_*`) on every hart.
    pub fn debug_watch(&mut self, addr: u64, len: u64, kind: u8, insert: bool) {
        for h in &mut self.harts {
            h.watch.set(addr, len, kind, insert);
        }
    }

    /// A reset or power-off the guest has asked the GPIO or the PMIC for.
    fn power_request(&mut self) -> Option<Stop> {
        if std::mem::take(&mut self.soc.gpio_reset) {
            return Some(Stop::Reset);
        }
        match self.soc.i2c[5].device::<Axp15060>(PMIC_ADDR).map(|p| std::mem::replace(&mut p.request, PowerRequest::None)) {
            Some(PowerRequest::Reset) => Some(Stop::Reset),
            Some(PowerRequest::Off) => Some(Stop::PowerOff),
            _ => None,
        }
    }

    /// Execute one instruction on hart `k` (interpreted; a hart in WFI is woken, as the ISA
    /// allows); a stop it causes, if any.
    pub fn debug_step(&mut self, k: usize) -> Option<Stop> {
        if self.state[k] != HartState::Run {
            return None;
        }
        self.breakpoints.begin_step(k, self.harts[k].pc);
        self.soc.update_devices();
        // a hart's reservation lasts over its own steps; another's turn ends it
        let changed = self.soc.cur != k;
        self.soc.cur = k;
        let lines = self.soc.lines(k);
        let hart = &mut self.harts[k];
        hart.irq_lines = lines;
        hart.wfi = false;
        if changed {
            hart.reservation = u64::MAX;
        }
        let (n, stop) = hart.run_debug(&mut self.soc, 1, k, &mut self.breakpoints);
        self.breakpoints.end_step(k);
        self.soc.now += n;
        self.soc.dev_touched = true;
        stop.or_else(|| self.power_request())
    }

    /// The RAM behind [va, va + len) as hart `k` maps it, a page at a time.
    fn debug_pages(&mut self, k: usize, va: u64, len: usize) -> Option<Vec<(usize, usize)>> {
        let (mut pages, mut done) = (Vec::new(), 0);
        while done < len {
            let a = va.wrapping_add(done as u64);
            let o = self.harts[k].debug_translate(&mut self.soc, a)?.checked_sub(RAM_BASE)? as usize;
            let n = (len - done).min(0x1000 - (a & 0xfff) as usize);
            if o.checked_add(n)? > self.soc.ram.mem.len() {
                return None;
            }
            pages.push((o, n));
            done += n;
        }
        Some(pages)
    }

    /// Guest RAM at virtual address `va` as hart `k` sees it.
    pub fn debug_read(&mut self, k: usize, va: u64, len: usize) -> Option<Vec<u8>> {
        let pages = self.debug_pages(k, va, len)?;
        Some(pages.into_iter().flat_map(|(o, n)| self.soc.ram.mem[o..o + n].to_vec()).collect())
    }

    /// Write guest RAM at virtual address `va`; compiled code is dropped.
    pub fn debug_write(&mut self, k: usize, va: u64, data: &[u8]) -> bool {
        let Some(pages) = self.debug_pages(k, va, data.len()) else { return false };
        let mut done = 0;
        for (o, n) in pages {
            self.soc.ram.mem[o..o + n].copy_from_slice(&data[done..done + n]);
            done += n;
        }
        if let Some(j) = self.jit.as_mut() {
            j.flush();
        }
        for h in &mut self.harts {
            h.tlb.jflush();
        }
        true
    }

    /// Plug GMAC0's port into the virtual 10.0.2.0/24 network (DHCP, DNS, ICMP); `nat` also
    /// relays guest TCP/UDP to the host's network (native builds only).
    pub fn connect_network(&mut self, nat: bool, log: bool) {
        let mut net = sbc_net::net::VirtualNet::new(log);
        #[cfg(not(target_arch = "wasm32"))]
        if nat {
            net.nat = Some(sbc_net::nat::Nat::new(log));
        }
        let _ = nat;
        self.soc.net = Some(net);
        // the Wi-Fi access point's network (isolated: DHCP, DNS and local services), on a
        // board with a Wi-Fi module
        if self.soc.sdio0.sdio.is_some() {
            self.soc.wifi_net = Some(sbc_net::net::VirtualNet::new(log));
        }
        if let Some((_, phy)) = self.soc.gmac0.phy.as_mut() {
            phy.set_link(true);
        }
    }

    /// Turn the block JIT on or off (browser builds have one: `riscv64::jit`).
    pub fn set_jit(&mut self, on: bool) {
        if !on {
            self.jit = None;
        } else if self.jit.is_none() && riscv64::jit::AVAILABLE {
            self.jit = Some(Box::default());
        }
    }
    pub fn jit_enabled(&self) -> bool {
        self.jit.is_some()
    }
    /// Executions before a block is compiled.
    pub fn set_jit_hot(&mut self, n: u32) {
        if let Some(j) = self.jit.as_mut() {
            j.hot = n.max(1);
        }
    }
    /// Regions compiled so far.
    pub fn jit_compiled(&self) -> u64 {
        self.jit.as_ref().map_or(0, |j| j.compiled)
    }
    /// The JIT's counters: (regions compiled, regions dropped because their code changed,
    /// full flushes).
    pub fn jit_stats(&self) -> Option<(u64, u64, u64)> {
        self.jit.as_ref().map(|j| (j.compiled, j.invalidated, j.flushes))
    }

    pub fn serial_input(&mut self, byte: u8) -> bool {
        let ok = self.soc.uart.push_rx(byte);
        self.soc.update_devices();
        ok
    }

    pub fn serial_output(&self) -> &[u8] {
        &self.soc.uart.out
    }

    pub fn take_serial_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.soc.uart.out)
    }
}

// ---------------------------------------------------------------------- snapshots

emu_core::snap_struct!(Soc {
    ram, sram, dmc_status_reads, clint, plic, uart, uart1, bt, syscrg, aoncrg, stgcrg, ispcrg, voutcrg, sys_syscon, pmu, i2c, sec,
    dmac, pwmdac, i2s, pcie, usb, temp, gpu, trng, display, gmac0, gmac1, net_next, sdio0, sdio1, gpio_reset, gpio_prev,
    gpio_edges, gpio_cfg, stubs, qspi, boot_mode, now, cur, irq_dirty, dev_touched,
} fitted { net: "a network (--net)", wifi_net: "a network (--net)" } skip { board, audio_source }
after |s| {
    if s.cur >= HARTS { return Err(emu_core::snap::SnapError(format!("hart {} of {HARTS}", s.cur))); }
    if s.stubs.iter().any(|(&at, page)| page.len() != 1024 || at & 0xfff != 0) { return Err(emu_core::snap::SnapError("a device page of another size".into())); }
    check_time(s.now, "the machine")
});
emu_core::snap_enum!(HartState { Off, Run });

/// Virtual time no guest reaches (146 years): deadlines are computed by adding to it.
pub(crate) const MAX_TIME_NS: u64 = 1 << 62;

/// A clock in a snapshot: refused past `MAX_TIME_NS` (only a hand-made file gets there).
pub(crate) fn check_time(ns: u64, what: &str) -> Result<(), emu_core::snap::SnapError> {
    if ns > MAX_TIME_NS { return Err(emu_core::snap::SnapError(format!("{what}: virtual time {ns} ns is out of range"))); }
    Ok(())
}

/// The error a restore gives after `spoil` changed the saved machine's state: what a hand-made
/// snapshot can hold. Panics if the restore succeeds.
#[cfg(test)]
pub(crate) fn refused(spoil: impl FnOnce(&mut Machine)) -> String {
    let mut m = Machine::new(8 << 20);
    spoil(&mut m);
    let file = m.save().unwrap();
    match Machine::new(8 << 20).restore(&file) {
        Ok(()) => panic!("a snapshot the guest could not have made was restored"),
        Err(e) => e,
    }
}

/// Snapshots: harts, devices, virtual time, what was written to the disks and the flash, and RAM.
/// See `docs/snapshots.md`.
impl Machine {
    /// Of the layout: raise it when what is saved changes.
    /// 2: the GPU firmware serves DDK 1.19 too (its driver, page table geometry, config subheap)
    const VERSION: u32 = 2;

    fn disks(&self) -> [Option<&dyn emu_core::disk::Disk>; 3] {
        [
            self.soc.sdio1.card.0.disk.as_deref(),
            self.soc.pcie.iter().find_map(|p| p.nvme.as_ref()).and_then(|n| n.disk.as_deref()).map(|d| d as &dyn emu_core::disk::Disk),
            self.soc.usb.storage.as_ref().map(|s| &*s.disk as &dyn emu_core::disk::Disk),
        ]
    }

    /// The machine as a snapshot file; an error when it has state that cannot be saved (a disk
    /// that writes through to its image).
    pub fn save(&self) -> Result<Vec<u8>, String> {
        for d in self.disks() { emu_core::snap::check_disk(d)?; }
        Ok(emu_core::snap::pack(self.soc.board.id(), Self::VERSION, &self.state()))
    }

    /// Continue from a snapshot made by `save`. After an error the machine is in pieces.
    pub fn restore(&mut self, file: &[u8]) -> Result<(), String> {
        let sectors = self.disks().iter().flatten().map(|d| d.sectors()).sum();
        let limit = emu_core::snap::limit(self.soc.ram.mem.len(), sectors);
        let state = emu_core::snap::unpack(self.soc.board.id(), Self::VERSION, limit, file).map_err(|e| e.0)?;
        self.load_state(&state).map_err(|e| e.0)
    }

    /// The state in a snapshot, unpacked.
    pub fn state(&self) -> Vec<u8> {
        use emu_core::snap::Snap;
        let Self { harts, state, soc, rr, jit: _, breakpoints: _ } = self;
        let mut w = emu_core::snap::W::default();
        emu_core::snap::save_each(&mut w, harts);
        emu_core::snap::save_each(&mut w, state);
        soc.save(&mut w);
        rr.save(&mut w);
        w.0
    }

    fn load_state(&mut self, state: &[u8]) -> Result<(), emu_core::snap::SnapError> {
        use emu_core::snap::Snap;
        let r = &mut emu_core::snap::R::new(state);
        emu_core::snap::load_each(r, &mut self.harts, "harts")?;
        emu_core::snap::load_each(r, &mut self.state, "harts")?;
        self.soc.load(r)?;
        self.rr.load(r)?;
        if self.rr >= HARTS { return Err(emu_core::snap::SnapError(format!("hart {} of {HARTS}", self.rr))); }
        if r.p != state.len() { return Err(emu_core::snap::SnapError(format!("{} bytes too many", state.len() - r.p))); }
        // compiled code is of the RAM that was here
        if let Some(j) = self.jit.as_mut() { j.flush(); }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine restores; with a clock no guest reaches, it is refused.
    #[test]
    fn a_snapshot_with_an_impossible_clock_is_refused() {
        Machine::new(8 << 20).restore(&Machine::new(8 << 20).save().unwrap()).unwrap();
        assert!(refused(|m| m.soc.now = u64::MAX - 1).contains("virtual time"));
    }

    /// U-Boot's boot logo leaves the DC8200 with its interrupts enabled and a vblank latched;
    /// StarFive's 6.6 driver doesn't acknowledge it before its first modeset, so the
    /// controller must lose it when the VOUT domain powers off, as on the chip.
    #[test]
    fn powering_off_vout_resets_the_display_controller() {
        use crate::display::{DC_BASE, IRQ_DC};
        let mut m = Machine::new(8 << 20);
        m.soc.dev_write(PMU + 0x0c, 4, 0x10).unwrap();
        m.soc.dev_write(DC_BASE + 0x14, 4, 0xc000_1fff).unwrap();
        m.soc.dev_write(DC_BASE + 0x1418, 4, 1 << 12).unwrap();
        m.soc.display.update(0);
        m.soc.update_devices();
        assert!(m.soc.display.irq() && m.soc.plic.raised().contains(&IRQ_DC));
        // switching another domain (ISP) on and off leaves it
        m.soc.dev_write(PMU + 0x0c, 4, 0x20).unwrap();
        m.soc.dev_write(PMU + 0x10, 4, 0x20).unwrap();
        assert!(m.soc.display.irq());
        m.soc.dev_write(VOUTCRG + 0x10, 4, 0).unwrap(); // a clock gated
        m.soc.dev_write(PMU + 0x10, 4, 0x10).unwrap();
        assert!(!m.soc.display.irq() && !m.soc.plic.raised().contains(&IRQ_DC));
        assert_eq!((m.soc.display.dc_read(0x14), m.soc.display.dc_read(0x1418)), (0, 0));
        assert_eq!(m.soc.dev_read(VOUTCRG + 0x10, 4).unwrap(), 0x8000_0001, "VOUTCRG back at its reset values");
    }

    /// The L2 cache controller's Config (8 banks, 16 ways, 256 sets per bank, 64-byte
    /// blocks), which StarFive's kernel sizes its flush by; the zero device it flushes
    /// through reads 0 and keeps no state.
    #[test]
    fn the_l2_cache_reports_its_geometry() {
        let mut m = Machine::new(8 << 20);
        assert_eq!(m.soc.dev_read(CCACHE, 4).unwrap(), 0x0608_1008);
        m.soc.dev_write(CCACHE, 4, 0).unwrap();
        assert_eq!(m.soc.dev_read(CCACHE, 4).unwrap(), 0x0608_1008, "read-only");
        // the ways field as a byte, the low half, and the doubleword
        assert_eq!(m.soc.dev_read(CCACHE + 1, 1).unwrap(), 16);
        assert_eq!(m.soc.dev_read(CCACHE + 2, 2).unwrap(), 0x0608);
        assert_eq!(m.soc.dev_read(CCACHE, 8).unwrap() & 0xffff_ffff, 0x0608_1008);
        m.soc.firmware_l2_ways();
        assert_eq!(m.soc.dev_read(CCACHE + 8, 4).unwrap(), 15, "SPL's WayEnable: all 16 ways");
        for a in (CCACHE_ZERO..CCACHE_ZERO + 0x20_0000).step_by(64) {
            m.soc.dev_write(a, 8, 0).unwrap();
        }
        assert_eq!(m.soc.dev_read(CCACHE_ZERO + 0x1000, 8).unwrap(), 0);
        assert!(!m.soc.stubs.keys().any(|&p| (CCACHE_ZERO..CCACHE_ZERO + CCACHE_ZERO_SIZE).contains(&p)));
    }

    /// The VisionFive 2 as it is wired: a PHY on GMAC1 too (no cable), no Wi-Fi module on
    /// SDIO0, the microSD card detect active low, USB0 strapped as the glue driver sets it; and
    /// its snapshots are its own.
    #[test]
    fn the_visionfive_2_is_wired_as_the_board() {
        let mut opi = Machine::new(8 << 20);
        let mut vf2 = Machine::with_board(Board::VisionFive2, 8 << 20);
        assert!(opi.soc.gmac1.phy.is_none() && vf2.soc.gmac1.phy.is_some());
        vf2.connect_network(false, false);
        assert!(vf2.soc.wifi_net.is_none(), "no Wi-Fi module, no Wi-Fi network");
        // the PHYs' real-time link status (register 17, bit 10)
        assert!(vf2.soc.gmac0.phy.as_mut().unwrap().1.read(17) & 1 << 10 != 0, "GMAC0's port has the network");
        assert!(vf2.soc.gmac1.phy.as_mut().unwrap().1.read(17) & 1 << 10 == 0, "GMAC1's has no cable");
        assert!(opi.soc.sdio0.sdio.is_some() && vf2.soc.sdio0.sdio.is_none());
        // GPIO41 (GPIOIN's high word, bit 9): an empty slot, then a card
        let cd = |m: &mut Machine| m.soc.dev_read(SYSGPIO + 0x11c, 4).unwrap() >> (SD_CD_GPIO - 32) & 1;
        assert_eq!((cd(&mut opi), cd(&mut vf2)), (0, 1));
        for m in [&mut opi, &mut vf2] {
            m.soc.sdio1.insert(Some(Box::new(emu_core::disk::MemDisk::new(2048))));
        }
        assert_eq!((cd(&mut opi), cd(&mut vf2)), (1, 0));
        // USB0's OTG status: the strap the glue wrote (device), then ready once asked for it
        let sts = |m: &mut Machine| m.soc.dev_read(USB0_OTG + 0x14, 4).unwrap();
        // (reading it creates no device state; the Orange Pi RV's reads zeros, as before)
        assert_eq!(sts(&mut vf2), 1);
        assert!(!vf2.soc.stubs.contains_key(&STG_SYSCON) && !vf2.soc.stubs.contains_key(&USB0_OTG));
        assert_eq!((opi.soc.dev_read(USB0_OTG, 4).unwrap(), sts(&mut opi)), (0, 0));
        vf2.soc.dev_write(STG_USB_MODE, 4, 1 << 18).unwrap();
        assert_eq!(sts(&mut vf2) >> 12 & 7, 4);
        assert_eq!(sts(&mut vf2) & 1 << 27, 0);
        vf2.soc.dev_write(USB0_OTG + 0x10, 4, 1 | 1 << 3).unwrap();
        assert_ne!(sts(&mut vf2) & 1 << 27, 0);
        vf2.soc.dev_write(USB0_OTG + 0x10, 4, 1 << 2).unwrap();
        assert_ne!(sts(&mut vf2) & 1 << 27, 0, "another command (OTG_EN) leaves the role");
        vf2.soc.dev_write(USB0_OTG + 0x14, 4, 0).unwrap();
        assert_ne!(sts(&mut vf2) & 1 << 27, 0, "OTGSTS is read-only");
        vf2.soc.dev_write(USB0_OTG + 0x10, 4, 1 << 8).unwrap();
        assert_eq!(sts(&mut vf2) & 3 << 26, 0, "DEV_BUS_DROP");
        // nothing answers on UART1 (no Bluetooth): an HCI_Reset gets no reply
        for b in [1, 3, 0x0c, 0] {
            vf2.soc.dev_write(UART1, 4, b).unwrap();
        }
        assert_eq!(vf2.soc.bt_tick(), u64::MAX);
        assert!(vf2.soc.bt.tx.is_empty() && vf2.soc.uart1.out.is_empty());
        // a VisionFive 2 snapshot restores into a VisionFive 2 only
        let file = Machine::with_board(Board::VisionFive2, 8 << 20).save().unwrap();
        Machine::with_board(Board::VisionFive2, 8 << 20).restore(&file).unwrap();
        assert!(Machine::new(8 << 20).restore(&file).unwrap_err().contains("'visionfive2', not 'orangepi-rv'"));
    }
}
