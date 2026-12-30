//! RK3588S on two boards, the Orange Pi 5 and the Radxa CM5 (`BoardModel`): up to four
//! Cortex-A55 and four Cortex-A76 cores, GICv3, UART2 and RAM. And the RK3566 on the Radxa Zero
//! 3W (`rk3566`): four A55 and the same blocks at the RK3566's addresses.
//! Direct Linux boot, generated reduced DT, firmware PSCI and SCMI services handled by host.
pub mod boot;
pub mod gic;
pub mod gpu_mmu;
pub mod gpu_cs;
pub mod gpu;
pub mod gpu_fw;
pub mod gpu_render;
pub mod gpu_shader;
pub mod gpu_compute;
pub mod gpu_resources;
pub mod gpu_tiler;
pub mod gpu_raster;
pub mod gpu_blend;
pub mod gpu_texture;
pub mod gpu_afbc;
pub mod uart;
pub mod display;
pub mod xhci;
pub mod nvme;
pub mod pcie;
#[cfg(not(target_arch = "wasm32"))]
mod mt;
pub mod mmc;
pub mod phy;
pub mod gmac;
pub mod i2c;
pub mod i2s_tdm;
pub mod es8388;
pub mod audio;
pub mod duck_audio;
pub mod duck_board;
pub mod camera_feed;
pub mod duck_spi;
pub mod duck_face;
pub mod mic;
pub mod duck_camera;
pub mod rk_iommu;
pub mod rkisp;
pub mod rkvenc;
/// The Microduck's Wi-Fi network: the access point's gateway, DHCP and DNS server.
pub const WIFI_GATEWAY: [u8; 4] = [192, 168, 4, 1];
pub mod grf;
pub mod gpio;
pub mod rk3566;
/// I2C7 (the RK3588's i2c7, `rockchip,rk3588-i2c`) and its interrupt
pub const I2C7: u64 = 0xfec9_0000;
pub const I2C7_IRQ: usize = 32 + 324;
pub mod asimov_mcb;
pub mod spi;
pub mod hdmi_qp;
pub mod scmi;
mod snapshot;
pub mod vop2;

use arm_a64::{Cpu, CpuProfile};
use emu_core::{Bus, Core, Fault, Stop, Trap};

pub const GMAC: u64 = 0xfe1c_0000;
/// The USB 3.0 host (usb_host2_xhci) and its interrupt.
pub const XHCI: u64 = 0xfcd0_0000;
pub const XHCI_IRQ: usize = 32 + 222;
pub const MMC: u64 = 0xfe2c_0000;
pub const UART2: u64 = 0xfeb5_0000;
pub const GICD: u64 = 0xfe60_0000;
pub const GICR: u64 = 0xfe68_0000;
/// One redistributor per core (the RK3588 has eight).
pub const GICR_SIZE: u64 = 0x10_0000;
pub const CNTFRQ: u64 = 24_000_000;
pub const UART_IRQ: usize = 32 + 333;

/// Which chip the machine is: the RK3588S (Orange Pi 5, Radxa CM5) or the RK3566 (Radxa Zero 3W).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Chip { #[default] Rk3588s, Rk3566 }

pub struct Soc {
    pub ram: Vec<u8>,
    /// the console: UART2 (on the RK3566 with a bus on UART2, UART3)
    pub uart: uart::Uart,
    pub chip: Chip,
    /// RK3566: UART2 when it is wired to a bus (`bus`), the Microduck's servos
    pub uart_bus: uart::Uart,
    /// RK3566: the other end of UART2 (`Machine::attach_uart2`)
    pub bus: Option<Box<dyn rk3566::Port>>,
    /// RK3566: the servo bus is UART3, not UART2 (the Microduck's own board: UART2 is only its
    /// console there, and a `serial2`/`serial3` alias swap keeps the bus `/dev/ttyS2`)
    pub bus_uart3: bool,
    /// RK3566: the GRFs' and clock units' registers, a store (`rk3566::REG_BLOCKS`)
    pub rk_regs: std::collections::BTreeMap<u64, u32>,
    /// RK3566: the USB OTG port's DWC3 in device mode, and the PC its cable leads to (the
    /// Microduck's USB-C gadget port; `Machine::attach_usb_pc` plugs the cable in)
    pub usb_otg: Option<Box<peripherals::dwc3::Dwc3>>,
    /// The Microduck: its RK809 (PMIC and codec) on I2C0, I2S1 to the speaker, the PDM
    /// microphones, and DMAC1 that feeds them (`duck_audio`)
    pub duck_audio: Option<Box<duck_audio::DuckAudio>>,
    /// The Microduck's factory identity: the OTP's chip id and the ID EEPROM on I2C1 (`duck_board`)
    pub duck_board: Option<Box<duck_board::DuckBoard>>,
    /// The Microduck's camera: the latest picture from outside (`--camera-feed`)
    pub camera_feed: Option<camera_feed::Feed>,
    /// The Microduck's depth frames and NFC tags from the world (`camera_feed::Feeds`)
    pub world_feeds: Option<camera_feed::Feeds>,
    /// The Microduck's RTC (in the RK817) at power-on, Unix seconds; `None`: the host's clock.
    /// A lock-step run sets it, so the guest's wall clock is the same every run.
    pub rtc_unix: Option<i64>,
    pub duck_spi: Option<Box<duck_spi::DuckSpi>>,
    pub duck_face: Option<Box<duck_face::DuckFace>>,
    pub duck_camera: Option<Box<duck_camera::DuckCamera>>,
    /// RK3566: UART4 and what is on it (`Machine::attach_uart4`)
    pub uart_remote: uart::Uart,
    /// The Microduck: UART1 (`/dev/ttyS1`) and the WQ9201S's Bluetooth controller on it
    pub uart_bt: uart::Uart,
    pub bt: Option<Box<peripherals::hci::HciController>>,
    /// The Microduck: SDMMC1, the SDIO slot, with the WQ9201S's Wi-Fi on it
    pub sdmmc1: Option<Box<rockchip_rk3288::dwmmc::DwMmc>>,
    pub remote: Option<Box<dyn rk3566::Port>>,
    /// RK3566: a board from outside this crate (`Machine::attach_extension`)
    pub ext: Option<Box<dyn rk3566::Extension>>,
    pub mmc: mmc::Mmc,
    pub gpu: gpu::Gpu,
    pub gmac: gmac::Gmac,
    pub net: Option<sbc_net::net::VirtualNet>,
    /// the Ethernet port wired to something outside the machine (a lock-step kernel's link,
    /// `Machine::connect_wire`) instead of `net`: the frames the guest sent, each with its time
    /// (ns), until the host takes them
    pub wire: Option<Vec<(u64, Vec<u8>)>>,
    pub gic: gic::Gic,
    pub display: display::Display,
    pub xhci: xhci::Xhci,
    /// the M.2 slot (PCIe 2.0 x1): empty or an NVMe SSD
    pub pcie: pcie::Pcie,
    /// the emulated USB devices: a keyboard and a tablet, and a stick with `--usb-drive`
    pub usb: emu_core::usb::Devices,
    /// the headphone codec (ES8388 on I2C6, I2S1) and HDMI audio (I2S5), fed by the PL330s
    pub audio: audio::Audio,
    /// I2C7: on the Asimov 1 motion control board, its LSM6DSV IMU (`asimov_mcb`); elsewhere empty
    pub i2c7: i2c::Rk3xI2c,
    /// the GRFs (syscons): SYS, VOP, VO1, HDPTXPHY0, PMU
    pub grf: [grf::Grf; 5],
    /// the I/O controller's registers (pin multiplexing, pulls, drive strength): a syscon the
    /// pin controller writes and nothing else reads
    pub ioc: grf::Grf,
    /// GPIO0..GPIO4
    pub gpio: [gpio::GpioBank; 5],
    /// SPI0, SPI1 and SPI4 (`spi::CONTROLLERS`)
    pub spi: [spi::Spi; 3],
    /// The GPIO (bank, pin) each SPI chip select is, when the board's device tree has `cs-gpios`
    /// (active low); `None`: the controller's own select (SER). The board's wiring, not state.
    pub spi_cs_gpio: [[Option<(usize, u32)>; spi::CHIP_SELECTS]; 3],
    /// The GPIO (bank, pin) each SPI device's interrupt output drives (active low): the board's
    /// wiring, as `spi_cs_gpio`.
    pub spi_irq_gpio: [[Option<(usize, u32)>; spi::CHIP_SELECTS]; 3],
    /// the display controller
    pub vop2: vop2::Vop2,
    /// the firmware's SCMI clocks and resets
    pub scmi: scmi::Scmi,
    /// virtual time (ns) at the last device update
    pub now: u64,
    /// HDMI0's transmitter (dw-hdmi-qp)
    pub hdmi: hdmi_qp::HdmiQp,
    /// HDMI0's PHY registers (Samsung HDPTX)
    pub hdptx: Vec<u32>,
    /// virtual time of the network's next poll (ns)
    pub next_net_poll: u64,
    pub dirty: bool,
    pub unknown: Vec<u64>,
}
impl Soc {
    fn read(&mut self, addr: u64, size: usize) -> Result<u64, Fault> {
        if addr.checked_add(size as u64).is_some_and(|end| end <= self.ram.len() as u64) {
            return Ok(self.ram[addr as usize..addr as usize+size].iter().enumerate()
                .fold(0, |v,(n,b)| v | ((*b as u64) << (8*n))));
        }
        if size == 8 { return Ok(self.read(addr,4)? | (self.read(addr+4,4)? << 32)); }
        if self.chip == Chip::Rk3566 { return self.rk3566_read(addr,size); }
        self.dirty = true;
        let word = if (0xfb000000..0xfb200000).contains(&addr) {self.gpu.read((addr-0xfb000000)&!3)}
        else if (GMAC..GMAC+0x10000).contains(&addr) { self.gmac.read((addr-GMAC)&!3) }
        else if (XHCI..XHCI+0x10000).contains(&addr) { self.xhci.read((addr-XHCI)&!3) }
        else if (pcie::ECAM..pcie::ECAM+pcie::ECAM_SIZE).contains(&addr) { self.pcie.cfg_read((addr-pcie::ECAM)&!3) }
        else if (pcie::MEM..pcie::MEM+pcie::MEM_SIZE).contains(&addr) { self.pcie.mem_read(addr&!3).unwrap_or(u32::MAX) }
        else if (MMC..MMC+0x4000).contains(&addr) { self.mmc.read((addr-MMC)&!3) }
        else if audio::Audio::contains(addr) { self.audio.read(addr&!3) }
        else if (I2C7..I2C7+i2c::SIZE).contains(&addr) { self.i2c7.now_ns=self.now; self.i2c7.read(addr-I2C7) }
        else if let Some((k,off))=Self::grf_at(addr) { self.grf_read(k,off) }
        else if (hdmi_qp::BASE..hdmi_qp::BASE+hdmi_qp::SIZE).contains(&addr) { self.hdmi.read((addr-hdmi_qp::BASE)&!3) }
        else if (vop2::BASE..vop2::BASE+vop2::SIZE).contains(&addr) { self.vop2.read((addr-vop2::BASE)&!3) }
        else if (grf::HDPTXPHY0..grf::HDPTXPHY0+grf::HDPTXPHY_SIZE).contains(&addr) { self.hdptx[((addr-grf::HDPTXPHY0)/4) as usize] }
        else if let Some((k,off))=Self::gpio_at(addr) { self.gpio[k].read(off) }
        else if let Some((k,off))=Self::spi_at(addr) { self.spi[k].now_ns=self.now; self.spi[k].read(off) }
        else if (grf::IOC..grf::IOC+grf::IOC_SIZE).contains(&addr) { self.ioc.read((addr-grf::IOC)&!3) }
        else if (UART2..UART2+0x100).contains(&addr) { self.uart.read((addr-UART2)&!3) }
        else if (GICD..GICD+0x10000).contains(&addr) {self.gic.dist_read((addr-GICD)&!3)}
        else if (GICR..GICR+GICR_SIZE).contains(&addr) {self.gic.redist_read((addr-GICR)&!3)}
        else { if !self.unknown.contains(&addr) {self.unknown.push(addr);} return Err(Fault::Unmapped); };
        Ok(((word >> ((addr&3)*8)) as u64) & ((1u64 << (size*8))-1))
    }
    fn write(&mut self, addr: u64, size: usize, value: u64) -> Result<(), Fault> {
        if addr.checked_add(size as u64).is_some_and(|end| end <= self.ram.len() as u64) {
            self.ram[addr as usize..addr as usize+size].copy_from_slice(&value.to_le_bytes()[..size]); return Ok(());
        }
        if size == 8 { self.write(addr,4,value as u32 as u64)?; return self.write(addr+4,4,value>>32); }
        if self.chip == Chip::Rk3566 { return self.rk3566_write(addr,size,value); }
        self.dirty = true;
        // Linux uses byte accesses for GIC priority registers. Preserve neighbouring priorities.
        let v = if size < 4 {
            let shift=(addr&3)*8; let mask=((1u32<<(size*8))-1)<<shift;
            let off = if (GICD..GICD+0x10000).contains(&addr) { addr-GICD } else { (addr.wrapping_sub(GICR) % gic::FRAME).wrapping_sub(0x10000) };
            let is_write_one = (0x100..0x400).contains(&off);
            let old=if (GMAC..GMAC+0x10000).contains(&addr) {if (addr-GMAC)&!3==0x1160 {0}else{self.gmac.read((addr-GMAC)&!3)}}
                // config space: Linux's generic ECAM host writes bytes and halfwords (the status
                // half of word 1 is write-one-to-clear and never stored, so merging is safe)
                else if (pcie::ECAM..pcie::ECAM+pcie::ECAM_SIZE).contains(&addr) {self.pcie.cfg_read((addr-pcie::ECAM)&!3)}
                else if is_write_one { 0 } else if (GICD..GICD+0x10000).contains(&addr) {self.gic.dist_read((addr-GICD)&!3)}
                else if (GICR..GICR+GICR_SIZE).contains(&addr) {self.gic.redist_read((addr-GICR)&!3)} else {0};
            (old & !mask) | ((value as u32)<<shift)
        } else {value as u32};
        if (0xfb000000..0xfb200000).contains(&addr) {self.gpu.write_memory((addr-0xfb000000)&!3,v,&mut self.ram);}
        else if (GMAC..GMAC+0x10000).contains(&addr) {self.gmac.write((addr-GMAC)&!3,v);}
        else if (XHCI..XHCI+0x10000).contains(&addr) {self.xhci.write((addr-XHCI)&!3,v,&mut self.ram,&mut self.usb);}
        else if (pcie::ECAM..pcie::ECAM+pcie::ECAM_SIZE).contains(&addr) {self.pcie.cfg_write((addr-pcie::ECAM)&!3,v);}
        else if (pcie::MEM..pcie::MEM+pcie::MEM_SIZE).contains(&addr) {self.pcie.mem_write(addr&!3,v,&mut self.ram);}
        else if (MMC..MMC+0x4000).contains(&addr) {self.mmc.write((addr-MMC)&!3,v);}
        else if audio::Audio::contains(addr) {self.audio.write(addr&!3,v,&mut self.ram);}
        else if (I2C7..I2C7+i2c::SIZE).contains(&addr) {self.i2c7.now_ns=self.now;self.i2c7.write(addr-I2C7,v);}
        else if let Some((k,off))=Self::grf_at(addr) {self.grf[k].write(off,v);}
        else if (hdmi_qp::BASE..hdmi_qp::BASE+hdmi_qp::SIZE).contains(&addr) {self.hdmi.write((addr-hdmi_qp::BASE)&!3,v);}
        else if (vop2::BASE..vop2::BASE+vop2::SIZE).contains(&addr) {self.vop2.write((addr-vop2::BASE)&!3,v,self.now);}
        else if (grf::HDPTXPHY0..grf::HDPTXPHY0+grf::HDPTXPHY_SIZE).contains(&addr) {self.hdptx[((addr-grf::HDPTXPHY0)/4) as usize]=v;}
        else if let Some((k,off))=Self::gpio_at(addr) {self.gpio[k].write(off,v);self.sync_chip_selects();}
        else if let Some((k,off))=Self::spi_at(addr) {self.spi[k].now_ns=self.now;self.spi[k].write(off,v);self.sync_chip_selects();}
        else if (grf::IOC..grf::IOC+grf::IOC_SIZE).contains(&addr) {self.ioc.write((addr-grf::IOC)&!3,v);}
        else if (UART2..UART2+0x100).contains(&addr) {self.uart.write((addr-UART2)&!3,v);}
        else if (GICD..GICD+0x10000).contains(&addr) {self.gic.dist_write((addr-GICD)&!3,v);}
        else if (GICR..GICR+GICR_SIZE).contains(&addr) {self.gic.redist_write((addr-GICR)&!3,v);}
        else { if !self.unknown.contains(&addr) {self.unknown.push(addr);} return Err(Fault::Unmapped); }
        Ok(())
    }
}
impl Soc {
    /// The GRF holding `addr`: (index in `grf`, offset).
    fn grf_at(addr: u64) -> Option<(usize,u64)> {
        grf::BLOCKS.iter().position(|&(b,s)|(b..b+s).contains(&addr)).map(|k|(k,(addr-grf::BLOCKS[k].0)&!3))
    }
    /// The GPIO bank holding `addr`: (bank, offset).
    fn gpio_at(addr: u64) -> Option<(usize,u64)> {
        gpio::BANKS.iter().position(|&(b,_)|(b..b+gpio::SIZE).contains(&addr)).map(|k|(k,(addr-gpio::BANKS[k].0)&!3))
    }
    /// The SPI controller holding `addr`: (index in `spi`, offset).
    fn spi_at(addr: u64) -> Option<(usize,u64)> {
        spi::CONTROLLERS.iter().position(|&(b,_)|(b..b+spi::SIZE).contains(&addr)).map(|k|(k,(addr-spi::CONTROLLERS[k].0)&!3))
    }
    /// Tell each SPI controller which of its chip selects are active: a GPIO chip select is
    /// active while its pin is low, the controller's own while its SER bit is set.
    pub fn sync_chip_selects(&mut self) {
        for k in 0..self.spi.len() {
            let mut active=0u8;
            for n in 0..spi::CHIP_SELECTS {
                let on=match self.spi_cs_gpio[k][n] {
                    Some((bank,pin))=>self.gpio[bank].levels()&(1<<pin)==0,
                    None=>self.spi[k].ser()&(1<<n)!=0,
                };
                if on {active|=1<<n;}
            }
            self.spi[k].set_selected(active);
        }
    }
    /// Drive a GPIO pin from outside (`None`: let it float); a chip select it is follows.
    pub fn set_gpio_input(&mut self, bank: usize, pin: u32, level: Option<bool>) {
        self.gpio[bank].set_input(pin,level);
        self.sync_chip_selects();
        self.dirty=true;
    }
    /// A GRF register, with the status bits that come from other devices.
    fn grf_read(&self, k: usize, off: u64) -> u32 {
        let v=self.grf[k].read(off);
        match (grf::BLOCKS[k].0,off) {
            // the monitor is always plugged in
            (grf::SYS_GRF,grf::SYS_GRF_SOC_STATUS1)=>v|grf::HDMI0_LEVEL,
            // the PHY's PLL locks and its lanes come up as soon as the PLL is enabled
            (grf::HDPTXPHY0_GRF,grf::HDPTX_STATUS)=>if self.grf[k].read(grf::HDPTX_CON0)&grf::HDPTX_PLL_EN!=0 {grf::HDPTX_READY} else {0},
            _=>v,
        }
    }
    /// Device work up to time `now` (ns): Ethernet frames and the network's timers, USB polls.
    pub fn service(&mut self, now: u64) {
        if self.chip == Chip::Rk3566 { return self.rk3566_service(now); }
        self.gmac.service(&mut self.ram);
        if let Some(net) = &mut self.net {
            let now_us = now / 1000;
            for frame in std::mem::take(&mut self.gmac.tx_out) {
                let replies=net.handle(&frame, now_us);
                if self.gmac.receiving() {sbc_net::net::enqueue_bounded(&mut self.gmac.rx_queue,replies); }
            }
            if now >= self.next_net_poll {
                let replies=net.poll(now_us);
                if self.gmac.receiving() {sbc_net::net::enqueue_bounded(&mut self.gmac.rx_queue,replies); }
                self.next_net_poll = now.saturating_add(1_000_000);
            }
            self.gmac.service(&mut self.ram);
        } else if let Some(wire) = &mut self.wire {
            // sent now: the doorbell's write made the machine look at its devices at once
            wire.extend(std::mem::take(&mut self.gmac.tx_out).into_iter().map(|f| (now, f)));
        } else { self.gmac.tx_out.clear(); }
        self.xhci.tick(now,&mut self.ram,&mut self.usb);
        self.audio.service(now,&mut self.ram);
        self.now=self.now.max(now);
        self.vop2.tick(now,self.scmi.rate(scmi::clk::DCLK_VP0));
    }
    /// What the HDMI monitor (an `ext` board: its own screen) shows: the firmware's framebuffer until Linux drives VOP2, then
    /// VOP2's output (black while it is off).
    pub fn render(&self, out: &mut Vec<u8>) -> Option<(u32,u32)> {
        if let Some(e)=&self.ext { return e.render(out); }
        if self.vop2.taken_over() { return self.vop2.render(&self.ram,out); }
        self.display.render(&self.ram,out)
    }
    pub fn shown_size(&self) -> Option<(u32,u32)> {
        if let Some(e)=&self.ext { return e.screen_size(); }
        if self.vop2.taken_over() { return self.vop2.size(); }
        self.display.shown_size()
    }
    /// The SCMI call (SMC 0x82000010) of a core.
    pub fn scmi_call(&mut self) { let Soc{scmi,ram,..}=self; scmi.handle(ram); self.dirty=true; }
    /// The devices' interrupt lines into the GIC.
    pub fn device_lines(&mut self) {
        if self.chip == Chip::Rk3566 { return self.rk3566_lines(); }
        self.gic.set_line(XHCI_IRQ,self.xhci.irq());
        self.gic.set_line(pcie::IRQ,self.pcie.irq());
        self.gic.set_line(32+234,self.gmac.irq());
        self.gic.set_line(UART_IRQ,self.uart.irq());
        self.gic.set_line(32+203,self.mmc.irq());
        for (irq,level) in self.audio.lines() { self.gic.set_line(irq,level); }
        self.gic.set_line(I2C7_IRQ,self.i2c7.irq());
        self.gic.set_line(hdmi_qp::IRQ_MAIN,self.hdmi.irq());
        self.gic.set_line(vop2::IRQ,self.vop2.irq());
        // SPI devices' interrupt outputs into the GPIOs they drive (low while active)
        for k in 0..self.spi.len() {
            for n in 0..spi::CHIP_SELECTS {
                let (Some((bank,pin)),Some(d))=(self.spi_irq_gpio[k][n],self.spi[k].devices[n].as_ref()) else {continue};
                let low=d.irq();
                if (self.gpio[bank].levels()>>pin)&1==low as u32 { self.gpio[bank].set_input(pin,Some(!low)); }
            }
        }
        for (k,&(_,irq)) in gpio::BANKS.iter().enumerate() { self.gic.set_line(irq,self.gpio[k].irq()); }
        for (k,&(_,irq)) in spi::CONTROLLERS.iter().enumerate() { self.gic.set_line(irq,self.spi[k].irq()); }
        for (i,spi) in [92,93,94].into_iter().enumerate() { self.gic.set_line(32+spi,self.gpu.irq(i)); }
    }
}
macro_rules! bus_access {
    ($read:ident,$write:ident,$ty:ty,$size:expr) => {
        fn $read(&mut self,a:u64)->Result<$ty,Fault> {self.read(a,$size).map(|v|v as $ty)}
        fn $write(&mut self,a:u64,v:$ty)->Result<(),Fault> {self.write(a,$size,v as u64)}
    }
}
impl Bus for Soc {
    bus_access!(read8,write8,u8,1);
    bus_access!(read16,write16,u16,2);
    bus_access!(read32,write32,u32,4);
    bus_access!(read64,write64,u64,8);
    // The cores offer every system register here first; only the GIC's own (ICC_*) make the
    // machine look at its interrupt lines again. DAIF, the counter and the rest are the core's.
    fn read_sysreg(&mut self,k:u32)->Option<u64> {let v=self.gic.sys_read(k); if v.is_some() {self.dirty=true;} v}
    fn write_sysreg(&mut self,k:u32,v:u64)->bool {let h=self.gic.sys_write(k,v); if h {self.dirty=true;} h}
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

/// The RK3588S has four Cortex-A55 (cores 0..3) and four Cortex-A76 (cores 4..7).
pub const MAX_CPUS: usize = 8;
pub fn core_profile(k: usize) -> CpuProfile { if k < 4 { CpuProfile::CORTEX_A55 } else { CpuProfile::CORTEX_A76 } }
/// MPIDR_EL1 of core `k` without the RES1 bit: MT set, Aff1 = core, as on the RK3588.
pub fn core_mpidr(k: usize) -> u64 { 0x0100_0000 | gic::affinity(k) }

/// The board the RK3588S is on. It decides which devices the generated device tree describes
/// (the SoC model is the same) and the board a snapshot belongs to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BoardModel {
    /// Orange Pi 5: microSD, HDMI, USB 3.0, M.2 NVMe, ES8388 audio
    #[default]
    OrangePi5,
    /// Radxa CM5 (RK3588S2) as a compute module: its own Ethernet (GMAC1) and the debug UART;
    /// the carrier decides the rest
    RadxaCm5,
    /// the CM5 on the Asimov 1's motion control board (`asimov_mcb`)
    AsimovMcb,
    /// Radxa Zero 3W (RK3566, `rk3566`): the Microduck's computer, its servo bus on UART2
    RadxaZero3,
    /// Pollen Robotics' Microduck as it ships: Seeed's RK3566 main board ("beta") with the V1.0
    /// face board, booting Pollen's own `microduck_yocto` image (`microduck-face-board-v1`)
    Microduck,
}
impl BoardModel {
    /// The board's `--board` id.
    pub fn id(self) -> &'static str { match self { Self::OrangePi5 => "orangepi5", Self::RadxaCm5 => "radxa-cm5", Self::AsimovMcb => "asimov-mcb", Self::RadxaZero3 => "radxa-zero3", Self::Microduck => "microduck" } }
    /// Core `k`'s profile: the RK3566's four A55s, or the RK3588S's A55s and A76s.
    pub fn core_profile(self, k: usize) -> CpuProfile { if self.chip() == Chip::Rk3566 { CpuProfile::CORTEX_A55_RK3566 } else { core_profile(k) } }
    /// The chip the board carries.
    pub fn chip(self) -> Chip { if matches!(self, Self::RadxaZero3 | Self::Microduck) { Chip::Rk3566 } else { Chip::Rk3588s } }
}

pub struct Machine {
    /// the board the SoC is on (set before booting: the device tree depends on it)
    pub board: BoardModel,
    pub cpus: Vec<Cpu>,
    pub state: Vec<CoreState>,
    pub gpu_probe: bool,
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
    /// Virtual time (ns) that `run` does not go past: a lock-step co-simulation's next
    /// exchange (`u64::MAX`: none). It returns `Stop::Budget` there.
    pub horizon: u64,
    /// run the cores on their own host threads (`--threads multi`: faster, not repeatable)
    pub multi: bool,
    #[cfg(not(target_arch = "wasm32"))]
    mt: Option<mt::Mt>,
    pub irqs: u64,
    pub exceptions: u64,
    /// a debugger's breakpoints (set through `debug_breakpoint`)
    pub breakpoints: emu_core::debug::Breakpoints,
}
impl Machine {
    pub fn new(ram_bytes: usize) -> Result<Self,String> { Self::with_cpus(ram_bytes, 1) }
    /// An Orange Pi 5 (set `board` for another) with the first `ncpu` cores of the RK3588S;
    /// only core 0 starts.
    pub fn with_cpus(ram_bytes: usize, ncpu: usize) -> Result<Self,String> {
        if !(128<<20..=2usize<<30).contains(&ram_bytes) {return Err("the RK3588S machine supports 128..2048 MiB RAM".into());}
        if !(1..=MAX_CPUS).contains(&ncpu) {return Err(format!("the RK3588S has 1..{MAX_CPUS} cores"));}
        let soc=Soc {ram:vec![0;ram_bytes], uart:Default::default(), chip:Chip::Rk3588s, uart_bus:Default::default(), bus:None, bus_uart3:false, rk_regs:Default::default(), ext:None, usb_otg:None, duck_audio:None, duck_board:None, camera_feed:None, world_feeds:None, rtc_unix:None, duck_spi:None, duck_face:None, duck_camera:None, uart_remote:Default::default(), uart_bt:Default::default(), bt:None, sdmmc1:None, remote:None, mmc:Default::default(), gpu:Default::default(), gmac:Default::default(), net:None, wire:None, gic:gic::Gic::with_cpus(ncpu),display:Default::default(),xhci:{let mut x=xhci::Xhci::new();x.attach(&[emu_core::usb::DevId::Keyboard,emu_core::usb::DevId::Tablet]);x},usb:Default::default(),pcie:Default::default(),audio:Default::default(),i2c7:Default::default(),grf:grf::BLOCKS.map(|(_,s)|grf::Grf::new(s)),ioc:grf::Grf::new(grf::IOC_SIZE),gpio:Default::default(),spi:Default::default(),spi_cs_gpio:Default::default(),spi_irq_gpio:Default::default(),vop2:Default::default(),scmi:Default::default(),now:0,hdptx:vec![0;(grf::HDPTXPHY_SIZE/4) as usize],hdmi:hdmi_qp::HdmiQp::new(display::edid(&display::Mode::MODES[0])),next_net_poll:0,dirty:true,unknown:Vec::new()};
        let mut m=Self{board:BoardModel::OrangePi5,cpus:Vec::new(),state:vec![CoreState::Off;ncpu],soc,gpu_probe:false,dtb:Vec::new(),now:0,cur:0,next_check:0,round_end:u64::MAX,horizon:u64::MAX,multi:false,#[cfg(not(target_arch = "wasm32"))] mt:None,irqs:0,exceptions:0,breakpoints:Default::default()};
        for k in 0..ncpu { let c=m.fresh_cpu(k); m.cpus.push(c); }
        m.state[0]=CoreState::Run;
        Ok(m)
    }
    fn fresh_cpu(&mut self, k: usize) -> Cpu {
        let mut cpu=Cpu::new();
        cpu.profile=self.board.core_profile(k);
        cpu.sys.cntfrq=CNTFRQ;
        cpu.sys.mpidr=core_mpidr(k);
        cpu.ram=self.soc.ram.as_mut_ptr(); cpu.ram_len=self.soc.ram.len() as u64;
        cpu.firmware_calls_to_host=true;
        // one compiled-pages map for all cores (IC IVAU broadcasts only where code was compiled)
        cpu.code_pages=Some(match self.cpus.first().and_then(|c|c.code_pages.clone()) { Some(m)=>m, None=>Cpu::code_page_map(cpu.ram_len) });
        cpu
    }
    /// Put the SoC on `board` (before booting: the device tree and the address map follow it).
    pub fn set_board(&mut self, board: BoardModel) -> Result<(), String> {
        if board.chip() == Chip::Rk3566 && self.cpus.len() > rk3566::MAX_CPUS {
            return Err(format!("the RK3566 has 1..{} cores", rk3566::MAX_CPUS));
        }
        self.board = board;
        self.soc.chip = board.chip();
        self.soc.bus_uart3 = board == BoardModel::Microduck;
        if board == BoardModel::Microduck && self.soc.usb_otg.is_none() {
            let pc = peripherals::usb_pc::Pc::for_board(rk3566::USB_BOARD_IP, false);
            self.soc.usb_otg = Some(Box::new(peripherals::dwc3::Dwc3::new(pc)));
        }
        if board == BoardModel::Microduck && self.soc.sdmmc1.is_none() {
            use rockchip_rk3288::dwmmc::{CardKind, DwMmc};
            let mut host = DwMmc::new(rk3566::SDMMC1, rk3566::SDMMC1_IRQ, CardKind::Sdio);
            let chip = peripherals::wq9201s::Wq9201s::new(rk3566::WIFI_ADDRESS);
            host.insert_sdio(peripherals::sdio::SdioCard::new(Box::new(chip)));
            self.soc.sdmmc1 = Some(Box::new(host));
        }
        if board == BoardModel::Microduck && self.soc.bt.is_none() {
            self.soc.bt = Some(Box::new(peripherals::hci::HciController::new(rk3566::BT_ADDRESS, "Microduck")));
        }
        if board == BoardModel::Microduck && self.soc.duck_audio.is_none() {
            #[cfg(not(target_arch = "wasm32"))]
            let host = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            #[cfg(target_arch = "wasm32")]
            let host = || 0;
            let mut audio = duck_audio::DuckAudio::new(self.soc.rtc_unix.unwrap_or_else(host));
            if let Some(f) = self.soc.world_feeds.as_ref() {
                audio.set_mic(f.mic.clone());
            }
            self.soc.duck_audio = Some(Box::new(audio));
        }
        if board == BoardModel::Microduck && self.soc.duck_board.is_none() {
            self.soc.duck_board = Some(Box::new(duck_board::DuckBoard::new(None)));
        }
        if board == BoardModel::Microduck && self.soc.duck_camera.is_none() {
            self.soc.duck_camera = Some(Box::new(duck_camera::DuckCamera::new(self.soc.camera_feed.clone())));
            let feeds = self.soc.world_feeds.clone();
            self.soc.duck_spi = Some(Box::new(duck_spi::DuckSpi::new(feeds.as_ref().map(|f| f.depth.clone()), feeds.map(|f| f.nfc))));
            self.soc.duck_face = Some(Box::new(duck_face::DuckFace::new()));
        }
        for c in &mut self.cpus { c.profile = self.board.core_profile(0); }
        Ok(())
    }
    /// The Microduck: its factory identity (the OTP's chip id, the ID EEPROM's label and setup
    /// code), before it boots.
    pub fn set_identity(&mut self, id: duck_board::Identity) {
        self.soc.duck_board = Some(Box::new(duck_board::DuckBoard::new(Some(id))));
    }
    /// The Microduck: the light that reaches its camera sensor (`camera_feed`).
    pub fn set_camera_feed(&mut self, feed: camera_feed::Feed) {
        if let Some(c) = self.soc.duck_camera.as_mut() { c.isp.set_feed(feed.clone()); }
        self.soc.camera_feed = Some(feed);
    }
    /// The Microduck: everything duck-sim's feed carries (the picture, the time-of-flight depth
    /// frames, the NFC tag held up), before `set_board`.
    pub fn set_world_feeds(&mut self, feeds: camera_feed::Feeds) {
        self.set_camera_feed(feeds.picture.clone());
        if let Some(a) = self.soc.duck_audio.as_mut() {
            a.set_mic(feeds.mic.clone());
        }
        if self.soc.duck_spi.is_some() {
            self.soc.duck_spi = Some(Box::new(duck_spi::DuckSpi::new(Some(feeds.depth.clone()), Some(feeds.nfc.clone()))));
        }
        self.soc.world_feeds = Some(feeds);
    }
    /// The Microduck: plug the USB-C cable from the PC in (`usb_pc::Pc`, which leases an address
    /// from the board's DHCP server on its NCM link and carries `tcp`/`udp` forwards, host
    /// address to board port, onto 192.168.42.1).
    /// The sockets are bound by the caller, once for the run (each machine a guest reboot builds
    /// gets clones).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn attach_usb_pc(&mut self, tcp: Vec<(std::net::TcpListener, u16)>, udp: Vec<(std::net::UdpSocket, u16)>, log: bool) -> Result<(), String> {
        let otg = self.soc.usb_otg.as_mut().ok_or("this board has no USB device-mode port")?;
        otg.pc.log = log;
        otg.pc.net.log = log;
        for (listener, port) in tcp { otg.pc.net.nat.add_forward_listener(listener, port).map_err(|e| format!("forward to port {port}: {e}"))?; }
        for (sock, port) in udp { otg.pc.net.nat.add_udp_forward_socket(sock, port).map_err(|e| format!("forward to port {port}: {e}"))?; }
        otg.set_attached(true);
        Ok(())
    }
    /// The Microduck: plug the USB-C cable from a PC with no host sockets in (the browser's): it
    /// leases an address all the same, and `usb_send_udp` is its way onto the board.
    pub fn plug_usb_pc(&mut self) -> Result<(), String> {
        self.soc.usb_otg.as_mut().ok_or("this board has no USB device-mode port")?.set_attached(true);
        Ok(())
    }
    /// The Microduck: a datagram from the USB-C PC's port `sport` to the board's `dport` on
    /// 192.168.42.1, sent once the PC has its lease (`sbc_net::client::Client::send_udp`: past
    /// its `OUTBOX` waiting, the oldest goes). False when it wasn't queued: no cable or no link,
    /// or over 1472 bytes.
    pub fn usb_send_udp(&mut self, sport: u16, dport: u16, payload: &[u8]) -> bool {
        let Some(otg) = self.soc.usb_otg.as_mut() else { return false };
        self.soc.dirty = true;
        otg.pc.net.send_udp(sport, dport, payload)
    }
    /// The Microduck: the oldest datagram the board sent back to the USB-C PC, to a port
    /// `usb_send_udp` sent from: (the PC's port, the board's port, payload).
    pub fn usb_recv_udp(&mut self) -> Option<(u16, u16, Vec<u8>)> {
        self.soc.usb_otg.as_mut()?.pc.net.recv_udp()
    }
    /// The Microduck: the access point's network, 192.168.4.0/24 (the duck gets .15).
    pub const fn wifi_gateway() -> [u8; 4] { WIFI_GATEWAY }
    /// The Microduck: an access point in the WQ9201S's range (`spec`: `ssid=NAME[,psk=PASS][,chan=N]`),
    /// with a network behind it (DHCP, DNS); `tcp` forwards carry host listeners to the duck's
    /// ports, and with `outbound` the duck reaches the host's network through a NAT.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn attach_wifi(&mut self, spec: &str, tcp: Vec<(std::net::TcpListener, u16)>, outbound: bool, log: bool) -> Result<(), String> {
        let cfg = sbc_net::wifi::ApConfig::parse(spec)?;
        let chip = self.soc.wifi_chip().ok_or("this board has no Wi-Fi chip")?;
        let mut net = sbc_net::net::VirtualNet::new(log);
        // a subnet of its own, apart from the USB-C link's 192.168.42.x
        net.gw_ip = WIFI_GATEWAY;
        net.dns_ip = [WIFI_GATEWAY[0], WIFI_GATEWAY[1], WIFI_GATEWAY[2], 3];
        net.sta_ip = [WIFI_GATEWAY[0], WIFI_GATEWAY[1], WIFI_GATEWAY[2], 15];
        // always a NAT: the forwards in, and the automatic UDP forwards a WebRTC peer on the host
        // needs (the camera's stream through `duckctl open`); out only with `outbound`
        {
            let mut nat = sbc_net::nat::Nat::new(log);
            nat.outbound = outbound;
            nat.auto_udp_forwards = true;
            for (l, p) in tcp { nat.add_forward_listener(l, p).map_err(|e| format!("Wi-Fi forward to port {p}: {e}"))?; }
            net.nat = Some(nat);
        }
        chip.attach_ap(cfg, net);
        Ok(())
    }
    /// The Microduck: an access point in range (`spec` as for `attach_wifi`) with its network
    /// (DHCP, DNS, SNTP from the host's clock) and nothing behind it: no forwards, no NAT. The
    /// browser's Wi-Fi, which has no host sockets.
    pub fn attach_wifi_isolated(&mut self, spec: &str) -> Result<(), String> {
        let cfg = sbc_net::wifi::ApConfig::parse(spec)?;
        let chip = self.soc.wifi_chip().ok_or("this board has no Wi-Fi chip")?;
        let mut net = sbc_net::net::VirtualNet::new(false);
        net.gw_ip = WIFI_GATEWAY;
        net.dns_ip = [WIFI_GATEWAY[0], WIFI_GATEWAY[1], WIFI_GATEWAY[2], 3];
        net.sta_ip = [WIFI_GATEWAY[0], WIFI_GATEWAY[1], WIFI_GATEWAY[2], 15];
        chip.attach_ap(cfg, net);
        Ok(())
    }
    /// RK3566: wire UART2 to `port` (the Microduck's Dynamixel bus); the console moves to UART3.
    /// The machine as an RK3566 board made elsewhere (`rk3566::Extension`), after
    /// `set_board(BoardModel::RadxaZero3)`.
    pub fn attach_extension(&mut self, ext: Box<dyn rk3566::Extension>) { self.soc.ext = Some(ext); }
    pub fn attach_uart2(&mut self, port: Box<dyn rk3566::Port>) {
        self.soc.bus = Some(port);
    }
    /// RK3566: UART4 (`ttyS4`) to `port`, and its node in the generated DT.
    pub fn attach_uart4(&mut self, port: Box<dyn rk3566::Port>) {
        self.soc.remote = Some(port);
    }
    /// The servo bus is a lock-step kernel's line (`rk3566::LockstepPort`).
    pub fn bus_is_lockstep(&self) -> bool {
        self.soc.bus.as_ref().is_some_and(|b| b.is_lockstep())
    }
    /// Bytes from the lock-step kernel on the servo bus (`LockstepPort::give`); None when the bus
    /// is not the kernel's.
    pub fn bus_give(&mut self, t: u64, t_end: Option<u64>, bytes: &[u8]) -> Option<bool> {
        Some(self.soc.bus.as_mut()?.lockstep()?.give(t, t_end, bytes))
    }
    /// What Linux sent on the lock-step servo bus since the last call, each burst at the virtual
    /// time the port took it: the UART is pumped first, so bytes written since the last service
    /// go out now rather than a slice later.
    pub fn take_bus_sent(&mut self) -> Vec<(u64, Vec<u8>)> {
        let now = self.now();
        let soc = &mut self.soc;
        let Some(bus) = soc.bus.as_mut() else { return Vec::new() };
        if bus.lockstep().is_none() {
            return Vec::new();
        }
        bus.pump(&mut soc.uart_bus, now);
        bus.lockstep().map(rk3566::LockstepPort::take).unwrap_or_default()
    }
    /// Core 0, the boot core.
    pub fn cpu(&self) -> &Cpu { &self.cpus[0] }
    pub fn cpu_mut(&mut self) -> &mut Cpu { &mut self.cpus[0] }
    /// Instructions retired by all cores.
    pub fn instret(&self) -> u64 { self.cpus.iter().map(|c| c.instret).sum() }
    /// Turn the block JIT on (one code cache shared by all cores).
    pub fn enable_jit(&mut self) -> bool { self.cpus[self.cur].enable_jit() }
    pub fn connect_network(&mut self, nat: bool, log: bool) {
        let mut net = sbc_net::net::VirtualNet::new(log);
        #[cfg(not(target_arch = "wasm32"))]
        if nat { net.nat = Some(sbc_net::nat::Nat::new(log)); }
        let _ = nat;
        self.soc.gmac.phy.set_link(true);
        self.soc.net = Some(net);
    }
    /// Wire the Ethernet port to something outside the machine (a lock-step kernel's link): the
    /// link is up, the frames the guest sends wait in `soc.wire` (`take_wire_sent`), frames come
    /// in through `wire_receive`. Nothing answers on its own: no DHCP, no gateway.
    pub fn connect_wire(&mut self) {
        self.soc.gmac.phy.set_link(true);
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
        if self.soc.wire.is_none() || !self.soc.gmac.receiving() { return false; }
        let n = self.soc.gmac.rx_queue.len();
        sbc_net::net::enqueue_bounded(&mut self.soc.gmac.rx_queue, [frame.to_vec()]);
        self.soc.dirty = true;
        self.soc.gmac.rx_queue.len() > n
    }
    pub fn now(&self)->u64 {self.now.max(self.cpus[self.cur].now_ns())}
    /// Hand the HDMI output over as the firmware's framebuffer at the top of RAM.
    pub fn enable_hdmi(&mut self, mode: display::Mode) {
        let addr=display::framebuffer_addr(self.soc.ram.len() as u64);
        self.soc.ram[addr as usize..].fill(0);
        self.soc.display=display::Display::new(addr,mode);
        // the monitor's EDID prefers the same mode
        self.soc.hdmi=hdmi_qp::HdmiQp::new(display::edid(&mode));
    }
    /// Plug a USB stick backed by `disk` in next to the keyboard and the tablet.
    pub fn attach_usb_drive(&mut self, disk: Box<dyn emu_core::disk::Disk + Send>) {
        self.soc.usb.storage=Some(emu_core::usb::Storage::new(disk));
        use emu_core::usb::DevId;
        self.soc.xhci.attach(&[DevId::Keyboard,DevId::Tablet,DevId::Storage]);
    }
    /// Fit an NVMe SSD backed by `disk` in the M.2 slot.
    pub fn attach_nvme(&mut self, disk: Box<dyn emu_core::disk::Disk + Send>) { self.soc.pcie.attach_nvme(nvme::Nvme::new(Some(disk))); }
    pub fn serial_input(&mut self,b:u8)->bool {self.soc.dirty=true;self.soc.uart.input(b)}

    fn ns_of_count(c: u64) -> u64 {
        // c * 10^9 / 24 MHz rounded up, without a 128-bit division: c = q * 3 + r, so it is
        // q * 125 + ceil(r * 125 / 3); past u64::MAX ns it saturates, as before
        const _: () = assert!(CNTFRQ == 24_000_000);
        (c / 3).checked_mul(125).and_then(|v| v.checked_add((c % 3 * 125).div_ceil(3))).unwrap_or(u64::MAX)
    }
    /// Move core `k`'s clock to `t` if it is behind (a sleeping core's time follows the machine).
    fn catch_up(&mut self, k: usize, t: u64) {
        let c=&mut self.cpus[k];
        if c.now_ns()<t { c.sys.time_base_ns=t; c.sys.time_base_instret=c.instret; }
    }
    /// Make core `k` the running one: it takes the shared JIT; the core that stops running
    /// loses its exclusive reservation.
    fn switch_to(&mut self, k: usize) {
        if k!=self.cur {
            let (a,b)=(self.cur,k);
            let (lo,hi)=self.cpus.split_at_mut(a.max(b));
            let (pa,pb)=if a<b {(&mut lo[a],&mut hi[0])} else {(&mut hi[0],&mut lo[b])};
            pa.hand_jit_to(pb);
            pa.clear_exclusive();
            self.cur=k;
        }
        self.soc.gic.cur=k;
        self.next_check=0;
        // its turn starts at the round's start, maybe before times the others have already read
        // from the counter: it must not read the counter behind them
        arm_a64::sysreg::set_counter_floor(&mut self.cpus,k);
    }
    fn timer_deadlines(cpu: &Cpu) -> impl Iterator<Item=u64> + '_ {
        let s=&cpu.sys;
        [(s.ptimer,0),(s.vtimer,s.cntvoff)].into_iter().filter(|(t,_)|t.ctl&3==1).map(|(t,off)|Self::ns_of_count(t.cval.wrapping_add(off)))
    }
    /// The earliest deadline after `t` that core `c` must notice: its own timers, those of
    /// sleeping cores and the network poll (cores waiting for their turn check their own).
    fn deadline_after(&self, t: u64, c: usize) -> Option<u64> {
        let mut d=[self.soc.net.as_ref().map(|_|self.soc.next_net_poll),self.soc.bus_poll(t),self.soc.xhci.next_event(&self.soc.usb),self.soc.audio.next_event(),self.soc.vop2.next_event()].into_iter().flatten().filter(|&x|x>t).min();
        for (k,cpu) in self.cpus.iter().enumerate() {
            if self.state[k]==CoreState::Off || (k!=c && self.state[k]==CoreState::Run) {continue;}
            for ns in Self::timer_deadlines(cpu) { if ns>t { d=Some(d.map_or(ns,|x|x.min(ns))); } }
        }
        d
    }
    /// The next timer deadline of any core that is on.
    fn next_deadline(&self) -> Option<u64> {
        let dev=[self.soc.xhci.next_event(&self.soc.usb),self.soc.audio.next_event(),self.soc.vop2.next_event(),self.soc.bus_poll(self.now)];
        self.cpus.iter().enumerate().filter(|(k,_)|self.state[*k]!=CoreState::Off).flat_map(|(_,c)|Self::timer_deadlines(c)).chain(dev.into_iter().flatten())
            // an expired timer whose interrupt is off wakes nobody: it must not stop time
            .filter(|&t|t>self.now).min()
    }
    /// The earliest virtual time (ns) the machine needs to run again: now while a core is
    /// runnable, else the next timer or device deadline (and network poll); None: nothing is
    /// scheduled. What a lock-step kernel is told as the node's `wake`.
    pub fn next_wake(&self) -> Option<u64> {
        if self.state.contains(&CoreState::Run) {return Some(self.now());}
        let poll=self.soc.net.as_ref().is_some_and(|n|n.nat.is_some()) || !self.soc.gmac.rx_queue.is_empty();
        let d=self.next_deadline();
        if poll {Some(d.map_or(self.soc.next_net_poll,|d|d.min(self.soc.next_net_poll)))} else {d}
    }
    fn devices(&mut self) { self.soc.service(self.now); self.soc.device_lines(); }
    fn update(&mut self) {
        let c=self.cur;
        let t=self.cpus[c].now_ns();
        if t>self.now {self.now=t;}
        let now=self.now;
        for k in 0..self.cpus.len() {
            if self.state[k]==CoreState::Off {continue;}
            if k!=c && self.state[k]!=CoreState::Run {self.catch_up(k,now);}
            let cpu=&mut self.cpus[k];
            cpu.refresh_counter();
            cpu.sys.timers_changed=false;
            let s=&cpu.sys;
            let (p,v)=(s.ptimer.firing(s.cnt),s.vtimer.firing(s.cnt.wrapping_sub(s.cntvoff)));
            self.soc.gic.set_ppi(k,30,p);
            self.soc.gic.set_ppi(k,27,v);
        }
        self.devices();
        for k in 0..self.cpus.len() {
            if self.state[k]==CoreState::Off {continue;}
            let irq=self.soc.gic.irq_out(k);
            self.cpus[k].set_irq(irq,false);
            if irq && matches!(self.state[k],CoreState::Wfi|CoreState::Wfe) {
                self.state[k]=CoreState::Run;
                self.round_end=self.round_end.min(t+quantum());
            }
        }
        self.soc.dirty=false;
        let horizon=t+1_000_000;
        let due=self.deadline_after(t,c).unwrap_or(horizon).min(horizon);
        self.next_check=self.cpus[c].instret+(due-t);
    }
    /// Time moves to `t` while every core sleeps (the host waited or skipped ahead).
    pub fn idle_until(&mut self,t:u64) {
        if t>self.now {self.now=t;}
        let now=self.now;
        for k in 0..self.cpus.len() { if self.state[k]!=CoreState::Off {self.catch_up(k,now);} }
        self.update();
    }
    /// Run until the cores have retired `budget` instructions between them. The cores take
    /// turns in rounds of 20 µs of virtual time (`SBC_QUANTUM` ns), all starting the round at
    /// the same time; a core that is alone runs without rounds until something wakes another.
    pub fn run(&mut self,budget:u64)->Stop {
        #[cfg(not(target_arch = "wasm32"))]
        if self.multi && !self.debugging() { return self.run_threaded(std::time::Duration::from_millis(10)); }
        if self.cpus[0].mt { for c in self.cpus.iter_mut() { c.mt=false; } }
        let end=self.instret().saturating_add(budget);
        let mut total=self.instret();
        let mut steps=budget;
        let mut storm=0u32;
        let stop='run: loop {
            if total>=end || steps==0 {break Stop::Budget;}
            self.update();
            if self.now>=self.horizon {break Stop::Budget;}
            // the Microduck's RK809 has cut the supplies (Rockchip's kernel powers off through it,
            // not through PSCI)
            if self.soc.pmic_off() {break Stop::PowerOff;}
            if self.state.contains(&CoreState::Run) { for s in self.state.iter_mut() { if *s==CoreState::Wfe {*s=CoreState::Run;} } }
            let runnable=(0..self.cpus.len()).filter(|&k|self.state[k]==CoreState::Run && self.breakpoints.may_run(k)).count();
            if runnable==0 {
                let poll=self.soc.net.as_ref().is_some_and(|n|n.nat.is_some()) || !self.soc.gmac.rx_queue.is_empty();
                let mut until=self.next_deadline().unwrap_or(self.now+10_000_000).min(self.horizon);
                if poll {until=until.min(self.soc.next_net_poll);}
                break Stop::Idle(until.max(self.now));
            }
            let round_start=self.now;
            self.round_end=if runnable==1 {u64::MAX} else {round_start+quantum()};
            self.round_end=self.round_end.min(self.horizon);
            let (last, n) = (self.breakpoints.last_turn(self.cur), self.cpus.len());
            let watching = !self.cpus[0].watch.is_empty();
            for i in 0..n {
                let k = self.breakpoints.turn(i, last, n, watching);
                if self.state[k]!=CoreState::Run || !self.breakpoints.may_run(k) {continue;}
                if let Some(stop)=self.slice(k,round_start,&mut total,end,&mut steps,&mut storm) {break 'run stop;}
                if total>=end || steps==0 {break;}
            }
        };
        let t=self.cpus[self.cur].now_ns();
        if t>self.now {self.now=t;}
        stop
    }
    /// Run core `k` from `round_start` until the round ends, it sleeps, or the budget is used.
    fn slice(&mut self, k: usize, round_start: u64, total: &mut u64, end: u64, steps: &mut u64, storm: &mut u32) -> Option<Stop> {
        self.switch_to(k);
        self.catch_up(k,round_start);
        // what a debugger has set only changes between runs
        let (breaks,watches)=(!self.breakpoints.at.is_empty(),!self.cpus[k].watch.is_empty());
        loop {
            let t=self.cpus[k].now_ns();
            if t>=self.round_end || *total>=end || *steps==0 {return None;}
            if breaks && self.breakpoints.hit(k,self.cpus[k].pc) {return Some(Stop::Breakpoint(k));}
            *steps-=1;
            if self.soc.dirty || self.cpus[k].sys.timers_changed || self.cpus[k].instret>=self.next_check {self.update();}
            let cpu=&mut self.cpus[k];
            let i0=cpu.instret;
            cpu.chain_until=i0.saturating_add(self.round_end-t).min(self.next_check).min(i0+(end-*total));
            let r=cpu.step(&mut self.soc);
            // GPU work runs inside the doorbell write: the core waited for it.
            let gpu_ns=self.soc.gpu.take_cost();
            if gpu_ns>0 { self.cpus[k].sys.time_base_ns+=gpu_ns; }
            *total+=self.cpus[k].instret-i0;
            if watches { if let Some((a,kind))=self.cpus[k].watch_hit.take() { if r.is_ok() {return Some(Stop::Watchpoint(k,a,kind));} } }
            if let Some(op)=self.cpus[k].tlbi_bcast.take() {
                for (j,o) in self.cpus.iter_mut().enumerate() { if j!=k {o.tlb_invalidate(op);} }
            }
            if let Some(op)=self.cpus[k].ic_bcast.take() {
                for (j,o) in self.cpus.iter_mut().enumerate() { if j!=k {o.jit_invalidate(op);} }
            }
            match r {
                Ok(())=>*storm=0,
                Err(Trap::Exception(..))=>{
                    self.exceptions+=1; *storm+=1;
                    if *storm>=1_000_000 {let c=&self.cpus[k];let e=c.el as usize;return Some(Stop::ExceptionStorm{pc:c.pc,esr:c.esr[e],elr:c.elr[e],far:c.far[e],el:c.el});}
                }
                Err(Trap::Interrupt(..))=>{self.irqs+=1;self.soc.dirty=true;}
                Err(Trap::Wait)=>{
                    self.update();
                    if self.cpus[k].irq {continue;}
                    let others=(0..self.cpus.len()).any(|j|j!=k && self.state[j]==CoreState::Run);
                    if self.cpus[k].last_wfe && others {
                        // waiting for another core (a lock, a flag): give the rest of the round away
                        if self.round_end!=u64::MAX {let r=self.round_end;self.catch_up(k,r);}
                        return None;
                    }
                    self.state[k]=if self.cpus[k].last_wfe {CoreState::Wfe} else {CoreState::Wfi};
                    return None;
                }
                Err(Trap::HostCall(_))=>{
                    if let Some(s)=self.psci(k) {return Some(s);}
                    if self.state[k]!=CoreState::Run {return None;}
                }
                Err(Trap::Unimplemented(pc,word))=>return Some(Stop::Unimplemented(pc,word)),
                Err(Trap::Brk(n))=>return Some(Stop::Brk(n)),
                Err(Trap::Hlt(n))=>return Some(Stop::Hlt(n)),
            }
        }
    }
    /// Whether a debugger has breakpoints or watchpoints set (the cores then take turns,
    /// interpreted).
    pub fn debugging(&self) -> bool { !self.breakpoints.at.is_empty() || !self.cpus[0].watch.is_empty() || self.cpus.iter().any(|c|c.jit_off) }
    fn set_debugging(&mut self) {
        let on=!self.breakpoints.at.is_empty() || !self.cpus[0].watch.is_empty();
        for c in self.cpus.iter_mut() {c.jit_off=on;}
    }
    pub fn debug_breakpoint(&mut self, addr: u64, insert: bool) { self.breakpoints.set(addr,insert); self.set_debugging(); }
    /// Watch [addr, addr + len) for accesses of `kind` (1 write, 2 read, 3 either) on every core.
    pub fn debug_watch(&mut self, addr: u64, len: u64, kind: u8, insert: bool) {
        for c in self.cpus.iter_mut() { c.watch.retain(|&w|w!=(addr,len,kind)); if insert {c.watch.push((addr,len,kind));} }
        self.set_debugging();
    }
    /// Execute one instruction on core `k` (interpreter; a sleeping core is woken); a stop it
    /// causes, if any. `run` does it, giving the other cores no turn meanwhile.
    #[cold]
    pub fn debug_step(&mut self, k: usize) -> Option<Stop> {
        if self.state[k]==CoreState::Off {return None;}
        self.state[k]=CoreState::Run;
        let jit_off=std::mem::replace(&mut self.cpus[k].jit_off,true);
        let turn = self.breakpoints.last_turn(self.cur);
        self.breakpoints.begin_step(k,self.cpus[k].pc);
        let stop=self.run(1);
        self.breakpoints.end_step(k);
        self.breakpoints.keep_turn(turn);
        self.cpus[k].jit_off=jit_off;
        (!matches!(stop,Stop::Budget|Stop::Idle(_))).then_some(stop)
    }
    /// Guest RAM at virtual address `va` as core `k` sees it.
    pub fn debug_read(&mut self, k: usize, va: u64, len: usize) -> Option<Vec<u8>> {
        let mut out=Vec::with_capacity(len);
        while out.len()<len {
            let a=va.wrapping_add(out.len() as u64);
            let pa=self.cpus[k].debug_translate(&mut self.soc,a)? as usize;
            let n=(len-out.len()).min(0x1000-(a & 0xfff) as usize);
            out.extend_from_slice(self.soc.ram.get(pa..pa.checked_add(n)?)?);
        }
        Some(out)
    }
    /// Write guest RAM at virtual address `va`; compiled code is dropped.
    pub fn debug_write(&mut self, k: usize, va: u64, data: &[u8]) -> bool {
        let mut done=0;
        while done<data.len() {
            let a=va.wrapping_add(done as u64);
            let Some(pa)=self.cpus[k].debug_translate(&mut self.soc,a) else {return false};
            let n=(data.len()-done).min(0x1000-(a & 0xfff) as usize);
            let Some(dst)=(pa as usize).checked_add(n).and_then(|e|self.soc.ram.get_mut(pa as usize..e)) else {return false};
            dst.copy_from_slice(&data[done..done+n]);
            done+=n;
        }
        for c in self.cpus.iter_mut() { c.jit_invalidate(u64::MAX); } // the 32-bit core's code too
        true
    }
    /// The core with MPIDR affinity `mpidr` (Aff1 = core, Aff0 = 0).
    fn target(&self, mpidr: u64) -> Option<usize> {
        let a=mpidr & 0xff_00ff_ffff;
        (0..self.cpus.len()).find(|&k|gic::affinity(k)==a)
    }
    /// PSCI 1.1, as Trusted Firmware-A provides it on the RK3588, called by core `k`.
    fn psci(&mut self, k: usize) -> Option<Stop> {
        const NOT_SUPPORTED: u64 = -1i64 as u64;
        const INVALID_PARAMETERS: u64 = -2i64 as u64;
        const ALREADY_ON: u64 = -4i64 as u64;
        let x=self.cpus[k].x;
        let supported=|f:u32|matches!(f,0x8000_0000|0x8400_0000|0x8400_0002|0x8400_0003|0xc400_0003|0x8400_0004|0xc400_0004|0x8400_0006|0x8400_0008|0x8400_0009|0x8400_000a);
        let ret=match x[0] as u32 {
            0x8400_0000=>0x10001,
            0x8400_0002=>{ self.state[k]=CoreState::Off; self.cpus[k].set_irq(false,false); return None; }
            0x8400_0003|0xc400_0003=>match self.target(x[1]) {
                None=>INVALID_PARAMETERS,
                Some(t) if self.state[t]!=CoreState::Off=>ALREADY_ON,
                Some(t)=>{self.cpu_on(k,t,x[2],x[3]);0}
            },
            0x8400_0004|0xc400_0004=>match self.target(x[1]) { None=>INVALID_PARAMETERS, Some(t)=>(self.state[t]==CoreState::Off) as u64 },
            0x8400_0006=>2,
            0x8400_0008=>return Some(Stop::PowerOff),
            0x8400_0009=>return Some(Stop::Reset),
            0x8400_000a=>if supported(x[1] as u32){0}else{NOT_SUPPORTED},
            // SMCCC_VERSION 1.1, other SMCCC services unsupported.
            0x8000_0000=>0x10001,
            scmi::SMC_ID=>{ self.soc.scmi_call(); 0 },
            _=>NOT_SUPPORTED,
        };
        self.cpus[k].x[0]=ret; None
    }
    /// Start core `t` at `entry` (MMU off, interrupts masked, x0 = `context`) in the caller's
    /// EL. RAM, the retired count and the JIT are kept.
    fn cpu_on(&mut self, caller: usize, t: usize, entry: u64, context: u64) {
        let (el,now)=(self.cpus[caller].el,self.cpus[caller].now_ns());
        Self::reset_core(&mut self.cpus[t],t,el,entry,context,now);
        self.state[t]=CoreState::Run;
        self.round_end=self.round_end.min(now+quantum());
        self.soc.dirty=true;
    }
    /// Core `k` out of reset at `entry` (PSCI CPU_ON: MMU off, interrupts masked, x0 =
    /// `context`, in the caller's EL `el`): RAM, the retired count, the JIT and the shared
    /// compiled-pages map are kept.
    pub(crate) fn reset_core(c: &mut Cpu, k: usize, el: u8, entry: u64, context: u64, now: u64) {
        let mut f=Cpu::new();
        f.profile=c.profile;   // the core keeps its identity: the board's (`BoardModel::core_profile`)
        f.sys.cntfrq=CNTFRQ;
        f.sys.mpidr=core_mpidr(k);
        f.firmware_calls_to_host=true;
        f.ram=c.ram; f.ram_len=c.ram_len;
        f.take_code_pages_from(c);
        f.instret=c.instret;
        f.sys.time_base_ns=now; f.sys.time_base_instret=c.instret;
        f.el=el; f.spsel=true; f.daif=0xf<<6; f.pc=entry; f.x[0]=context;
        f.sys.cpacr_el1=3<<20;
        f.jit_off=c.jit_off; f.watch=c.watch.clone(); f.crypto=c.crypto; f.mt=c.mt; f.wall_clock=c.wall_clock;
        let mut old=std::mem::replace(c,f);
        old.hand_jit_to(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The counter's arithmetic without 128-bit division gives what the 128-bit one did, edges
    /// and saturation included.
    #[test]
    fn counter_arithmetic_matches_the_128_bit_division() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut values = vec![0, 1, 2, 3, 124, 125, 126, u64::MAX, u64::MAX - 1, u64::MAX / 125 * 3, u64::MAX / 3 * 3, u64::MAX / 125 * 3 + 2];
        for _ in 0..100_000 { x ^= x << 13; x ^= x >> 7; x ^= x << 17; values.push(x >> (x % 64)); }
        for v in values {
            let ns = ((v as u128 * 1_000_000_000).div_ceil(CNTFRQ as u128)).min(u64::MAX as u128) as u64;
            assert_eq!(Machine::ns_of_count(v), ns, "ns_of_count({v})");
            assert_eq!(arm_a64::sysreg::count_at(v, CNTFRQ), (v as u128 * CNTFRQ as u128 / 1_000_000_000) as u64, "count_at({v})");
        }
    }

    /// The two cores' counter slots, then the count of reads behind the other core's
    /// (`arm_a64::sysreg::COUNTER_TEST_LOOP`)
    const SLOTS: u64 = 0x20000;

    /// Two cores running `COUNTER_TEST_LOOP` (with the block JIT if `jit`; None: the host has none).
    fn counter_loop_machine(jit: bool) -> Option<Machine> {
        let mut m = Machine::with_cpus(128 << 20, 2).unwrap();
        if jit && !m.enable_jit() { return None; }
        for (k, w) in arm_a64::sysreg::COUNTER_TEST_LOOP.iter().enumerate() { m.soc.ram[0x10000 + 4 * k..][..4].copy_from_slice(&w.to_le_bytes()); }
        let c = &mut m.cpus[0];
        (c.el, c.pc, c.x[0]) = (1, 0x10000, SLOTS);
        m.cpu_on(0, 1, 0x10000, SLOTS + 8);
        Some(m)
    }

    /// `--net lockstep`: what the guest sends waits with its time; a frame from the wire goes
    /// to the MAC only while its receiver is on.
    #[test]
    fn a_wired_port_keeps_sent_frames_with_their_time() {
        let mut m = Machine::with_cpus(128 << 20, 1).unwrap();
        m.connect_wire();
        assert!(m.soc.net.is_none());
        assert!(!m.wire_receive(&[0; 60]), "the receiver is off");
        m.soc.gmac.tx_out.push(vec![1; 60]);
        m.soc.service(5_000);
        assert_eq!(m.take_wire_sent(), vec![(5_000, vec![1; 60])]);
        assert!(m.take_wire_sent().is_empty());
        m.soc.gmac.write(0x1108, 1);
        assert!(m.wire_receive(&[2; 60]));
        assert_eq!(m.soc.gmac.rx_queue.len(), 1);
        // not wired: nothing is kept, nothing taken
        let mut n = Machine::with_cpus(128 << 20, 1).unwrap();
        n.soc.gmac.tx_out.push(vec![1; 60]);
        n.soc.service(5_000);
        assert!(n.take_wire_sent().is_empty() && !n.wire_receive(&[2; 60]));
    }

    fn word(m: &Machine, a: u64) -> u64 { u64::from_le_bytes(m.soc.ram[a as usize..a as usize + 8].try_into().unwrap()) }

    /// The cores take turns on one thread, each on its own clock, every turn from the round's
    /// start: a core must still never read the counter behind a value another core already read
    /// (it is one system counter; Linux's vDSO turns a counter one cycle behind into a time
    /// (mult mod 256) x 2^32 ns ahead, 734 s at 24 MHz).
    #[test]
    fn the_counter_never_runs_backwards_between_cores() {
        // interpreted, and with the block JIT where the host has one
        for jit in [false, true] {
            let Some(mut m) = counter_loop_machine(jit) else { continue };
            for _ in 0..4 { assert!(matches!(m.run(1_000_000), Stop::Budget)); }
            assert!(m.cpus.iter().all(|c| c.instret > 1_900_000), "both cores ran their share");
            // two cores sharing 4 M instructions: 2 ms each, 48 000 ticks of 24 MHz
            let last = word(&m, SLOTS).max(word(&m, SLOTS + 8));
            assert!((47_500..=48_500).contains(&last), "counter {last}");
            assert_eq!(word(&m, SLOTS + 16), 0, "reads of the counter behind another core's (JIT {jit})");
        }
    }

    /// A snapshot taken in the middle of a round: core 0 has finished its turn, up to a turn ahead
    /// of the machine's time, and read the counter there. After the restore core 1 (stepped as a
    /// debugger would after loading it) must not read the counter behind that. This board
    /// restores into its existing cores: what they read before the load must not count either.
    #[test]
    fn a_restore_does_not_take_the_counter_back() {
        let mut m = counter_loop_machine(false).unwrap();
        assert!(matches!(m.run(1_031_000), Stop::Budget));
        assert!(m.cpus[0].now_ns() > m.now, "core 0 is ahead of the machine's time at the snapshot");
        let snap = m.save().unwrap();
        // into a machine that has not run, and into one that ran past the snapshot's time
        for before in [0, 3_000_000] {
            let mut n = counter_loop_machine(false).unwrap();
            if before > 0 { assert!(matches!(n.run(before), Stop::Budget)); }
            n.restore(&snap).unwrap();
            // a few passes of core 1's loop: each loads core 0's last read before reading the counter
            for _ in 0..40 { n.debug_step(1); }
            assert!(n.cpus[1].instret >= m.cpus[1].instret + 40, "core 1 stepped");
            assert_eq!(word(&n, SLOTS + 16), word(&m, SLOTS + 16), "reads of the counter behind core 0's after the restore");
            // the counter goes on from the snapshot's time, not held at a time from before the load
            let (read, core0) = (word(&n, SLOTS + 8), word(&m, SLOTS));
            assert!(read < core0 + 1_000, "core 1 read {read} after the restore, core 0 {core0} before the snapshot ({before})");
        }
    }
}
