//! Linux arm64 direct boot with a reduced RK3588S DT, not the vendor firmware chain.
//! The DT follows the board (`BoardModel`): the Orange Pi 5's devices, or the Radxa CM5's.
use emu_core::fdt::Fdt;
use crate::{BoardModel, Chip, Machine};

pub const DEFAULT_CMDLINE:&str="console=ttyS2,1500000n8 earlycon=uart8250,mmio32,0xfeb50000 8250.nr_uarts=3 rdinit=/init loglevel=7";
/// The RK3566's (Radxa Zero 3W): its UART2, or UART3 when UART2 is the servo bus.
pub const DEFAULT_CMDLINE_RK3566:&str="console=ttyS2,1500000n8 earlycon=uart8250,mmio32,0xfe660000 8250.nr_uarts=10 rdinit=/init loglevel=7";
pub const DEFAULT_CMDLINE_RK3566_BUS:&str="console=ttyS3,1500000n8 earlycon=uart8250,mmio32,0xfe670000 8250.nr_uarts=10 rdinit=/init loglevel=7";
/// The console part of the command line the emulated firmware gives an Armbian image.
fn console_args(board:BoardModel,uart2_bus:bool)->String {
    // the Microduck's own board: UART2 is only the console, `ttyS3` by its alias swap (the image
    // itself names `ttyFIQ0`, Rockchip's FIQ debugger, which the emulator does not have)
    if board==BoardModel::Microduck {return format!("console=ttyS3,1500000 earlycon=uart8250,mmio32,{:#x} 8250.nr_uarts=10",crate::rk3566::UART2);}
    match (board.chip(),uart2_bus) {
        (Chip::Rk3566,true)=>format!("console=ttyS3,1500000 earlycon=uart8250,mmio32,{:#x} 8250.nr_uarts=10",crate::rk3566::UART3),
        (Chip::Rk3566,false)=>format!("console=ttyS2,1500000 earlycon=uart8250,mmio32,{:#x} 8250.nr_uarts=10",crate::rk3566::UART2),
        _=>"console=ttyS2,1500000 earlycon=uart8250,mmio32,0xfeb50000 8250.nr_uarts=3".into(),
    }
}
pub const DTB:u64=0x03f0_0000;
/// Phandles of the cpu nodes (core k: CPU_PHANDLE + k).
const CPU_PHANDLE:u32=0x10;
pub const INITRD:u64=0x0400_0000;

/// What the reduced DT describes besides the fixed devices.
#[derive(Clone, Debug, Default)]
pub struct Hardware {
    /// the board, which decides the root compatible and the board-level devices
    pub board: BoardModel,
    /// a microSD card is in the slot (the DW MMC node)
    pub sd: bool,
    /// the Mali-G610 node (`--gpu probe`)
    pub gpu: bool,
    /// cores 0..cpus: 0..3 are Cortex-A55, 4..7 Cortex-A76
    pub cpus: usize,
    /// the firmware's HDMI framebuffer (address, mode)
    pub framebuffer: Option<(u64, crate::display::Mode)>,
    /// the devices on SPI0, SPI1 and SPI4, by chip select
    pub spi: [[Option<crate::spi::OfNode>; crate::spi::CHIP_SELECTS]; 3],
    /// the GPIOs that are SPI chip selects (`Soc::spi_cs_gpio`)
    pub spi_cs_gpio: [[Option<(usize, u32)>; crate::spi::CHIP_SELECTS]; 3],
    /// the GPIOs SPI devices interrupt on (`Soc::spi_irq_gpio`)
    pub spi_irq_gpio: [[Option<(usize, u32)>; crate::spi::CHIP_SELECTS]; 3],
    /// RK3566: UART2 is wired to a bus (the Microduck's servos), the console is UART3
    pub uart2_bus: bool,
    /// RK3566: UART4 is attached (`Machine::attach_uart4`)
    pub uart4: bool,
}
impl Hardware {
    pub fn of(m:&Machine)->Self {
        let spi=std::array::from_fn(|k|std::array::from_fn(|n|m.soc.spi[k].devices[n].as_ref().map(|d|d.of_node())));
        Self{board:m.board,sd:m.soc.mmc.card.present(),gpu:m.gpu_probe,cpus:m.cpus.len(),framebuffer:m.soc.display.scanout,spi,spi_cs_gpio:m.soc.spi_cs_gpio,spi_irq_gpio:m.soc.spi_irq_gpio,uart2_bus:m.soc.bus.is_some(),uart4:m.soc.remote.is_some()}
    }
}

pub fn device_tree(ram:u64,cmdline:&str,initrd:Option<(u64,u64)>, sd:bool)->Vec<u8> {
    device_tree_for(ram,cmdline,initrd,&Hardware{sd,cpus:1,..Default::default()})
}
pub fn device_tree_for(ram:u64,cmdline:&str,initrd:Option<(u64,u64)>,hw:&Hardware)->Vec<u8> {
    if hw.board.chip()==Chip::Rk3566 { return device_tree_rk3566(ram,cmdline,initrd,hw); }
    let (sd,gpu,cpus)=(hw.sd,hw.gpu,hw.cpus);
    let mut f=Fdt::default();
    f.begin("");
    let opi5=hw.board==BoardModel::OrangePi5;
    match hw.board {
        BoardModel::OrangePi5=>{f.strs("compatible", &["xunlong,orangepi-5","rockchip,rk3588s"]);f.str("model","Orange Pi 5 (sbc-emu reduced RK3588S DT)");}
        // the module itself, as mainline's rk3588s-radxa-cm5.dtsi (Linux 7.0) has it; carriers
        // add their own compatible in front
        BoardModel::RadxaCm5=>{f.strs("compatible", &["radxa,cm5","rockchip,rk3588s"]);f.str("model","Radxa CM5 (sbc-emu reduced RK3588S DT)");}
        // the carrier is an overlay on the module's DT (mcb-io.dts): the compatible stays the CM5's
        BoardModel::AsimovMcb=>{f.strs("compatible", &["radxa,cm5","rockchip,rk3588s"]);f.str("model","Asimov 1 motion control board, Radxa CM5 (sbc-emu reduced RK3588S DT)");}
        BoardModel::RadxaZero3|BoardModel::Microduck=>unreachable!("the RK3566's tree is device_tree_rk3566"),
    }
    f.cells("#address-cells",&[2]); f.cells("#size-cells",&[2]); f.cells("interrupt-parent",&[1]);
    f.begin("aliases");f.str("serial2","/serial@feb50000");
    if !opi5 {
        // the banks' numbers (the pin controller and the GPIO driver find a bank by its alias)
        // and the buses' (Linux names a device spiN.CS after its controller's alias)
        for (k,(base,_)) in crate::gpio::BANKS.iter().enumerate() {f.str(&format!("gpio{k}"),&format!("/pinctrl/gpio@{base:x}"));}
        for (name,(base,_)) in crate::spi::NAMES.iter().zip(crate::spi::CONTROLLERS) {f.str(name,&format!("/spi@{base:x}"));}
        // and the IMU's bus number: /dev/i2c-7, as on the robot
        if hw.board==BoardModel::AsimovMcb {f.str("i2c7",&format!("/i2c@{:x}",crate::I2C7));}
        // the module's Ethernet is ethernet0, as in mainline's rk3588s-radxa-cm5.dtsi: systemd
        // names it end0 from that alias (its OF naming), as on a real CM5
        f.str("ethernet0","/ethernet@fe1c0000");
    }
    f.end();
    f.begin("chosen");f.str("bootargs",cmdline);f.str("stdout-path","serial2:1500000n8");
    if let Some((a,b))=initrd {f.cells("linux,initrd-start",&[(a>>32) as u32,a as u32]);f.cells("linux,initrd-end",&[(b>>32) as u32,b as u32]);}
    if let Some((addr,mode))=hw.framebuffer {
        // The HDMI framebuffer the firmware set up, for simpledrm (its memory is reserved below).
        f.cells("#address-cells",&[2]);f.cells("#size-cells",&[2]);f.empty("ranges");
        f.begin(&format!("framebuffer@{addr:x}"));f.str("compatible","simple-framebuffer");
        f.cells("reg",&[(addr>>32) as u32,addr as u32,0,crate::display::FB_SLOT as u32]);
        f.cells("width",&[mode.width]);f.cells("height",&[mode.height]);f.cells("stride",&[mode.stride()]);
        f.str("format","x8r8g8b8");f.str("status","okay");f.end();
    }
    f.end();
    f.begin("reserved-memory");f.cells("#address-cells",&[2]);f.cells("#size-cells",&[2]);f.empty("ranges");
    if let Some((addr,_))=hw.framebuffer {
        f.begin(&format!("framebuffer@{addr:x}"));f.cells("reg",&[(addr>>32) as u32,addr as u32,0,crate::display::FB_SLOT as u32]);f.empty("no-map");f.end();
    }
    // the SCMI channel's shared memory (Linux maps it as I/O memory)
    f.begin(&format!("shmem@{:x}",crate::scmi::SHMEM));f.str("compatible","arm,scmi-shmem");
    f.cells("reg",&[0,crate::scmi::SHMEM as u32,0,crate::scmi::SHMEM_SIZE as u32]);f.empty("no-map");f.cells("phandle",&[PH_SCMI_SHMEM]);f.end();
    f.end();
    // The firmware's SCMI clocks and resets over SMC (what TF-A provides on the RK3588).
    f.begin("firmware");f.begin("scmi");f.str("compatible","arm,scmi-smc");f.cells("arm,smc-id",&[crate::scmi::SMC_ID]);
    f.cells("shmem",&[PH_SCMI_SHMEM]);f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    f.begin("protocol@14");f.cells("reg",&[0x14]);f.cells("#clock-cells",&[1]);f.cells("phandle",&[PH_SCMI_CLK]);f.end();
    f.begin("protocol@16");f.cells("reg",&[0x16]);f.cells("#reset-cells",&[1]);f.cells("phandle",&[PH_SCMI_RESET]);f.end();
    f.end();f.end();
    f.begin("memory@0");f.str("device_type","memory");f.cells("reg",&[0,0,(ram>>32) as u32,ram as u32]);f.end();
    f.begin("cpus");f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    for k in 0..cpus {
        let reg=crate::gic::affinity(k) as u32;
        f.begin(&format!("cpu@{reg:x}"));f.str("device_type","cpu");
        f.str("compatible",if k<4 {"arm,cortex-a55"} else {"arm,cortex-a76"});f.cells("reg",&[reg]);f.str("enable-method","psci");
        // relative capacities as in the mainline rk3588s.dtsi (energy-aware scheduling)
        f.cells("capacity-dmips-mhz",&[if k<4 {530} else {1024}]);
        if opi5 {
            f.cells("clocks",&[if k<4 {6} else {7}]);
        } else {
            // the CM5 boards: the cluster's SCMI clock and OPP table, so Linux's cpufreq-dt
            // runs the cores (`scaling_governor` and the rest), as on a real module
            let (clk,opp)=match k {0..=3=>(crate::scmi::clk::CPUL,PH_OPP[0]),4|5=>(crate::scmi::clk::CPUB01,PH_OPP[1]),_=>(crate::scmi::clk::CPUB23,PH_OPP[2])};
            f.cells("clocks",&[PH_SCMI_CLK,clk]);f.cells("operating-points-v2",&[opp]);
        }
        f.cells("phandle",&[CPU_PHANDLE+k as u32]);f.end();
    }
    // Clusters as in the mainline rk3588s.dtsi: the A55s share one, the A76s are in pairs.
    // Linux reads the capacities above only through a cpu-map.
    f.begin("cpu-map");
    for (c,cores) in [(0..4),(4..6),(6..8)].into_iter().enumerate() {
        if cores.start>=cpus {break;}
        f.begin(&format!("cluster{c}"));
        for (n,k) in cores.filter(|&k|k<cpus).enumerate() { f.begin(&format!("core{n}"));f.cells("cpu",&[CPU_PHANDLE+k as u32]);f.end(); }
        f.end();
    }
    f.end();
    f.end();
    // The cores' fixed rates (the board's top OPPs), which the scheduler's capacities scale by.
    for (name,hz,ph) in [("cpu-little-clock",1_800_000_000u32,6),("cpu-big-clock",2_400_000_000,7)] {
        f.begin(name);f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[hz]);f.cells("phandle",&[ph]);f.end();
    }
    if !opi5 { opp_tables(&mut f); }
    f.begin("psci");f.strs("compatible",&["arm,psci-1.0","arm,psci-0.2"]);f.str("method","smc");f.end();
    f.begin("timer");f.str("compatible","arm,armv8-timer");f.empty("always-on");
    f.cells("interrupts",&[1,13,4,1,14,4,1,11,4,1,10,4]);f.end();
    f.begin("interrupt-controller@fe600000");f.str("compatible","arm,gic-v3");
    f.cells("reg",&[0,0xfe600000,0,0x10000,0,0xfe680000,0,0x100000]);
    f.empty("interrupt-controller");f.cells("#interrupt-cells",&[3]);f.cells("#address-cells",&[2]);f.cells("#size-cells",&[2]);f.empty("ranges");f.cells("phandle",&[1]);f.end();
    // Firmware-initialized clocks: CRU/PMU/pinctrl are intentionally absent in this DT.
    f.begin("uart-clock");f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[24_000_000]);f.cells("phandle",&[2]);f.end();
    f.begin("serial@feb50000");f.strs("compatible",&["rockchip,rk3588-uart","snps,dw-apb-uart"]);
    f.cells("reg",&[0,0xfeb50000,0,0x100]);f.cells("interrupts",&[0,333,4]);
    f.cells("reg-shift",&[2]);f.cells("reg-io-width",&[4]);f.cells("clocks",&[2,2]);f.strs("clock-names",&["baudclk","apb_pclk"]);f.end();
    if gpu {
        f.begin("gpu-supply");f.str("compatible","regulator-fixed");f.str("regulator-name","gpu");
        f.cells("regulator-min-microvolt",&[750000]);f.cells("regulator-max-microvolt",&[750000]);
        f.empty("regulator-always-on");f.cells("phandle",&[4]);f.end();
        f.begin("gpu-opp-table");f.str("compatible","operating-points-v2");f.cells("phandle",&[5]);
        f.begin("opp-24000000");f.cells("opp-hz",&[0,24000000]);f.cells("opp-microvolt",&[750000]);f.end();f.end();
        f.begin("gpu@fb000000"); f.cells("mali-supply",&[4]);f.cells("operating-points-v2",&[5]); f.strs("compatible",&["rockchip,rk3588-mali","arm,mali-valhall-csf"]);
        f.cells("reg",&[0,0xfb000000,0,0x200000]);f.cells("interrupts",&[0,92,4,0,93,4,0,94,4]);
        f.strs("interrupt-names",&["job","mmu","gpu"]);f.cells("clocks",&[2,2,2]);
        f.strs("clock-names",&["core","coregroup","stacks"]);f.end();
    }
    f.begin("ethernet@fe1c0000"); f.strs("compatible",&["snps,dwmac-4.20a","snps,dwmac"]);
    f.cells("reg",&[0,0xfe1c0000,0,0x10000]); f.cells("interrupts",&[0,234,4]);
    f.str("interrupt-names","macirq"); f.cells("clocks",&[2,2]); f.strs("clock-names",&["stmmaceth","pclk"]);
    f.prop("local-mac-address",&[0x52,0x54,0x00,0x12,0x34,0x56]);
    f.str("phy-mode",if opi5 {"rgmii-rxid"} else {"rgmii-id"}); f.cells("phy-handle",&[3]);
    f.begin("mdio"); f.str("compatible","snps,dwmac-mdio"); f.cells("#address-cells",&[1]); f.cells("#size-cells",&[0]);
    f.begin("ethernet-phy@1"); f.cells("reg",&[1]); f.cells("phandle",&[3]); f.end(); f.end(); f.end();
    // The rest is the Orange Pi 5's: its USB-A port, M.2 slot, audio, HDMI and microSD. A CM5
    // carrier wires its own (the CM5's eMMC is not modelled).
    if !opi5 {
        pin_nodes(&mut f); spi_nodes(&mut f,hw); if hw.board==BoardModel::AsimovMcb {i2c7_node(&mut f);}
        // a card in the CM5 IO board's microSD slot (`--sd`): the same SD host as the Orange Pi 5's
        if sd {sd_node(&mut f);}
        f.end(); return f.finish();
    }
    // The USB 3.0 host (usb_host2_xhci): the board's USB-A port. Its DWC3 glue is left in
    // host mode by the firmware, so Linux sees a platform xHCI.
    f.begin("usb@fcd00000");f.str("compatible","generic-xhci");
    f.cells("reg",&[0,crate::XHCI as u32,0,0x10000]);f.cells("interrupts",&[0,(crate::XHCI_IRQ-32) as u32,4]);f.end();
    // The M.2 slot's PCIe 2.0 x1 controller as a generic ECAM host with one bus; INTA of
    // device 0 is the controller's legacy interrupt.
    {
        use crate::pcie::{ECAM,ECAM_SIZE,MEM,MEM_SIZE,IRQ};
        f.begin(&format!("pcie@{ECAM:x}"));f.str("compatible","pci-host-ecam-generic");f.str("device_type","pci");
        f.cells("reg",&[0,ECAM as u32,0,ECAM_SIZE as u32]);f.cells("bus-range",&[0,0]);
        f.cells("#address-cells",&[3]);f.cells("#size-cells",&[2]);f.cells("#interrupt-cells",&[1]);
        f.cells("ranges",&[0x0200_0000,0,MEM as u32,0,MEM as u32,0,MEM_SIZE as u32]);
        f.cells("interrupt-map-mask",&[0,0,0,7]);
        f.cells("interrupt-map",&[0,0,0,1, 1,0,0, 0,(IRQ-32) as u32,4]);
        f.empty("dma-coherent");f.end();
    }
    audio_nodes(&mut f,hw.framebuffer.is_some());
    if hw.framebuffer.is_some() { display_nodes(&mut f); }
    if sd {
        sd_node(&mut f);
    }
    f.end();f.finish()
}

/// The Radxa Zero 3W's reduced RK3566 DT: four Cortex-A55 in one cluster, the GIC-600, UART2 (and
/// UART3 when UART2 is the servo bus) and the microSD slot, at the addresses of mainline's
/// `rk356x-base.dtsi`. Clocks are the firmware's, fixed: no CRU, PMU or pin controller, as on the
/// RK3588 boards.
fn device_tree_rk3566(ram:u64,cmdline:&str,initrd:Option<(u64,u64)>,hw:&Hardware)->Vec<u8> {
    use crate::rk3566::*;
    let mut f=Fdt::default();
    f.begin("");
    let duck=hw.board==BoardModel::Microduck;
    if duck {
        // the root compatible and model of Pollen's rk3566-microduck-face-board-v1.dtb
        // (microduck_yocto): robotd-params reads the first string as `face-board-v1`
        f.strs("compatible",&["pollen,microduck-face-board-v1","pollen,microduck-beta","rockchip,rk3566"]);
        f.str("model","Pollen Robotics microduck beta, face board V1.0 (sbc-emu reduced RK3566 DT)");
    } else {
        // the root compatible of Armbian's own rk3566-radxa-zero3.dtb (vendor 6.1): the board as
        // robotd's `Board::detect` and the image's userland know it
        f.strs("compatible",&["radxa,zero3-aic8800ds2","rockchip,rk3566"]);f.str("model","Radxa ZERO 3 (sbc-emu reduced RK3566 DT)");
    }
    f.cells("#address-cells",&[2]);f.cells("#size-cells",&[2]);f.cells("interrupt-parent",&[1]);
    // the UARTs' numbers. The Zero 3W: ttyS2 is UART2 whatever else is there, as on the board.
    // The Microduck's board: Pollen's alias swap, the bus UART3 is ttyS2 and the console UART2 is
    // ttyS3; and the eMMC is mmc0 (the image's disk is mmcblk0 whichever host carries it here)
    f.begin("aliases");
    if duck {
        f.str("serial2",&format!("/serial@{UART3:x}"));f.str("serial3",&format!("/serial@{UART2:x}"));
        if hw.sd {f.str("mmc0",&format!("/mmc@{SDMMC0:x}"));}
        // rk3x-i2c (the BSP's) numbers its adapters by alias only, and refuses a bus without one
        f.str("i2c0",&format!("/i2c@{:x}",crate::duck_audio::I2C0));
        f.str("i2c1",&format!("/i2c@{:x}",crate::duck_board::I2C1));
        f.str("i2c2",&format!("/i2c@{:x}",crate::duck_camera::I2C2));
        f.str("i2c3",&format!("/i2c@{:x}",crate::duck_face::I2C3));
        // gpio-rockchip numbers its banks by alias
        for (k,(base,_)) in crate::rk3566::GPIO_BANKS.iter().enumerate() {f.str(&format!("gpio{k}"),&format!("/pinctrl/gpio@{base:x}"));}
        f.str("csi2dphy0","/csi2-dphy0");
        // spidev names its devices after the bus alias: /dev/spidev1.0 (NFC), /dev/spidev3.0 (ToF)
        f.str("spi1",&format!("/spi@{:x}",crate::duck_spi::SPI1));f.str("spi3",&format!("/spi@{:x}",crate::duck_spi::SPI3));
        f.str("serial1",&format!("/serial@{UART1:x}"));
        f.str("mmc2",&format!("/mmc@{SDMMC1:x}"));
    } else {
        f.str("serial2",&format!("/serial@{UART2:x}"));
        if hw.uart2_bus {f.str("serial3",&format!("/serial@{UART3:x}"));}
    }
    if hw.uart4 {f.str("serial4",&format!("/serial@{UART4:x}"));}
    f.end();
    f.begin("chosen");f.str("bootargs",cmdline);f.str("stdout-path",if duck || hw.uart2_bus {"serial3:1500000n8"} else {"serial2:1500000n8"});
    if let Some((a,b))=initrd {f.cells("linux,initrd-start",&[(a>>32) as u32,a as u32]);f.cells("linux,initrd-end",&[(b>>32) as u32,b as u32]);}
    f.end();
    f.begin("memory@0");f.str("device_type","memory");f.cells("reg",&[0,0,(ram>>32) as u32,ram as u32]);f.end();
    f.begin("cpus");f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    for k in 0..hw.cpus {
        let reg=crate::gic::affinity(k) as u32;
        f.begin(&format!("cpu@{reg:x}"));f.str("device_type","cpu");f.str("compatible","arm,cortex-a55");
        f.cells("reg",&[reg]);f.str("enable-method","psci");f.cells("clocks",&[6]);f.cells("phandle",&[CPU_PHANDLE+k as u32]);f.end();
    }
    f.begin("cpu-map");f.begin("cluster0");
    for k in 0..hw.cpus {f.begin(&format!("core{k}"));f.cells("cpu",&[CPU_PHANDLE+k as u32]);f.end();}
    f.end();f.end();
    f.end();
    // the Zero 3W's top OPP
    f.begin("cpu-clock");f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[1_800_000_000]);f.cells("phandle",&[6]);f.end();
    f.begin("psci");f.strs("compatible",&["arm,psci-1.0","arm,psci-0.2"]);f.str("method","smc");f.end();
    f.begin("timer");f.str("compatible","arm,armv8-timer");f.empty("always-on");
    f.cells("interrupts",&[1,13,4,1,14,4,1,11,4,1,10,4]);f.end();
    f.begin(&format!("interrupt-controller@{GICD:x}"));f.str("compatible","arm,gic-v3");
    f.cells("reg",&[0,GICD as u32,0,0x10000,0,GICR as u32,0,GICR_SIZE as u32]);
    f.empty("interrupt-controller");f.cells("#interrupt-cells",&[3]);f.cells("#address-cells",&[2]);f.cells("#size-cells",&[2]);f.empty("ranges");f.cells("phandle",&[1]);f.end();
    f.begin("uart-clock");f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[24_000_000]);f.cells("phandle",&[2]);f.end();
    let mut uarts=vec![(UART2,UART2_IRQ)];
    if duck || hw.uart2_bus {uarts.push((UART3,UART3_IRQ));}
    if duck {uarts.push((UART1,UART1_IRQ));}
    if hw.uart4 {uarts.push((UART4,UART4_IRQ));}
    for (base,irq) in uarts {
        f.begin(&format!("serial@{base:x}"));f.strs("compatible",&["rockchip,rk3568-uart","snps,dw-apb-uart"]);
        reg(&mut f,base,0x100);f.cells("interrupts",&[0,(irq-32) as u32,4]);
        f.cells("reg-shift",&[2]);f.cells("reg-io-width",&[4]);f.cells("clocks",&[2,2]);f.strs("clock-names",&["baudclk","apb_pclk"]);f.end();
    }
    if duck {
        // the USB-C port: the OTG controller as a device (the board's DT says `otg`, with the
        // role from its Type-C extcon; the emulator has no Type-C controller)
        f.begin(&format!("usb@{USB_OTG:x}"));f.str("compatible","snps,dwc3");
        reg(&mut f,USB_OTG,peripherals::dwc3::SIZE);f.cells("interrupts",&[0,(USB_OTG_IRQ-32) as u32,4]);
        f.str("dr_mode","peripheral");f.str("maximum-speed","high-speed");f.str("phy_type","utmi_wide");
        f.empty("snps,dis_u2_susphy_quirk");f.empty("snps,dis_enblslpm_quirk");f.empty("snps,usb2-lpm-disable");f.end();
    }
    if duck {
        duck_audio_nodes(&mut f);
        duck_board_nodes(&mut f);
        duck_camera_nodes(&mut f);
        duck_spi_nodes(&mut f);
        duck_face_nodes(&mut f);
        duck_pin_nodes(&mut f);
        // SDMMC1 with the WQ9201S soldered to it, as Pollen's DT has it (the power sequence and
        // the UHS modes left out: the chip is on from the start, at high speed)
        f.begin(&format!("mmc@{SDMMC1:x}"));f.strs("compatible",&["rockchip,rk3568-dw-mshc","rockchip,rk3288-dw-mshc"]);
        reg(&mut f,SDMMC1,0x4000);f.cells("interrupts",&[0,(SDMMC1_IRQ-32) as u32,4]);
        f.cells("clocks",&[2,2]);f.strs("clock-names",&["biu","ciu"]);f.cells("fifo-depth",&[256]);
        f.cells("max-frequency",&[50000000]);f.empty("supports-sdio");f.cells("bus-width",&[4]);f.empty("disable-wp");
        f.empty("cap-sd-highspeed");f.empty("cap-sdio-irq");f.empty("keep-power-in-suspend");f.empty("non-removable");
        f.empty("no-sd");f.empty("no-mmc");f.end();
    }
    if hw.sd {
        f.begin(&format!("mmc@{SDMMC0:x}"));f.strs("compatible",&["rockchip,rk3568-dw-mshc","rockchip,rk3288-dw-mshc"]);
        reg(&mut f,SDMMC0,0x4000);f.cells("interrupts",&[0,(SDMMC0_IRQ-32) as u32,4]);
        f.cells("clocks",&[2,2]);f.strs("clock-names",&["biu","ciu"]);f.cells("fifo-depth",&[256]);
        f.cells("bus-width",&[4]);f.cells("max-frequency",&[24000000]);f.empty("disable-wp");f.end();
    }
    f.end();f.finish()
}

const PH_DUCK_MCLK:u32=0x60; const PH_DUCK_CODEC_MCLK:u32=0x61; const PH_DUCK_DMAC1:u32=0x62; const PH_DUCK_I2S1:u32=0x63;
const PH_DUCK_PDM:u32=0x64; const PH_DUCK_CODEC:u32=0x65; const PH_DUCK_DMIC:u32=0x66;
const PH_OTP_ID:u32=0x67; const PH_OTP_CPU_VERSION:u32=0x68; const PH_OTP_CPU_CODE:u32=0x69;

/// The Microduck's identity (`duck_board`), as Pollen's face-board DT has it: the OTP with the
/// cells `rockchip-cpuinfo` reads (its `id` is what `/proc/cpuinfo`'s Serial comes from), and I2C1
/// with the ID EEPROM (`atmel,24c32` at 0x50, read-only), which the at24 driver exposes as
/// `/sys/bus/i2c/devices/1-0050/eeprom`.
fn duck_board_nodes(f:&mut Fdt) {
    use crate::duck_board::*;
    f.begin(&format!("otp@{OTP:x}"));f.str("compatible","rockchip,rk3568-otp");reg(f,OTP,OTP_SIZE);
    f.cells("#address-cells",&[1]);f.cells("#size-cells",&[1]);
    f.cells("clocks",&[2,2,2,2]);f.strs("clock-names",&["usr","sbpi","apb","phy"]);
    f.begin("cpu-code@2");f.cells("reg",&[2,2]);f.cells("phandle",&[PH_OTP_CPU_CODE]);f.end();
    f.begin("cpu-version@8");f.cells("reg",&[8,1]);f.cells("bits",&[3,3]);f.cells("phandle",&[PH_OTP_CPU_VERSION]);f.end();
    f.begin("id@a");f.cells("reg",&[0xa,0x10]);f.cells("phandle",&[PH_OTP_ID]);f.end();
    f.end();
    f.begin("cpuinfo");f.str("compatible","rockchip,cpuinfo");
    f.cells("nvmem-cells",&[PH_OTP_ID,PH_OTP_CPU_VERSION,PH_OTP_CPU_CODE]);f.strs("nvmem-cell-names",&["id","cpu-version","cpu-code"]);f.end();
    f.begin(&format!("i2c@{I2C1:x}"));f.strs("compatible",&["rockchip,rk3568-i2c","rockchip,rk3399-i2c"]);reg(f,I2C1,0x1000);
    f.cells("clocks",&[2,2]);f.strs("clock-names",&["i2c","pclk"]);f.cells("interrupts",&[0,(I2C1_IRQ-32) as u32,4]);
    f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    f.begin(&format!("eeprom@{EEPROM_ADDRESS:x}"));f.str("compatible","atmel,24c32");f.cells("reg",&[u32::from(EEPROM_ADDRESS)]);
    f.cells("pagesize",&[32]);f.empty("read-only");f.end();
    f.end();
}

const PH_CAM_XVCLK:u32=0x70; const PH_CAM_ISPCLK:u32=0x71; const PH_CAM_GRF:u32=0x72; const PH_CAM_DPHY_HW:u32=0x73;
const PH_CAM_SENSOR_EP:u32=0x74; const PH_CAM_DPHY_IN:u32=0x75; const PH_CAM_DPHY_OUT:u32=0x76; const PH_CAM_ISP_IN:u32=0x77;
const PH_CAM_ISP:u32=0x78; const PH_CAM_ISP_MMU:u32=0x79; const PH_MPP_SRV:u32=0x7a; const PH_VENC_MMU:u32=0x7b; const PH_VENC_CLK:u32=0x7c; const PH_DUCK_SPICLK:u32=0x7d;

/// The Microduck's head camera and encoder (`duck_camera`), as Pollen's face-board DT has them:
/// the GC2093 on I2C2 (its module properties, which the driver requires and rkaiq names its tuning
/// file by), the CSI-2 D-PHY (`rockchip,hw` its register block, with SYS_GRF as its syscon), the ISP
/// with its IOMMU (the IOMMU's window inside the ISP's, as on the chip) and the virtual ISP the
/// media graph hangs on; then MPP's service node and the encoder with its two-bank IOMMU. The clocks
/// are fixed (the drivers' rate changes are not checked), and the power domains, resets and the
/// encoder's regulator and OPPs are left out: none is needed to run, and the regulator and the PMU
/// idle handshake would hold the probe.
/// The beta board's SPI1 (the ST25R100 NFC reader) and SPI3 (the VL53L8CX), spidev each, as
/// Pollen's tree has them less the DMA channels (the model is PIO) and the reader's GPIO chip
/// select, interrupt and reset (see `duck_spi`).
fn duck_spi_nodes(f:&mut Fdt) {
    use crate::duck_spi::*;
    f.begin("duck-spi-clock");f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[crate::spi::SPICLK_HZ]);f.cells("phandle",&[PH_DUCK_SPICLK]);f.end();
    for (base,irq,hz,label) in [(SPI1,SPI1_IRQ,5_000_000u32,"nfc_reader"),(SPI3,SPI3_IRQ,8_000_000,"tof_spi")] {
        f.begin(&format!("spi@{base:x}"));f.strs("compatible",&["rockchip,rk3568-spi","rockchip,rk3066-spi"]);
        f.cells("reg",&[0,base as u32,0,crate::spi::SIZE as u32]);f.cells("interrupts",&[0,(irq-32) as u32,4]);
        f.cells("clocks",&[PH_DUCK_SPICLK,PH_DUCK_SPICLK]);f.strs("clock-names",&["spiclk","apb_pclk"]);
        f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);f.cells("num-cs",&[2]);
        f.begin("spidev@0");f.str("compatible","rockchip,spidev");f.cells("reg",&[0]);f.cells("spi-max-frequency",&[hz]);f.str("label",label);f.end();
        f.end();
    }
}

/// The face board V1.0's I2C3, as `rk3566-microduck-face-board-v1.dts` has it: the AW21009's nine
/// indicator LEDs and the AW2023's RGB flashlight, named as Pollen's udev rule and `robotctl led`
/// expect (the head IMU on the same bus is opened from user space and needs no node).
fn duck_face_nodes(f:&mut Fdt) {
    use crate::duck_face::*;
    f.begin(&format!("i2c@{I2C3:x}"));f.strs("compatible",&["rockchip,rk3568-i2c","rockchip,rk3399-i2c"]);
    f.cells("reg",&[0,I2C3 as u32,0,0x1000]);f.cells("clocks",&[2,2]);f.strs("clock-names",&["i2c","pclk"]);
    f.cells("interrupts",&[0,(I2C3_IRQ-32) as u32,4]);f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    f.begin("led-controller@20");f.str("compatible","awinic,aw21009");f.cells("reg",&[0x20]);
    f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    for (n,label) in [(1,"face:gr1:red"),(2,"face:gr1:green"),(3,"face:green2:green"),(4,"face:green1:green"),(5,"face:gb:green"),
                      (6,"face:gb:blue"),(7,"face:gr2:green"),(8,"face:gr2:red"),(9,"face:cam:red")] {
        f.begin(&format!("led@{n}"));f.cells("reg",&[n]);f.str("label",label);
        if n==7 {f.str("linux,default-trigger","heartbeat");}
        f.end();
    }
    f.end();
    f.begin("led-controller@45");f.str("compatible","awinic,aw2023");f.cells("reg",&[0x45]);f.cells("awinic,imax",&[1]);
    f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    for (n,label) in [(0,"face:rgb:blue"),(1,"face:rgb:green"),(2,"face:rgb:red")] {
        f.begin(&format!("led@{n}"));f.cells("reg",&[n]);f.str("label",label);f.end();
    }
    f.end();
    f.end();
}

/// The RK3566's pin controller and its five GPIO banks, as `rk356x.dtsi` has them (no pin groups:
/// the firmware's multiplexing stands), and the face board's button on GPIO4_D0 as Pollen's
/// `rk3566-microduck-face-board-v1.dts` declares it: gpio-keys `face-keys`, KEY_ENTER, active
/// low — `/dev/input/by-path/platform-face-keys-event` for configd's 5 s hold.
fn duck_pin_nodes(f:&mut Fdt) {
    const PH_PMUGRF:u32=0x7e;
    f.begin("syscon@fdc20000");f.strs("compatible",&["rockchip,rk3568-pmugrf","syscon","simple-mfd"]);reg(f,0xfdc2_0000,0x10000);f.cells("phandle",&[PH_PMUGRF]);f.end();
    f.begin("pinctrl");f.str("compatible","rockchip,rk3568-pinctrl");f.cells("rockchip,grf",&[PH_CAM_GRF]);f.cells("rockchip,pmu",&[PH_PMUGRF]);
    f.empty("ranges");f.cells("#address-cells",&[2]);f.cells("#size-cells",&[2]);f.cells("phandle",&[PH_PINCTRL]);
    for (k,&(base,irq)) in crate::rk3566::GPIO_BANKS.iter().enumerate() {
        f.begin(&format!("gpio@{base:x}"));f.str("compatible","rockchip,gpio-bank");reg(f,base,crate::gpio::SIZE);
        f.cells("interrupts",&[0,(irq-32) as u32,4]);f.cells("clocks",&[2,2]);
        f.empty("gpio-controller");f.cells("gpio-ranges",&[PH_PINCTRL,0,32*k as u32,32]);
        f.empty("interrupt-controller");f.cells("#gpio-cells",&[2]);f.cells("#interrupt-cells",&[2]);f.cells("phandle",&[PH_GPIO[k]]);f.end();
    }
    f.end();
    let (bank,pin)=crate::rk3566::FACE_BUTTON;
    f.begin("face-keys");f.str("compatible","gpio-keys");
    f.begin("face-button");f.str("label","face-button");f.cells("linux,code",&[28]);f.cells("gpios",&[PH_GPIO[bank],pin,1]);f.end();
    f.end();
}

fn duck_camera_nodes(f:&mut Fdt) {
    use crate::{duck_camera::*,rkisp,rkvenc};
    let reg=|f:&mut Fdt,base:u64,size:u64|f.cells("reg",&[0,base as u32,0,size as u32]);
    let clock=|f:&mut Fdt,name:&str,hz:u32,ph:u32|{f.begin(name);f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[hz]);f.cells("phandle",&[ph]);f.end();};
    clock(f,"cif-out-clock",27_000_000,PH_CAM_XVCLK);
    clock(f,"isp-clock",300_000_000,PH_CAM_ISPCLK);
    clock(f,"vcodec-clock",297_000_000,PH_VENC_CLK);
    f.begin("syscon@fdc60000");f.strs("compatible",&["rockchip,rk3568-grf","syscon","simple-mfd"]);reg(f,0xfdc6_0000,0x10000);f.cells("phandle",&[PH_CAM_GRF]);f.end();
    f.begin(&format!("i2c@{I2C2:x}"));f.strs("compatible",&["rockchip,rk3568-i2c","rockchip,rk3399-i2c"]);reg(f,I2C2,0x1000);
    f.cells("clocks",&[2,2]);f.strs("clock-names",&["i2c","pclk"]);f.cells("interrupts",&[0,(I2C2_IRQ-32) as u32,4]);
    f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    f.begin(&format!("camera-gc2093@{GC2093_ADDRESS:x}"));f.str("compatible","galaxycore,gc2093");f.cells("reg",&[u32::from(GC2093_ADDRESS)]);
    f.cells("clocks",&[PH_CAM_XVCLK]);f.str("clock-names","xvclk");
    f.cells("rockchip,camera-module-index",&[0]);f.str("rockchip,camera-module-facing","back");
    f.str("rockchip,camera-module-name","SIDB205300385-VA");f.str("rockchip,camera-module-lens-name","default");
    f.begin("port");f.begin("endpoint");f.cells("remote-endpoint",&[PH_CAM_DPHY_IN]);f.cells("data-lanes",&[1,2]);f.cells("phandle",&[PH_CAM_SENSOR_EP]);f.end();f.end();
    f.end();f.end();
    f.begin(&format!("csi2-dphy-hw@{DPHY:x}"));f.str("compatible","rockchip,rk3568-csi2-dphy-hw");reg(f,DPHY,DPHY_SIZE);
    f.cells("clocks",&[2]);f.str("clock-names","pclk");f.cells("rockchip,grf",&[PH_CAM_GRF]);f.cells("phandle",&[PH_CAM_DPHY_HW]);f.end();
    f.begin("csi2-dphy0");f.str("compatible","rockchip,rk3568-csi2-dphy");f.cells("rockchip,hw",&[PH_CAM_DPHY_HW]);
    f.begin("ports");f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    f.begin("port@0");f.cells("reg",&[0]);f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    f.begin("endpoint@1");f.cells("reg",&[1]);f.cells("remote-endpoint",&[PH_CAM_SENSOR_EP]);f.cells("data-lanes",&[1,2]);f.cells("phandle",&[PH_CAM_DPHY_IN]);f.end();f.end();
    f.begin("port@1");f.cells("reg",&[1]);f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    f.begin("endpoint@1");f.cells("reg",&[1]);f.cells("remote-endpoint",&[PH_CAM_ISP_IN]);f.cells("phandle",&[PH_CAM_DPHY_OUT]);f.end();f.end();
    f.end();f.end();
    f.begin(&format!("iommu@{:x}",rkisp::MMU));f.str("compatible","rockchip,iommu-v2");reg(f,rkisp::MMU,rkisp::MMU_SIZE);
    f.cells("interrupts",&[0,(rkisp::MMU_IRQ-32) as u32,4]);f.str("interrupt-names","isp_mmu");
    f.cells("clocks",&[PH_CAM_ISPCLK,PH_CAM_ISPCLK]);f.strs("clock-names",&["aclk","iface"]);f.empty("rockchip,disable-mmu-reset");
    f.cells("#iommu-cells",&[0]);f.cells("phandle",&[PH_CAM_ISP_MMU]);f.end();
    f.begin(&format!("rkisp@{:x}",rkisp::BASE));f.str("compatible","rockchip,rk3568-rkisp");reg(f,rkisp::BASE,rkisp::SIZE);
    f.cells("interrupts",&[0,(rkisp::MIPI_IRQ-32) as u32,4,0,(rkisp::MI_IRQ-32) as u32,4,0,(rkisp::ISP_IRQ-32) as u32,4]);
    f.strs("interrupt-names",&["mipi_irq","mi_irq","isp_irq"]);
    f.cells("clocks",&[PH_CAM_ISPCLK,PH_CAM_ISPCLK,PH_CAM_ISPCLK]);f.strs("clock-names",&["aclk_isp","hclk_isp","clk_isp"]);
    f.cells("rockchip,grf",&[PH_CAM_GRF]);f.cells("iommus",&[PH_CAM_ISP_MMU]);f.cells("rockchip,iq-feature",&[0x1bfb,0xf7fe_67ff]);
    f.cells("phandle",&[PH_CAM_ISP]);f.end();
    f.begin("rkisp-vir0");f.str("compatible","rockchip,rkisp-vir");f.cells("rockchip,hw",&[PH_CAM_ISP]);
    f.begin("port");f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    f.begin("endpoint@0");f.cells("reg",&[0]);f.cells("remote-endpoint",&[PH_CAM_DPHY_OUT]);f.cells("phandle",&[PH_CAM_ISP_IN]);f.end();
    f.end();f.end();
    f.begin("mpp-srv");f.str("compatible","rockchip,mpp-service");f.cells("rockchip,taskqueue-count",&[6]);f.cells("rockchip,resetgroup-count",&[6]);
    f.cells("phandle",&[PH_MPP_SRV]);f.end();
    f.begin(&format!("iommu@{:x}",rkvenc::MMU));f.str("compatible","rockchip,iommu-v2");
    f.cells("reg",&[0,rkvenc::MMU as u32,0,0x40,0,(rkvenc::MMU+0x40) as u32,0,0x40]);
    f.cells("interrupts",&[0,(rkvenc::MMU_IRQS[0]-32) as u32,4,0,(rkvenc::MMU_IRQS[1]-32) as u32,4]);f.strs("interrupt-names",&["rkvenc_mmu0","rkvenc_mmu1"]);
    f.cells("clocks",&[PH_VENC_CLK,PH_VENC_CLK]);f.strs("clock-names",&["aclk","iface"]);f.empty("rockchip,disable-mmu-reset");f.empty("rockchip,enable-cmd-retry");
    f.cells("#iommu-cells",&[0]);f.cells("phandle",&[PH_VENC_MMU]);f.end();
    f.begin(&format!("rkvenc@{:x}",rkvenc::BASE));f.str("compatible","rockchip,rkv-encoder-v1");reg(f,rkvenc::BASE,0x400);
    f.cells("interrupts",&[0,(rkvenc::IRQ-32) as u32,4]);f.str("interrupt-names","irq_enc");
    f.cells("clocks",&[PH_VENC_CLK,PH_VENC_CLK,PH_VENC_CLK]);f.strs("clock-names",&["aclk_vcodec","hclk_vcodec","clk_core"]);
    f.cells("iommus",&[PH_VENC_MMU]);f.str("node-name","rkvenc");f.cells("rockchip,srv",&[PH_MPP_SRV]);
    f.cells("rockchip,taskqueue-node",&[3]);f.cells("rockchip,resetgroup-node",&[3]);f.end();
}

/// The Microduck's sound (`duck_audio`), as Pollen's face-board DT has it: DMAC1, I2S1 to the
/// RK809's codec (the `rockchip-rk809` multicodecs card), the PDM microphones (`face-mic`), and
/// the RK809 on I2C0 with its codec. The clocks are fixed; the PMIC has no regulators node (the
/// regulators stay as the bootloader left them) and its interrupt is a quiet GIC line. I2S1 runs
/// its transmit and receive clocks separately (no TRCM).
fn duck_audio_nodes(f:&mut Fdt) {
    use crate::duck_audio::*;
    let reg=|f:&mut Fdt,base:u64,size:u64|f.cells("reg",&[0,base as u32,0,size as u32]);
    f.begin("i2s-mclk");f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[MCLK as u32]);f.cells("phandle",&[PH_DUCK_MCLK]);f.end();
    f.begin("rk809-mclk");f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[CODEC_MCLK as u32]);f.cells("phandle",&[PH_DUCK_CODEC_MCLK]);f.end();
    f.begin(&format!("dma-controller@{DMAC1:x}"));f.strs("compatible",&["arm,pl330","arm,primecell"]);reg(f,DMAC1,DMAC_SIZE);
    f.cells("interrupts",&[0,(DMAC1_IRQS[0]-32) as u32,4,0,(DMAC1_IRQS[1]-32) as u32,4]);f.empty("arm,pl330-periph-burst");
    f.cells("clocks",&[2]);f.str("clock-names","apb_pclk");f.cells("#dma-cells",&[1]);f.cells("phandle",&[PH_DUCK_DMAC1]);f.end();
    f.begin(&format!("i2s@{I2S1:x}"));f.str("compatible","rockchip,rk3568-i2s-tdm");reg(f,I2S1,crate::i2s_tdm::SIZE);
    f.cells("interrupts",&[0,(I2S1_IRQ-32) as u32,4]);f.cells("clocks",&[PH_DUCK_MCLK,PH_DUCK_MCLK,2]);f.strs("clock-names",&["mclk_tx","mclk_rx","hclk"]);
    f.cells("dmas",&[PH_DUCK_DMAC1,PERI_I2S1_TX as u32,PH_DUCK_DMAC1,PERI_I2S1_RX as u32]);f.strs("dma-names",&["tx","rx"]);
    // (not Pollen's `rockchip,trcm-sync-tx-only`: in TRCM mode, with no reset controller, the
    // driver starts a transfer by writing the MCLK's CRU gate itself, and here MCLK is a fixed clock)
    f.cells("#sound-dai-cells",&[0]);f.str("sound-name-prefix","I2S1");f.cells("phandle",&[PH_DUCK_I2S1]);f.end();
    f.begin(&format!("pdm@{PDM:x}"));f.str("compatible","rockchip,rk3568-pdm");reg(f,PDM,PDM_SIZE);
    f.cells("interrupts",&[0,(PDM_IRQ-32) as u32,4]);f.cells("clocks",&[PH_DUCK_MCLK,2]);f.strs("clock-names",&["pdm_clk","pdm_hclk"]);
    f.cells("dmas",&[PH_DUCK_DMAC1,PERI_PDM_RX as u32]);f.str("dma-names","rx");f.cells("rockchip,path-map",&[1,0,2,3]);
    f.cells("#sound-dai-cells",&[0]);f.str("sound-name-prefix","PDM");f.cells("phandle",&[PH_DUCK_PDM]);f.end();
    f.begin(&format!("i2c@{I2C0:x}"));f.strs("compatible",&["rockchip,rk3568-i2c","rockchip,rk3399-i2c"]);reg(f,I2C0,0x1000);
    f.cells("clocks",&[2,2]);f.strs("clock-names",&["i2c","pclk"]);f.cells("interrupts",&[0,(I2C0_IRQ-32) as u32,4]);
    f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    f.begin(&format!("pmic@{:x}",peripherals::rk808::RK809_ADDRESS));f.str("compatible","rockchip,rk809");f.cells("reg",&[u32::from(peripherals::rk808::RK809_ADDRESS)]);
    f.cells("interrupt-parent",&[1]);f.cells("interrupts",&[0,(RK809_IRQ-32) as u32,4]);
    f.empty("rockchip,system-power-controller");f.cells("#clock-cells",&[1]);f.strs("clock-output-names",&["rk808-clkout1","rk808-clkout2"]);
    f.cells("pmic-reset-func",&[0]);f.cells("not-save-power-en",&[1]);
    f.begin("codec");f.cells("#sound-dai-cells",&[0]);f.strs("compatible",&["rockchip,rk809-codec","rockchip,rk817-codec"]);
    f.cells("clocks",&[PH_DUCK_CODEC_MCLK]);f.str("clock-names","mclk");f.empty("use-ext-amplifier");f.cells("hp-volume",&[0x14]);f.cells("spk-volume",&[3]);
    f.cells("phandle",&[PH_DUCK_CODEC]);f.end();
    f.end();f.end();
    f.begin("rk809-sound");f.str("compatible","rockchip,multicodecs-card");f.str("rockchip,card-name","rockchip-rk809");
    f.str("rockchip,format","i2s");f.cells("rockchip,mclk-fs",&[256]);f.cells("rockchip,cpu",&[PH_DUCK_I2S1]);f.cells("rockchip,codec",&[PH_DUCK_CODEC]);f.end();
    f.begin("dmic-codec");f.str("compatible","dmic-codec");f.cells("num-channels",&[2]);f.cells("#sound-dai-cells",&[0]);f.cells("phandle",&[PH_DUCK_DMIC]);f.end();
    f.begin("face-mic-sound");f.str("compatible","simple-audio-card");f.str("simple-audio-card,name","face-mic");f.str("simple-audio-card,format","pdm");
    f.begin("simple-audio-card,cpu");f.cells("sound-dai",&[PH_DUCK_PDM]);f.end();
    f.begin("simple-audio-card,codec");f.cells("sound-dai",&[PH_DUCK_DMIC]);f.end();f.end();
}

/// The clusters' OPP tables: the frequencies of mainline's rk3588-opp.dtsi (Linux 6.11+; the
/// A55s up to 1.8 GHz, the A76 pairs up to 2.4 GHz as on the RK3588S2), without voltages (no
/// regulators are modelled). Shared per cluster: one cpufreq policy each, as on the board.
const PH_OPP:[u32;3]=[0x50,0x51,0x52];
fn opp_tables(f:&mut Fdt) {
    const LITTLE:&[u32]=&[408,600,816,1008,1200,1416,1608,1800];
    const BIG:&[u32]=&[408,600,816,1008,1200,1416,1608,1800,2016,2208,2400];
    for (c,mhz) in [LITTLE,BIG,BIG].into_iter().enumerate() {
        f.begin(&format!("opp-table-cluster{c}"));f.str("compatible","operating-points-v2");f.empty("opp-shared");f.cells("phandle",&[PH_OPP[c]]);
        for &m in mhz {
            let hz=m as u64*1_000_000;
            f.begin(&format!("opp-{hz}"));f.cells("opp-hz",&[(hz>>32) as u32,hz as u32]);f.cells("clock-latency-ns",&[40_000]);f.end();
        }
        f.end();
    }
}

/// The SD host (`sdmmc`, DW MSHC) with a card in its slot: the Orange Pi 5's microSD, and the
/// CM5 IO board's (`--sd` on the CM5 boards).
fn sd_node(f:&mut Fdt) {
    f.begin("mmc@fe2c0000");f.strs("compatible",&["rockchip,rk3588-dw-mshc","rockchip,rk3288-dw-mshc"]);
    f.cells("reg",&[0,0xfe2c0000,0,0x4000]);f.cells("interrupts",&[0,203,4]);
    f.cells("clocks",&[2,2]);f.strs("clock-names",&["biu","ciu"]);f.cells("fifo-depth",&[256]);
    f.cells("bus-width",&[4]);f.cells("max-frequency",&[24000000]);f.empty("disable-wp");f.end();
}

/// Phandles of the SCMI and display nodes.
/// A 32-bit `reg` in the 2-cell address and size of the SoC's nodes.
fn reg(f:&mut Fdt,base:u64,size:u64) { f.cells("reg",&[0,base as u32,0,size as u32]); }
const PH_PINCTRL:u32=0x40; const PH_IOC:u32=0x41; const PH_GPIO:[u32;5]=[0x42,0x43,0x44,0x45,0x46]; const PH_SPICLK:u32=0x47; const PH_CAN_CLOCK:u32=0x48;

/// The pin controller and its five GPIO banks, as `rk3588-base.dtsi` has them, on the I/O
/// controller's syscon. No pin groups: the firmware's multiplexing stands (the devices have no
/// `pinctrl-0`). Bus and debounce clocks are the fixed 24 MHz one.
fn pin_nodes(f:&mut Fdt) {
    use crate::grf::{IOC,IOC_SIZE};
    f.begin(&format!("syscon@{IOC:x}"));f.strs("compatible",&["rockchip,rk3588-ioc","syscon"]);reg(f,IOC,IOC_SIZE);f.cells("phandle",&[PH_IOC]);f.end();
    f.begin("pinctrl");f.str("compatible","rockchip,rk3588-pinctrl");f.empty("ranges");f.cells("rockchip,grf",&[PH_IOC]);
    f.cells("#address-cells",&[2]);f.cells("#size-cells",&[2]);f.cells("phandle",&[PH_PINCTRL]);
    for (k,&(base,irq)) in crate::gpio::BANKS.iter().enumerate() {
        f.begin(&format!("gpio@{base:x}"));f.str("compatible","rockchip,gpio-bank");reg(f,base,crate::gpio::SIZE);
        f.cells("interrupts",&[0,(irq-32) as u32,4]);f.cells("clocks",&[2,2]);
        f.empty("gpio-controller");f.cells("gpio-ranges",&[PH_PINCTRL,0,32*k as u32,32]);
        f.empty("interrupt-controller");f.cells("#gpio-cells",&[2]);f.cells("#interrupt-cells",&[2]);f.cells("phandle",&[PH_GPIO[k]]);f.end();
    }
    f.end();
}

/// I2C7 as the motion control board's `mcb-io.dts` enables it: the controller alone, with no
/// device node. The robot's software reads its LSM6DSV IMU through `/dev/i2c-7` (i2c-dev).
fn i2c7_node(f:&mut Fdt) {
    f.begin(&format!("i2c@{:x}",crate::I2C7));f.strs("compatible",&["rockchip,rk3588-i2c","rockchip,rk3399-i2c"]);reg(f,crate::I2C7,crate::i2c::SIZE);
    f.cells("clocks",&[2,2]);f.strs("clock-names",&["i2c","pclk"]);f.cells("interrupts",&[0,(crate::I2C7_IRQ-32) as u32,4]);
    f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);f.cells("clock-frequency",&[400_000]);f.end();
}

/// SPI0, SPI1 and SPI4, the controllers a CM5 carrier wires, with the devices the board put on
/// them. No DMA channels: Linux moves the words itself.
fn spi_nodes(f:&mut Fdt,hw:&Hardware) {
    f.begin("spi-clock");f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[crate::spi::SPICLK_HZ]);f.cells("phandle",&[PH_SPICLK]);f.end();
    // the devices' oscillator (one rate on a board: the MCB's CAN controllers share a 40 MHz one)
    if let Some(hz)=hw.spi.iter().flatten().flatten().find_map(|n|n.clock_hz) {
        f.begin("can-clock");f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[hz]);f.cells("phandle",&[PH_CAN_CLOCK]);f.end();
    }
    for (k,&(base,irq)) in crate::spi::CONTROLLERS.iter().enumerate() {
        f.begin(&format!("spi@{base:x}"));f.strs("compatible",&["rockchip,rk3588-spi","rockchip,rk3066-spi"]);reg(f,base,crate::spi::SIZE);
        f.cells("interrupts",&[0,(irq-32) as u32,4]);f.cells("clocks",&[PH_SPICLK,2]);f.strs("clock-names",&["spiclk","apb_pclk"]);
        f.cells("num-cs",&[crate::spi::CHIP_SELECTS as u32]);f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
        let gpios=hw.spi_cs_gpio[k];
        if gpios.iter().any(Option::is_some) {
            // <&gpioB pin GPIO_ACTIVE_LOW> per chip select; <0> keeps the controller's own
            let cells:Vec<u32>=gpios.iter().flat_map(|g|match g {Some((b,p))=>vec![PH_GPIO[*b],*p,1],None=>vec![0]}).collect();
            f.cells("cs-gpios",&cells);
        }
        for (cs,node) in hw.spi[k].iter().enumerate() {
            let Some(node)=node else {continue};
            f.begin(&format!("{}@{cs}",node.name));f.str("compatible",node.compatible);f.cells("reg",&[cs as u32]);
            f.cells("spi-max-frequency",&[node.max_hz]);
            if let Some((bank,pin))=hw.spi_irq_gpio[k][cs] {
                // IRQ_TYPE_EDGE_FALLING, as mcb-io.dts has it
                f.cells("interrupt-parent",&[PH_GPIO[bank]]);f.cells("interrupts",&[pin,2]);
            }
            if node.clock_hz.is_some() {f.cells("clocks",&[PH_CAN_CLOCK]);}
            f.end();
        }
        f.end();
    }
}

const PH_SCMI_SHMEM:u32=0x30; const PH_SCMI_CLK:u32=0x31; const PH_SCMI_RESET:u32=0x32;
const PH_SYS_GRF:u32=0x33; const PH_VOP_GRF:u32=0x34; const PH_VO1_GRF:u32=0x35; const PH_HDPTX_GRF:u32=0x36; const PH_PMU:u32=0x37;
const PH_HDPTX:u32=0x38; const PH_VOP_PORTS:u32=0x39; const PH_VP0_HDMI0:u32=0x3a; const PH_HDMI0_IN:u32=0x3b; const PH_HDMI0:u32=0x3c;

/// HDMI0 as Linux's rockchipdrm drives it: VOP2's video port 0, the DesignWare HDMI QP
/// transmitter and its Samsung HDPTX PHY, with their GRFs, SCMI clocks and resets. No IOMMU:
/// display buffers come from CMA. (The firmware framebuffer above stays until rockchipdrm
/// takes the display over.)
fn display_nodes(f:&mut Fdt) {
    use crate::grf::*;
    use crate::scmi::{clk,rst};
    let reg=|f:&mut Fdt,base:u64,size:u64|f.cells("reg",&[0,base as u32,0,size as u32]);
    for (name,compat,base,size,ph) in [("syscon","rockchip,rk3588-sys-grf",SYS_GRF,0x1000,PH_SYS_GRF),("syscon","rockchip,rk3588-vop-grf",VOP_GRF,0x2000,PH_VOP_GRF),
        ("syscon","rockchip,rk3588-vo1-grf",VO1_GRF,0x4000,PH_VO1_GRF),("syscon","rockchip,rk3588-hdptxphy-grf",HDPTXPHY0_GRF,0x100,PH_HDPTX_GRF),("power-management","rockchip,rk3588-pmu",PMU,0x400,PH_PMU)] {
        f.begin(&format!("{name}@{base:x}"));f.strs("compatible",&[compat,"syscon"]);reg(f,base,size);f.cells("phandle",&[ph]);f.end();
    }
    f.begin(&format!("phy@{HDPTXPHY0:x}"));f.str("compatible","rockchip,rk3588-hdptx-phy");reg(f,HDPTXPHY0,HDPTXPHY_SIZE);
    f.cells("clocks",&[PH_SCMI_CLK,clk::HDPTX_REF,PH_SCMI_CLK,clk::HDPTX_APB]);f.strs("clock-names",&["ref","apb"]);
    f.cells("resets",&[PH_SCMI_RESET,rst::HDPTX_APB,PH_SCMI_RESET,rst::HDPTX_INIT,PH_SCMI_RESET,rst::HDPTX_CMN,PH_SCMI_RESET,rst::HDPTX_LANE]);
    f.strs("reset-names",&["apb","init","cmn","lane"]);f.cells("rockchip,grf",&[PH_HDPTX_GRF]);
    f.cells("#clock-cells",&[0]);f.cells("#phy-cells",&[0]);f.cells("phandle",&[PH_HDPTX]);f.end();
    {
        use crate::hdmi_qp::*;
        f.begin(&format!("hdmi@{BASE:x}"));f.str("compatible","rockchip,rk3588-dw-hdmi-qp");reg(f,BASE,SIZE);
        f.cells("clocks",&[PH_SCMI_CLK,clk::HDMI0_PCLK,PH_SCMI_CLK,clk::HDMI0_EARC,PH_SCMI_CLK,clk::HDMI0_REF,PH_SCMI_CLK,clk::HDMI0_AUD,PH_SCMI_CLK,clk::HDMI0_HDP,PH_SCMI_CLK,clk::HCLK_VO1]);
        f.strs("clock-names",&["pclk","earc","ref","aud","hdp","hclk_vo1"]);
        let irqs:Vec<u32>=IRQS.iter().flat_map(|&i|[0,(i-32) as u32,4]).collect();
        f.cells("interrupts",&irqs);f.strs("interrupt-names",&["avp","cec","earc","main","hpd"]);
        f.cells("phys",&[PH_HDPTX]);f.cells("resets",&[PH_SCMI_RESET,rst::HDMI0_REF,PH_SCMI_RESET,rst::HDMI0_HDP]);f.strs("reset-names",&["ref","hdp"]);
        f.cells("rockchip,grf",&[PH_SYS_GRF]);f.cells("rockchip,vo-grf",&[PH_VO1_GRF]);f.cells("#sound-dai-cells",&[0]);f.cells("phandle",&[PH_HDMI0]);
        f.begin("ports");f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
        f.begin("port@0");f.cells("reg",&[0]);f.begin("endpoint");f.cells("remote-endpoint",&[PH_VP0_HDMI0]);f.cells("phandle",&[PH_HDMI0_IN]);f.end();f.end();
        f.end();f.end();
    }
    {
        use crate::vop2::*;
        f.begin(&format!("vop@{BASE:x}"));f.str("compatible","rockchip,rk3588-vop");reg(f,BASE,SIZE);f.str("reg-names","vop");
        f.cells("interrupts",&[0,(IRQ-32) as u32,4]);
        f.cells("clocks",&[PH_SCMI_CLK,clk::ACLK_VOP,PH_SCMI_CLK,clk::HCLK_VOP,PH_SCMI_CLK,clk::DCLK_VP0,PH_SCMI_CLK,clk::DCLK_VP1,PH_SCMI_CLK,clk::DCLK_VP2,PH_SCMI_CLK,clk::DCLK_VP3,PH_SCMI_CLK,clk::PCLK_VOP]);
        f.strs("clock-names",&["aclk","hclk","dclk_vp0","dclk_vp1","dclk_vp2","dclk_vp3","pclk_vop"]);
        f.cells("rockchip,grf",&[PH_SYS_GRF]);f.cells("rockchip,vop-grf",&[PH_VOP_GRF]);f.cells("rockchip,vo1-grf",&[PH_VO1_GRF]);f.cells("rockchip,pmu",&[PH_PMU]);
        f.begin("ports");f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);f.cells("phandle",&[PH_VOP_PORTS]);
        f.begin("port@0");f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);f.cells("reg",&[0]);
        // endpoint 2: ROCKCHIP_VOP2_EP_HDMI0
        f.begin("endpoint@2");f.cells("reg",&[2]);f.cells("remote-endpoint",&[PH_HDMI0_IN]);f.cells("phandle",&[PH_VP0_HDMI0]);f.end();
        f.end();f.end();f.end();
    }
    f.begin("display-subsystem");f.str("compatible","rockchip,display-subsystem");f.cells("ports",&[PH_VOP_PORTS]);f.end();
}

/// Phandles of the audio nodes.
const PH_I2S_MCLK:u32=8; const PH_CODEC_MCLK:u32=9;
const PH_DMAC:[u32;2]=[0x20,0x21]; const PH_I2S1:u32=0x22; const PH_I2S5:u32=0x23;
const PH_ES8388:u32=0x24; const PH_HDMI_TX:u32=0x25; const PH_MASTERDAI:u32=0x26;

/// The two sound cards: the ES8388 headphone codec on I2C6 + I2S1 (named and routed as in
/// the board's DT, without the jack-detect GPIO), and HDMI0 audio on I2S5 into the HDMI
/// transmitter's codec (`hdmi`: the display chain is described; without it, a plain I2S
/// transmitter stands in).
fn audio_nodes(f:&mut Fdt,hdmi:bool) {
    use crate::audio::*;
    let reg=|f:&mut Fdt,base:u64,size:u64|f.cells("reg",&[0,base as u32,0,size as u32]);
    f.begin("i2s-mclk");f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[I2S_MCLK as u32]);f.cells("phandle",&[PH_I2S_MCLK]);f.end();
    f.begin("es8388-mclk");f.str("compatible","fixed-clock");f.cells("#clock-cells",&[0]);f.cells("clock-frequency",&[crate::es8388::MCLK as u32]);f.cells("phandle",&[PH_CODEC_MCLK]);f.end();
    for (k,base) in [DMAC0,DMAC2].into_iter().enumerate() {
        f.begin(&format!("dma-controller@{base:x}"));f.strs("compatible",&["arm,pl330","arm,primecell"]);reg(f,base,DMAC_SIZE);
        f.cells("interrupts",&[0,(DMAC_IRQS[k][0]-32) as u32,4,0,(DMAC_IRQS[k][1]-32) as u32,4]);f.empty("arm,pl330-periph-burst");
        f.cells("clocks",&[2]);f.str("clock-names","apb_pclk");f.cells("#dma-cells",&[1]);f.cells("phandle",&[PH_DMAC[k]]);f.end();
    }
    let i2s=|f:&mut Fdt,base:u64,irq:usize,dmas:&[u32],names:&[&str],ph:u32|{
        f.begin(&format!("i2s@{base:x}"));f.str("compatible","rockchip,rk3588-i2s-tdm");reg(f,base,crate::i2s_tdm::SIZE);
        f.cells("interrupts",&[0,(irq-32) as u32,4]);f.cells("clocks",&[PH_I2S_MCLK,PH_I2S_MCLK,2]);f.strs("clock-names",&["mclk_tx","mclk_rx","hclk"]);
        f.cells("dmas",dmas);f.strs("dma-names",names);f.cells("#sound-dai-cells",&[0]);f.cells("phandle",&[ph]);f.end();
    };
    i2s(f,I2S1,I2S1_IRQ,&[PH_DMAC[0],PERI_I2S1_TX as u32,PH_DMAC[0],PERI_I2S1_RX as u32],&["tx","rx"],PH_I2S1);
    i2s(f,I2S5,I2S5_IRQ,&[PH_DMAC[1],PERI_I2S5_TX as u32],&["tx"],PH_I2S5);
    f.begin(&format!("i2c@{I2C6:x}"));f.strs("compatible",&["rockchip,rk3588-i2c","rockchip,rk3399-i2c"]);reg(f,I2C6,0x1000);
    f.cells("clocks",&[2,2]);f.strs("clock-names",&["i2c","pclk"]);f.cells("interrupts",&[0,(I2C6_IRQ-32) as u32,4]);
    f.cells("#address-cells",&[1]);f.cells("#size-cells",&[0]);
    f.begin("audio-codec@10");f.strs("compatible",&["everest,es8388","everest,es8328"]);f.cells("reg",&[crate::es8388::ADDRESS as u32]);
    f.cells("clocks",&[PH_CODEC_MCLK]);f.cells("#sound-dai-cells",&[0]);f.cells("phandle",&[PH_ES8388]);f.end();
    f.end();
    if !hdmi { f.begin("hdmi0-audio-tx");f.str("compatible","linux,spdif-dit");f.cells("#sound-dai-cells",&[0]);f.cells("phandle",&[PH_HDMI_TX]);f.end(); }
    f.begin("analog-sound");f.str("compatible","simple-audio-card");f.str("simple-audio-card,name","rockchip,es8388");
    f.str("simple-audio-card,format","i2s");f.cells("simple-audio-card,bitclock-master",&[PH_MASTERDAI]);f.cells("simple-audio-card,frame-master",&[PH_MASTERDAI]);
    f.strs("simple-audio-card,routing",&["Headphones","LOUT1","Headphones","ROUT1","LINPUT1","Microphone Jack","RINPUT1","Microphone Jack","LINPUT2","Onboard Microphone","RINPUT2","Onboard Microphone"]);
    f.strs("simple-audio-card,widgets",&["Microphone","Microphone Jack","Microphone","Onboard Microphone","Headphone","Headphones"]);
    f.begin("simple-audio-card,cpu");f.cells("sound-dai",&[PH_I2S1]);f.end();
    // the codec runs from its fixed 12.288 MHz MCLK: the 48 kHz family of rates
    f.begin("simple-audio-card,codec");f.cells("sound-dai",&[PH_ES8388]);f.cells("system-clock-frequency",&[crate::es8388::MCLK as u32]);f.cells("phandle",&[PH_MASTERDAI]);f.end();
    f.end();
    f.begin("hdmi0-sound");f.str("compatible","simple-audio-card");f.str("simple-audio-card,name","hdmi0");
    f.str("simple-audio-card,format","i2s");f.cells("simple-audio-card,mclk-fs",&[128]);
    f.begin("simple-audio-card,cpu");f.cells("sound-dai",&[PH_I2S5]);f.end();
    f.begin("simple-audio-card,codec");f.cells("sound-dai",&[if hdmi {PH_HDMI0} else {PH_HDMI_TX}]);f.end();
    f.end();
}

pub fn boot_linux(m:&mut Machine,kernel:&[u8],initrd:Option<&[u8]>,cmdline:&str)->Result<(),String> {
    if kernel.len()<64 || &kernel[56..60]!=b"ARMd" {return Err("expected uncompressed arm64 Linux Image".into());}
    let offset=u64::from_le_bytes(kernel[8..16].try_into().unwrap());
    let size=u64::from_le_bytes(kernel[16..24].try_into().unwrap()).max(kernel.len() as u64);
    let entry=0x20_0000u64.checked_add(offset).ok_or("kernel offset overflow")?;
    if entry.checked_add(size).is_none_or(|end|end>DTB) {return Err("kernel exceeds direct boot layout".into());}
    m.soc.ram[entry as usize..entry as usize+kernel.len()].copy_from_slice(kernel);
    let range=if let Some(data)=initrd {
        let end=INITRD.checked_add(data.len() as u64).ok_or("initrd size overflow")?;
        // below the HDMI framebuffer (no-map) when there is one
        let top=m.soc.display.scanout.map_or(m.soc.ram.len() as u64,|(fb,_)|fb);
        if end>top {return Err(format!("initrd ({} MiB) does not fit below {:#x}; give more --ram-mb",data.len()>>20,top));}
        m.soc.ram[INITRD as usize..end as usize].copy_from_slice(data);Some((INITRD,end))
    }else{None};
    let dt=device_tree_for(m.soc.ram.len() as u64,cmdline,range,&Hardware::of(m));
    if DTB+dt.len() as u64>INITRD {return Err("device tree exceeds boot layout".into());}
    m.soc.ram[DTB as usize..DTB as usize+dt.len()].copy_from_slice(&dt);
    m.dtb=dt;
    crate::scmi::Scmi::init_channel(&mut m.soc.ram);
    let c=m.cpu_mut();
    c.el=1; c.spsel=true; c.daif=0x3c0;c.pc=entry;
    c.x=[0;31];c.x[0]=DTB;c.sys.cpacr_el1=3<<20;
    Ok(())
}

/// Boot `kernel` with a board's own device tree (a `rk3566::Extension` board), whole: the caller
/// has put the command line and memory in it. No initrd.
pub fn boot_linux_with_tree(m:&mut Machine,kernel:&[u8],dtb:Vec<u8>)->Result<(),String> {
    boot_linux(m,kernel,None,"")?;
    if DTB+dtb.len() as u64>INITRD {return Err("device tree exceeds boot layout".into());}
    m.soc.ram[DTB as usize..DTB as usize+dtb.len()].copy_from_slice(&dtb);
    m.dtb=dtb;
    Ok(())
}

/// Boot inputs read by emulated firmware from a GPT/ext4 Armbian image.
pub struct CardBoot {
    pub kernel: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub cmdline: String,
    pub notes: Vec<String>,
}

/// Implements the relevant Armbian `boot.cmd` inputs. The emulator generates its
/// reduced DT; neither U-Boot nor DT overlays execute here.
pub fn read_card(disk: &mut dyn emu_core::disk::Disk) -> Result<CardBoot, String> {
    read_card_for(disk, BoardModel::OrangePi5, false)
}
/// The Microduck's eMMC image (`microduck_yocto`): what its U-Boot `bootcmd` does for RAUC slot
/// `slot` ('A' or 'B'): `/boot/Image` from the partition labelled `rootfs_a`/`rootfs_b`, booted with
/// `root=PARTLABEL=rootfs_a rauc.slot=A` and the DT's own `ro rootwait`. The DT is the emulator's,
/// not the image's `/boot/microduck.dtb` (whose console, Rockchip's FIQ debugger, is not here).
pub fn read_rauc_slot(disk: &mut dyn emu_core::disk::Disk, slot: char) -> Result<CardBoot, String> {
    use emu_core::ext4::Ext4;
    let slot=slot.to_ascii_uppercase();
    if !matches!(slot,'A'|'B') {return Err(format!("RAUC slot {slot}: A or B"));}
    let label=format!("rootfs_{}",slot.to_ascii_lowercase());
    emu_core::gpt::partitions(disk)?;   // a valid GPT, checked
    let first_lba=gpt_named(disk,&label).ok_or_else(||format!("no GPT partition labelled {label}"))?;
    let mut fs=Ext4::open(disk,first_lba)?;
    if !fs.exists("/boot/Image") {return Err(format!("{label} has no /boot/Image"));}
    let mut notes=vec![format!("RAUC slot {slot}: {label} at LBA {first_lba}; /boot/Image")];
    if fs.needs_recovery {notes.push("ext4 journal needs recovery; firmware does not replay it".to_string());}
    let kernel=fs.read_file("/boot/Image")?;
    let cmdline=format!("root=PARTLABEL={label} rauc.slot={slot} ro rootwait {}",console_args(BoardModel::Microduck,true));
    Ok(CardBoot{kernel,initrd:None,cmdline,notes})
}

/// The first LBA of the GPT partition named `name` (UTF-16LE names in the entry array).
fn gpt_named(disk: &mut dyn emu_core::disk::Disk, name: &str) -> Option<u64> {
    let mut h=[0u8;512];
    disk.read(1,&mut h);
    let entries=u64::from_le_bytes(h[72..80].try_into().ok()?);
    let count=u32::from_le_bytes(h[80..84].try_into().ok()?) as u64;
    let size=u32::from_le_bytes(h[84..88].try_into().ok()?) as u64;
    if !(128..=512).contains(&size) || count>1024 {return None;}
    let mut sector=[0u8;512];
    for i in 0..count {
        let (lba,off)=(entries+i*size/512,(i*size%512) as usize);
        disk.read(lba,&mut sector);
        let e=&sector[off..off+size as usize];
        if e[..16].iter().all(|&b|b==0) {continue;}
        let units:Vec<u16>=e[56..128].chunks(2).map(|c|u16::from_le_bytes([c[0],c[1]])).take_while(|&u|u!=0).collect();
        if String::from_utf16_lossy(&units)==name {return Some(u64::from_le_bytes(e[32..40].try_into().ok()?));}
    }
    None
}

/// `read_card` for a board: the console and early console are its (`uart2_bus`: the RK3566's
/// UART2 is the servo bus, so the console is UART3).
pub fn read_card_for(disk: &mut dyn emu_core::disk::Disk, board: BoardModel, uart2_bus: bool) -> Result<CardBoot, String> {
    use emu_core::ext4::Ext4;
    let parts=emu_core::gpt::partitions(disk)?;
    for part in parts {
        let Ok(mut fs)=Ext4::open(disk,part.first_lba) else {continue};
        for prefix in ["/boot/", "/"] {
            if !fs.exists(&format!("{prefix}Image")) {continue;}
            let mut notes=Vec::new();
            if fs.needs_recovery {notes.push("ext4 journal needs recovery; firmware does not replay it".to_string());}
            let env_path=format!("{prefix}armbianEnv.txt");
            let env_bytes=if fs.exists(&env_path){fs.read_file(&env_path)?}else{Vec::new()};
            let env_text=std::str::from_utf8(&env_bytes).map_err(|_|"armbianEnv.txt is not UTF-8")?;
            let mut env=std::collections::HashMap::new();
            for line in env_text.lines() {
                let line=line.trim();if line.is_empty()||line.starts_with('#'){continue;}
                if let Some((k,v))=line.split_once('='){env.insert(k.trim(),v.trim());}
            }
            let get=|key:&str,default:&str|env.get(key).copied().unwrap_or(default).to_string();
            if ["overlays","user_overlays"].iter().any(|k|env.get(k).is_some_and(|v|!v.is_empty())) {
                notes.push("device-tree overlays are not applied".into());
            }
            let kernel=fs.read_file(&format!("{prefix}Image"))?;
            let init_path=format!("{prefix}uInitrd");
            let initrd=if fs.exists(&init_path) {
                let data=fs.read_file(&init_path)?;
                if data.len()<64 || data[..4]!=[0x27,0x05,0x19,0x56] {return Err("uInitrd has no U-Boot legacy header".into());}
                let len=u32::from_be_bytes(data[12..16].try_into().unwrap()) as usize;
                let end=64usize.checked_add(len).filter(|&v|v<=data.len()).ok_or("truncated uInitrd")?;
                Some(data[64..end].to_vec())
            }else{None};
            let root_default=format!("UUID={}",fs.uuid_string());
            let cmdline=format!("root={} rootwait rootfstype={} {} loglevel={} {} {}",
                get("rootdev",&root_default),get("rootfstype","ext4"),console_args(board,uart2_bus),get("verbosity","1"),get("extraargs",""),get("extraboardargs",""));
            notes.push(format!("GPT partition {} at LBA {}; {}Image",part.number,part.first_lba,prefix));
            return Ok(CardBoot{kernel,initrd,cmdline,notes});
        }
    }
    Err("no GPT ext4 partition containing Image in /boot or /".into())
}
