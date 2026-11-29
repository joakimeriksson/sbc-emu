//! A minimal Tegra234 device tree for direct Linux boot.
use crate::{
    AFFINITIES, GICD, GICD_SIZE, GICR, GICR_SIZE, Machine, RAM_BASE, UART, UART_SIZE, UART_SPI,
    UARTA, UARTA_SPI,
};
use emu_core::{arm64_image::kernel_image, fdt::Fdt};

const KERNEL_REGION: u64 = 0x0020_0000;
const DTB_OFFSET: u64 = 0x0800_0000;
const INITRD_OFFSET: u64 = 0x0820_0000;
pub const DEFAULT_CMDLINE: &str =
    "earlycon=pl011,mmio32,0x031d0000 console=ttyAMA0,115200 rdinit=/init";

fn address(value: u64) -> [u32; 2] {
    [(value >> 32) as u32, value as u32]
}

fn range(base: u64, bytes: u64) -> [u32; 4] {
    let [base_hi, base_lo] = address(base);
    let [size_hi, size_lo] = address(bytes);
    [base_hi, base_lo, size_hi, size_lo]
}

fn device_tree(machine: &Machine, cmdline: &str, initrd: Option<(u64, u64)>) -> Vec<u8> {
    let ram_bytes = machine.soc.ram.len() as u64;
    let cores = machine.cpus.len();
    let high_speed_uart = machine.soc.uarta.high_speed();
    let bpmp = machine.soc.firmware.is_some();
    let mut dt = Fdt::default();
    dt.begin("");
    dt.str("model", "Jetson Orin Nano 4GB (sbc-emu direct boot)");
    dt.strs("compatible", &["nvidia,p3767-0004", "nvidia,tegra234"]);
    dt.cells("#address-cells", &[2]);
    dt.cells("#size-cells", &[2]);
    dt.cells("interrupt-parent", &[1]);

    dt.begin("aliases");
    dt.str("serial0", "/serial@31d0000");
    dt.str("serial1", "/serial@3100000");
    if bpmp {
        // the INA3221's bus is i2c-1, as on the module ("1-0040")
        dt.str("i2c1", "/bus@0/i2c@c240000");
    }
    dt.end();

    dt.begin("chosen");
    dt.str("bootargs", cmdline);
    dt.str("stdout-path", "serial0:115200n8");
    if let Some((start, end)) = initrd {
        dt.cells("linux,initrd-start", &address(start));
        dt.cells("linux,initrd-end", &address(end));
    }
    if let Some((width, height)) = machine.display_size() {
        dt.cells("#address-cells", &[2]);
        dt.cells("#size-cells", &[2]);
        dt.empty("ranges");
        dt.begin(&format!("framebuffer@{:x}", crate::FRAMEBUFFER));
        dt.str("compatible", "simple-framebuffer");
        dt.cells(
            "reg",
            &range(crate::FRAMEBUFFER, u64::from(width * height * 4)),
        );
        dt.cells("width", &[width]);
        dt.cells("height", &[height]);
        dt.cells("stride", &[width * 4]);
        dt.str("format", "x8r8g8b8");
        dt.end();
    }
    dt.end();

    dt.begin("memory@80000000");
    dt.str("device_type", "memory");
    dt.cells("reg", &range(RAM_BASE, ram_bytes));
    dt.end();

    if machine.display_size().is_some() {
        dt.begin("reserved-memory");
        dt.cells("#address-cells", &[2]);
        dt.cells("#size-cells", &[2]);
        dt.empty("ranges");
        dt.begin(&format!("framebuffer@{:x}", crate::FRAMEBUFFER));
        dt.cells(
            "reg",
            &range(crate::FRAMEBUFFER, crate::FRAMEBUFFER_RESERVATION),
        );
        dt.empty("no-map");
        dt.end();
        dt.end();
    }

    dt.begin("cpus");
    dt.cells("#address-cells", &[1]);
    dt.cells("#size-cells", &[0]);
    for (core, affinity) in AFFINITIES[..cores].iter().enumerate() {
        dt.begin(&format!("cpu@{affinity:x}"));
        dt.str("device_type", "cpu");
        dt.str("compatible", "arm,cortex-a78ae");
        dt.cells("reg", &[*affinity as u32]);
        dt.cells("phandle", &[10 + core as u32]);
        dt.str("enable-method", "psci");
        dt.end();
    }
    dt.begin("cpu-map");
    for (cluster, members) in [0..cores.min(4), 4..cores].iter().enumerate() {
        if members.is_empty() {
            continue;
        }
        dt.begin(&format!("cluster{cluster}"));
        for (index, core) in members.clone().enumerate() {
            dt.begin(&format!("core{index}"));
            dt.cells("cpu", &[10 + core as u32]);
            dt.end();
        }
        dt.end();
    }
    dt.end();
    dt.end();

    dt.begin("psci");
    dt.str("compatible", "arm,psci-1.0");
    dt.str("method", "smc");
    dt.end();

    dt.begin("interrupt-controller@f400000");
    dt.str("compatible", "arm,gic-v3");
    dt.cells("phandle", &[1]);
    dt.cells("#interrupt-cells", &[3]);
    dt.cells("#redistributor-regions", &[1]);
    dt.empty("interrupt-controller");
    dt.cells(
        "reg",
        &[range(GICD, GICD_SIZE), range(GICR, GICR_SIZE)].concat(),
    );
    dt.end();

    dt.begin("timer");
    dt.str("compatible", "arm,armv8-timer");
    // Tegra234's secure physical, non-secure physical, virtual and hypervisor PPIs.
    dt.cells("interrupts", &[1, 13, 8, 1, 14, 8, 1, 11, 8, 1, 10, 8]);
    dt.empty("always-on");
    dt.end();

    dt.begin("serial@31d0000");
    dt.str("compatible", "arm,sbsa-uart");
    dt.cells("reg", &range(UART, UART_SIZE));
    dt.cells("interrupts", &[0, UART_SPI, 4]);
    dt.cells("current-speed", &[115200]);
    dt.end();

    dt.begin("misc@100000");
    dt.str("compatible", "nvidia,tegra234-misc");
    dt.cells(
        "reg",
        &[
            0,
            crate::APB_MISC as u32,
            0,
            0xf000,
            0,
            crate::APB_STRAPS as u32,
            0,
            0x1000,
        ],
    );
    dt.end();

    hsp_top0_node(&mut dt);
    tcu_nodes(&mut dt);
    if bpmp {
        bpmp_nodes(&mut dt);
        power_nodes(&mut dt);
    }
    if machine.soc.fuse_node() {
        dt.begin("fuse@3810000");
        dt.str("compatible", "nvidia,tegra234-efuse");
        dt.cells("reg", &range(crate::EFUSE, crate::EFUSE_SIZE));
        dt.cells("clocks", &[BPMP_HANDLE, crate::bpmp::CLK_FUSE]);
        dt.str("clock-names", "fuse");
        dt.end();
    }
    if machine.usb_device_enabled() {
        usb_device_nodes(&mut dt);
    }
    if machine.soc.gpu_node {
        dt.begin("tegra-carveouts");
        dt.str("compatible", "nvidia,carveouts-t19x");
        dt.end();
        host1x_node(&mut dt);
        gpu_node(&mut dt);
    }
    if high_speed_uart && !bpmp {
        dt.begin("uarta-clock-parent");
        dt.str("compatible", "fixed-clock");
        dt.cells("#clock-cells", &[0]);
        dt.cells("phandle", &[4]);
        dt.cells("clock-frequency", &[crate::uart::CLOCK_HZ]);
        dt.end();

        // serial-tegra computes its termios baud bounds from the parent.
        dt.begin("uarta-clock");
        dt.str("compatible", "fixed-factor-clock");
        dt.cells("#clock-cells", &[0]);
        dt.cells("phandle", &[2]);
        dt.cells("clocks", &[4]);
        dt.cells("clock-mult", &[1]);
        dt.cells("clock-div", &[1]);
        dt.end();

        dt.begin("reset-controller@70000000");
        dt.str("compatible", "snps,dw-high-reset");
        dt.cells("reg", &range(crate::uart::FIXTURE_RESET, 4));
        dt.cells("#reset-cells", &[1]);
        dt.cells("phandle", &[3]);
        dt.end();
    }

    if machine.usb_enabled() {
        dt.begin("usb@3610000");
        dt.str("compatible", "generic-xhci");
        dt.cells("reg", &range(crate::XHCI, crate::XHCI_SIZE));
        dt.cells("interrupts", &[0, crate::XHCI_SPI, 4]);
        dt.empty("dma-coherent");
        dt.end();
    }

    if machine.wifi_enabled() {
        pcie_nodes(&mut dt, &crate::pcie::C1);
    }
    if machine.ethernet_enabled() {
        pcie_nodes(&mut dt, &crate::pcie::C8);
    }

    dt.begin("serial@3100000");
    dt.cells("reg", &range(UARTA, UART_SIZE));
    dt.cells("interrupts", &[0, UARTA_SPI, 4]);
    if high_speed_uart {
        dt.str("compatible", "nvidia,tegra194-hsuart");
        if bpmp {
            dt.cells("clocks", &[BPMP_HANDLE, crate::bpmp::CLK_UARTA]);
            dt.cells("resets", &[BPMP_HANDLE, crate::bpmp::RESET_UARTA]);
        } else {
            dt.cells("clocks", &[2]);
            dt.cells("resets", &[3, 0]);
        }
        dt.str("reset-names", "serial");
    } else {
        dt.strs(
            "compatible",
            &["nvidia,tegra234-uart", "nvidia,tegra20-uart"],
        );
        dt.cells("clock-frequency", &[crate::uart::CLOCK_HZ]);
    }
    dt.end();

    dt.end();
    dt.finish()
}

const HSP_HANDLE: u32 = 20;
const TX_HANDLE: u32 = 21;
const RX_HANDLE: u32 = 22;
const BPMP_HANDLE: u32 = 23;

const AON_HSP_HANDLE: u32 = 60;

/// HSP TOP0: its doorbells (the BPMP's, with `--bpmp on`) and shared mailboxes (the TCU's
/// receive side), with NVIDIA's interrupt wiring.
fn hsp_top0_node(dt: &mut Fdt) {
    use crate::{hsp, tcu};
    dt.begin("mailbox@3c00000");
    dt.strs(
        "compatible",
        &["nvidia,tegra234-hsp", "nvidia,tegra194-hsp"],
    );
    dt.cells("reg", &range(hsp::BASE, hsp::SIZE));
    let spis: Vec<u32> = std::iter::once(hsp::SPI).chain(tcu::TOP0_SHARED_SPIS).collect();
    dt.cells("interrupts", &spis.iter().flat_map(|&spi| [0, spi, 4]).collect::<Vec<_>>());
    let names: Vec<String> = std::iter::once("doorbell".to_string())
        .chain((0..tcu::TOP0_SHARED_SPIS.len()).map(|i| format!("shared{i}")))
        .collect();
    dt.strs("interrupt-names", &names.iter().map(String::as_str).collect::<Vec<_>>());
    dt.cells("#mbox-cells", &[2]);
    dt.cells("phandle", &[HSP_HANDLE]);
    dt.end();
}

/// The AON HSP and the Tegra Combined UART (`ttyTCU0`) as NVIDIA's device tree has them:
/// receive on TOP0 shared mailbox 0, transmit on AON shared mailbox 1.
fn tcu_nodes(dt: &mut Fdt) {
    use crate::tcu;
    const SHARED_MAILBOX: u32 = 1; // TEGRA_HSP_MBOX_TYPE_SM
    const TX: u32 = 1 << 31; // TEGRA_HSP_SM_FLAG_TX
    dt.begin("mailbox@c150000");
    dt.strs(
        "compatible",
        &["nvidia,tegra234-hsp", "nvidia,tegra194-hsp"],
    );
    dt.cells("reg", &range(tcu::AON_BASE, tcu::AON_SIZE));
    dt.cells(
        "interrupts",
        &tcu::AON_SHARED_SPIS.map(|spi| [0, spi, 4]).concat(),
    );
    dt.strs("interrupt-names", &["shared1", "shared2", "shared3", "shared4"]);
    dt.cells("#mbox-cells", &[2]);
    dt.cells("phandle", &[AON_HSP_HANDLE]);
    dt.end();

    dt.begin("tcu");
    dt.strs("compatible", &["nvidia,tegra234-tcu", "nvidia,tegra194-tcu"]);
    dt.cells(
        "mboxes",
        &[
            HSP_HANDLE,
            SHARED_MAILBOX,
            tcu::RX_MAILBOX,
            AON_HSP_HANDLE,
            SHARED_MAILBOX,
            TX | tcu::TX_MAILBOX,
        ],
    );
    dt.strs("mbox-names", &["rx", "tx"]);
    dt.end();
}

/// Whether the console (the last `console=` naming a serial port) is the TCU.
pub fn console_is_tcu(cmdline: &str) -> bool {
    cmdline
        .split_whitespace()
        .filter_map(|arg| arg.strip_prefix("console="))
        .filter(|name| name.starts_with("ttyTCU") || name.starts_with("ttyAMA"))
        .last()
        .is_some_and(|name| name.starts_with("ttyTCU"))
}

fn bpmp_nodes(dt: &mut Fdt) {
    use crate::{bpmp, hsp};
    dt.begin("sram@40000000");
    dt.strs("compatible", &["nvidia,tegra234-sysram", "mmio-sram"]);
    dt.cells("reg", &range(bpmp::SRAM, bpmp::SRAM_SIZE));
    dt.cells("#address-cells", &[1]);
    dt.cells("#size-cells", &[1]);
    dt.cells("ranges", &[0, 0, bpmp::SRAM as u32, bpmp::SRAM_SIZE as u32]);
    dt.empty("no-memory-wc");
    for (offset, handle, name) in [
        (bpmp::TX_POOL, TX_HANDLE, "cpu-bpmp-tx"),
        (bpmp::RX_POOL, RX_HANDLE, "cpu-bpmp-rx"),
    ] {
        dt.begin(&format!("sram@{offset:x}"));
        dt.cells("reg", &[offset as u32, bpmp::POOL_SIZE as u32]);
        dt.str("label", name);
        dt.empty("pool");
        dt.cells("phandle", &[handle]);
        dt.end();
    }
    dt.end();

    dt.begin("bpmp");
    dt.strs(
        "compatible",
        &["nvidia,tegra234-bpmp", "nvidia,tegra186-bpmp"],
    );
    dt.cells("mboxes", &[HSP_HANDLE, 0, hsp::BPMP_MASTER]);
    dt.cells("shmem", &[TX_HANDLE, RX_HANDLE]);
    dt.cells("#clock-cells", &[1]);
    dt.cells("#reset-cells", &[1]);
    dt.cells("#power-domain-cells", &[1]);
    dt.cells("phandle", &[BPMP_HANDLE]);
    // the firmware's temperature sensors (tegra-bpmp-thermal)
    dt.begin("thermal");
    dt.str("compatible", "nvidia,tegra186-bpmp-thermal");
    dt.cells("#thermal-sensor-cells", &[1]);
    dt.cells("phandle", &[BPMP_THERMAL_HANDLE]);
    dt.end();
    dt.end();
}

const BPMP_THERMAL_HANDLE: u32 = 30;
const PWM3_HANDLE: u32 = 31;
const FAN_HANDLE: u32 = 32;
const TJ_ACTIVE_HANDLES: [u32; 3] = [33, 34, 35];

/// The thermal, power, fan and CPU-frequency hardware (`power.rs`), as NVIDIA's device tree
/// for the module (tegra234-p3768-0000+p3767-0004) has it: the I²C bus, PWM, tachometer and
/// CPU complex in `bus@0` (L4T's libjetsonpower finds the tachometer at
/// `/sys/devices/platform/bus@0/39c0000.tachometer`), the fan at `/sys/devices/platform/pwm-fan`,
/// and the BPMP's thermal zones. Left out: the I²C controller's GPC DMA (it falls back to PIO),
/// the CPU OPP tables and interconnects (cpufreq uses the BPMP's table and does not scale the
/// EMC with the CPUs), and the passive trips' cooling maps (CPU and GPU throttling).
fn power_nodes(dt: &mut Fdt) {
    use crate::{bpmp, ccplex, fan, power};

    dt.begin("bus@0");
    dt.str("compatible", "simple-bus");
    dt.cells("#address-cells", &[2]);
    dt.cells("#size-cells", &[2]);
    dt.empty("ranges");

    dt.begin(&format!("pwm@{:x}", fan::PWM_BASE));
    dt.strs("compatible", &["nvidia,tegra234-pwm", "nvidia,tegra194-pwm"]);
    dt.cells("reg", &range(fan::PWM_BASE, fan::PWM_SIZE));
    dt.cells("clocks", &[BPMP_HANDLE, bpmp::CLK_PWM3]);
    dt.cells("resets", &[BPMP_HANDLE, bpmp::RESET_PWM3]);
    dt.str("reset-names", "pwm");
    dt.cells("#pwm-cells", &[2]);
    dt.cells("phandle", &[PWM3_HANDLE]);
    dt.end();

    dt.begin(&format!("tachometer@{:x}", fan::TACH_BASE));
    dt.str("compatible", "nvidia,pwm-tegra234-tachometer");
    dt.cells("reg", &range(fan::TACH_BASE, fan::TACH_SIZE));
    dt.cells("#pwm-cells", &[2]);
    dt.cells("clocks", &[BPMP_HANDLE, bpmp::CLK_TACH0]);
    dt.str("clock-names", "tach");
    dt.cells("resets", &[BPMP_HANDLE, bpmp::RESET_TACH0]);
    dt.str("reset-names", "tach");
    dt.cells("pulse-per-rev", &[fan::PULSES_PER_REV]);
    dt.cells("capture-window-length", &[2]);
    dt.empty("disable-clk-gate");
    dt.cells("upper-threshold", &[0xfffff]);
    dt.cells("lower-threshold", &[0]);
    dt.end();

    dt.begin(&format!("i2c@{:x}", power::I2C2));
    dt.str("compatible", "nvidia,tegra194-i2c");
    dt.cells("reg", &range(power::I2C2, peripherals::tegra_i2c::SIZE));
    dt.cells("interrupts", &[0, power::I2C2_SPI, 4]);
    dt.cells("#address-cells", &[1]);
    dt.cells("#size-cells", &[0]);
    dt.cells("clock-frequency", &[100_000]);
    dt.cells(
        "clocks",
        &[BPMP_HANDLE, bpmp::CLK_I2C2, BPMP_HANDLE, bpmp::CLK_PLLP_OUT0],
    );
    dt.strs("clock-names", &["div-clk", "parent"]);
    dt.cells("resets", &[BPMP_HANDLE, bpmp::RESET_I2C2]);
    dt.str("reset-names", "i2c");
    dt.begin(&format!("ina3221@{:x}", power::INA3221_ADDRESS));
    dt.str("compatible", "ti,ina3221");
    dt.cells("reg", &[u32::from(power::INA3221_ADDRESS)]);
    dt.cells("#address-cells", &[1]);
    dt.cells("#size-cells", &[0]);
    for (ch, label) in ["VDD_IN", "VDD_CPU_GPU_CV", "VDD_SOC"].iter().enumerate() {
        dt.begin(&format!("channel@{ch}"));
        dt.cells("reg", &[ch as u32]);
        dt.str("label", label);
        dt.cells("shunt-resistor-micro-ohms", &[power::SHUNT_UOHM]);
        dt.end();
    }
    dt.end();
    dt.end();

    dt.begin(&format!("ccplex@{:x}", ccplex::BASE));
    dt.str("compatible", "nvidia,tegra234-ccplex-cluster");
    dt.cells("reg", &range(ccplex::BASE, ccplex::SIZE));
    dt.cells("nvidia,bpmp", &[BPMP_HANDLE]);
    dt.end();
    dt.end();

    dt.begin("pwm-fan");
    dt.str("compatible", "pwm-fan");
    // 22 kHz
    dt.cells("pwms", &[PWM3_HANDLE, 0, 45334]);
    dt.cells("#cooling-cells", &[2]);
    dt.cells("cooling-levels", &[0, 88, 187, 255]);
    dt.cells("phandle", &[FAN_HANDLE]);
    dt.end();

    // nvpmodel's EMC cap (/sys/kernel/nvpmodel_clk_cap/emc)
    dt.begin("nvpmodel");
    dt.str("compatible", "nvidia,nvpmodel");
    dt.cells("nvidia,bpmp", &[BPMP_HANDLE]);
    dt.cells("clocks", &[BPMP_HANDLE, bpmp::CLK_EMC]);
    dt.str("clock-names", "emc");
    dt.end();

    dt.begin("thermal-zones");
    for (index, zone) in ["cpu", "gpu", "cv0", "cv1", "cv2", "soc0", "soc1", "soc2", "tj"]
        .iter()
        .enumerate()
    {
        dt.begin(&format!("{zone}-thermal"));
        dt.cells("thermal-sensors", &[BPMP_THERMAL_HANDLE, index as u32]);
        dt.cells("polling-delay", &[1000]);
        dt.cells("polling-delay-passive", &[1000]);
        dt.begin("trips");
        let trip = |dt: &mut Fdt, name: &str, temp: u32, hyst: u32, kind: &str, handle: Option<u32>| {
            dt.begin(name);
            dt.cells("temperature", &[temp]);
            dt.cells("hysteresis", &[hyst]);
            dt.str("type", kind);
            if let Some(handle) = handle {
                dt.cells("phandle", &[handle]);
            }
            dt.end();
        };
        if *zone == "tj" {
            // the fan's steps
            for (step, temp) in [35_000, 74_000, 95_000].into_iter().enumerate() {
                trip(dt, &format!("active-{step}"), temp, 4000, "active", Some(TJ_ACTIVE_HANDLES[step]));
            }
            trip(dt, "tj-sw-shutdown", 104_500, 0, "critical", None);
        } else {
            trip(dt, &format!("{zone}-sw-slowdown"), 99_000, 0, "passive", None);
            trip(dt, &format!("{zone}-sw-shutdown"), 104_500, 0, "critical", None);
            trip(dt, "hot-surface", 70_000, 8000, "passive", None);
        }
        dt.end();
        if *zone == "tj" {
            dt.begin("cooling-maps");
            for (step, handle) in TJ_ACTIVE_HANDLES.iter().enumerate() {
                dt.begin(&format!("map-active-{step}"));
                dt.cells("cooling-device", &[FAN_HANDLE, step as u32, step as u32 + 1]);
                dt.cells("trip", &[*handle]);
                dt.end();
            }
            dt.end();
        }
        dt.end();
    }
    dt.end();
}

/// The phandle of a P2U PHY brick (made from its address).
fn p2u_handle(base: u64) -> u32 {
    0x1_0000 + (base >> 16) as u32
}

/// A PCIe controller and its lanes' P2U PHYs, as in the Orin Nano's own device tree
/// (`tegra234-p3768-0000+p3767-0004-nv.dtb`) less the SMMU (`iommu-map`), the memory
/// interconnects, the ECAM region and the regulators (dummies stand in).
fn pcie_nodes(dt: &mut Fdt, inst: &crate::pcie::Instance) {
    use crate::pcie;
    for &base in inst.p2u {
        dt.begin(&format!("phy@{base:x}"));
        dt.str("compatible", "nvidia,tegra234-p2u");
        dt.cells("reg", &range(base, pcie::P2U_SIZE));
        dt.str("reg-names", "ctl");
        dt.cells("#phy-cells", &[0]);
        dt.cells("phandle", &[p2u_handle(base)]);
        dt.end();
    }

    dt.begin(&format!("pcie@{:x}", inst.appl));
    dt.str("compatible", "nvidia,tegra234-pcie");
    dt.cells("power-domains", &[BPMP_HANDLE, inst.power_domain]);
    dt.cells(
        "reg",
        &[
            range(inst.appl, pcie::APPL_SIZE),
            range(inst.config, pcie::CONFIG_SIZE),
            range(inst.atu_dma, pcie::ATU_DMA_SIZE),
            range(inst.dbi, pcie::DBI_SIZE),
        ]
        .concat(),
    );
    dt.strs("reg-names", &["appl", "config", "atu_dma", "dbi"]);
    dt.cells("#address-cells", &[3]);
    dt.cells("#size-cells", &[2]);
    dt.str("device_type", "pci");
    dt.cells("num-lanes", &[inst.lanes]);
    dt.cells("num-viewport", &[8]);
    dt.cells("linux,pci-domain", &[inst.domain]);
    dt.cells("clocks", &[BPMP_HANDLE, inst.clock]);
    dt.str("clock-names", "core");
    dt.cells("resets", &[BPMP_HANDLE, inst.apb_reset, BPMP_HANDLE, inst.core_reset]);
    dt.strs("reset-names", &["apb", "core"]);
    dt.cells("interrupts", &[0, inst.intr_spi, 4, 0, inst.msi_spi, 4]);
    dt.strs("interrupt-names", &["intr", "msi"]);
    dt.cells("#interrupt-cells", &[1]);
    dt.cells("interrupt-map-mask", &[0, 0, 0, 0]);
    dt.cells("interrupt-map", &[0, 0, 0, 0, 1, 0, inst.intr_spi, 4]);
    dt.cells("nvidia,bpmp", &[BPMP_HANDLE, inst.controller]);
    dt.cells("nvidia,aspm-cmrt-us", &[60]);
    dt.cells("nvidia,aspm-pwr-on-t-us", &[20]);
    dt.cells("nvidia,aspm-l0s-entrance-latency-us", &[3]);
    dt.cells("bus-range", &[0, 0xff]);
    let [pref_hi, pref_lo] = address(inst.pref);
    let [pref_size_hi, pref_size_lo] = address(inst.pref_size);
    let [mem_hi, mem_lo] = address(inst.mem);
    dt.cells(
        "ranges",
        &[
            0x4300_0000, pref_hi, pref_lo, pref_hi, pref_lo, pref_size_hi, pref_size_lo,
            0x0200_0000, 0, pcie::MEM_BUS as u32, mem_hi, mem_lo, 0, pcie::MEM_SIZE as u32,
            0x0100_0000, 0, inst.io as u32, 0, inst.io as u32, 0, pcie::IO_SIZE as u32,
        ],
    );
    dt.empty("dma-coherent");
    let phys: Vec<u32> = inst.p2u.iter().map(|&b| p2u_handle(b)).collect();
    dt.cells("phys", &phys);
    let names: Vec<String> = (0..inst.p2u.len()).map(|k| format!("p2u-{k}")).collect();
    dt.strs("phy-names", &names.iter().map(String::as_str).collect::<Vec<_>>());
    dt.end();
}

const PADCTL_HANDLE: u32 = 0x80;
const USB2_0_HANDLE: u32 = 0x81;

/// The USB-C device-mode port as on the Orin Nano's own device tree (`padctl@3520000`,
/// `usb@3550000`), with three differences: port usb2-0 starts in the device role
/// (`role-switch-default-mode`) instead of following the Type-C controller (an FUSB301 on I²C,
/// not modelled: the PC is always plugged in), the controller has no USB3 PHY (the link is high
/// speed), and there is no IOMMU or interconnect.
fn usb_device_nodes(dt: &mut Fdt) {
    use crate::{bpmp, xudc};
    dt.begin("padctl@3520000");
    dt.str("compatible", "nvidia,tegra234-xusb-padctl");
    dt.cells("reg", &[range(xudc::PADCTL, xudc::PADCTL_SIZE), range(xudc::PADCTL_AO, xudc::PADCTL_AO_SIZE)].concat());
    dt.strs("reg-names", &["padctl", "ao"]);
    dt.cells("interrupts", &[0, xudc::PADCTL_SPI, 4]);
    dt.cells("resets", &[BPMP_HANDLE, bpmp::RESET_XUSB_PADCTL]);
    dt.str("reset-names", "padctl");
    dt.cells("phandle", &[PADCTL_HANDLE]);
    dt.begin("pads");
    dt.begin("usb2");
    dt.cells("clocks", &[BPMP_HANDLE, bpmp::CLK_USB2_TRK]);
    dt.str("clock-names", "trk");
    dt.begin("lanes");
    dt.begin("usb2-0");
    dt.str("nvidia,function", "xusb");
    dt.cells("#phy-cells", &[0]);
    dt.cells("phandle", &[USB2_0_HANDLE]);
    dt.end();
    dt.end();
    dt.end();
    dt.end();
    dt.begin("ports");
    dt.begin("usb2-0");
    dt.str("mode", "otg");
    dt.empty("usb-role-switch");
    dt.str("role-switch-default-mode", "peripheral");
    dt.end();
    dt.end();
    dt.end();

    dt.begin("usb@3550000");
    dt.str("compatible", "nvidia,tegra234-xudc");
    dt.cells("reg", &[range(xudc::BASE, xudc::BASE_SIZE), range(xudc::FPCI, xudc::FPCI_SIZE)].concat());
    dt.strs("reg-names", &["base", "fpci"]);
    dt.cells("interrupts", &[0, xudc::SPI, 4]);
    dt.cells(
        "clocks",
        &[
            BPMP_HANDLE,
            bpmp::CLK_XUSB_CORE_DEV,
            BPMP_HANDLE,
            bpmp::CLK_XUSB_CORE_SS,
            BPMP_HANDLE,
            bpmp::CLK_XUSB_SS,
            BPMP_HANDLE,
            bpmp::CLK_XUSB_FS,
        ],
    );
    dt.strs("clock-names", &["dev", "ss", "ss_src", "fs_src"]);
    dt.cells("power-domains", &[BPMP_HANDLE, bpmp::XUSBB, BPMP_HANDLE, bpmp::XUSBA]);
    dt.strs("power-domain-names", &["dev", "ss"]);
    dt.cells("nvidia,xusb-padctl", &[PADCTL_HANDLE]);
    dt.cells("phys", &[USB2_0_HANDLE]);
    dt.strs("phy-names", &["usb2-0"]);
    dt.empty("dma-coherent");
    dt.end();
}

fn host1x_node(dt: &mut Fdt) {
    use crate::{bpmp, host1x};

    dt.begin("host1x@13e00000");
    dt.str("compatible", "nvidia,tegra234-host1x");
    dt.cells(
        "reg",
        &[
            range(host1x::COMMON, host1x::WINDOW),
            range(host1x::HYPERVISOR, host1x::WINDOW),
            range(host1x::VM, host1x::WINDOW),
            range(host1x::ACTMON, host1x::ACTMON_SIZE),
        ]
        .concat(),
    );
    dt.strs("reg-names", &["common", "hypervisor", "vm", "actmon"]);
    dt.cells(
        "interrupts",
        &[448, 449, 450, 451, 452, 453, 454, 455, 263]
            .map(|spi| [0, spi, 4])
            .concat(),
    );
    dt.strs(
        "interrupt-names",
        &[
            "syncpt0", "syncpt1", "syncpt2", "syncpt3", "syncpt4", "syncpt5", "syncpt6", "syncpt7",
            "host1x",
        ],
    );
    dt.cells(
        "clocks",
        &[BPMP_HANDLE, bpmp::CLK_HOST1X, BPMP_HANDLE, bpmp::CLK_ACTMON],
    );
    dt.strs("clock-names", &["host1x", "actmon"]);
    dt.empty("dma-coherent");
    dt.cells("#address-cells", &[2]);
    dt.cells("#size-cells", &[2]);
    dt.empty("ranges");

    dt.begin("vic@15340000");
    dt.str("compatible", "nvidia,tegra234-vic");
    dt.cells("reg", &range(0x15340000, 0x40000));
    dt.cells("interrupts", &[0, 206, 4]);
    dt.cells("clocks", &[BPMP_HANDLE, bpmp::CLK_VIC]);
    dt.str("clock-names", "vic");
    dt.cells("resets", &[BPMP_HANDLE, bpmp::RESET_VIC]);
    dt.str("reset-names", "vic");
    dt.empty("dma-coherent");
    dt.end();
    dt.end();
}

fn gpu_node(dt: &mut Fdt) {
    use crate::{bpmp, gpu};

    dt.begin("gpu@17000000");
    dt.str("compatible", "nvidia,ga10b");
    dt.cells(
        "reg",
        &[
            range(gpu::BAR0, gpu::SIZE),
            range(gpu::BAR1, gpu::SIZE),
            range(gpu::FUSE, gpu::FUSE_SIZE),
        ]
        .concat(),
    );
    dt.cells("interrupts", &gpu::SPIS.map(|spi| [0, spi, 4]).concat());
    dt.strs(
        "interrupt-names",
        &["stall0", "stall1", "stall2", "nonstall"],
    );
    dt.cells("power-domains", &[BPMP_HANDLE, bpmp::GPU]);
    dt.cells(
        "clocks",
        &[
            BPMP_HANDLE,
            bpmp::CLK_GPUSYS,
            BPMP_HANDLE,
            bpmp::CLK_GPC0,
            BPMP_HANDLE,
            bpmp::CLK_GPC1,
        ],
    );
    dt.strs("clock-names", &["sysclk", "gpc0clk", "gpc1clk"]);
    dt.cells("resets", &[BPMP_HANDLE, bpmp::RESET_GPU]);
    dt.cells("nvidia,bpmp", &[BPMP_HANDLE]);
    dt.empty("dma-coherent");
    dt.end();
}

pub fn boot_linux(
    machine: &mut Machine,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
) -> Result<(), String> {
    let image = kernel_image(kernel)?;
    let text_offset = u64::from_le_bytes(image[8..16].try_into().unwrap());
    let image_size = u64::from_le_bytes(image[16..24].try_into().unwrap());
    let entry = KERNEL_REGION
        .checked_add(text_offset)
        .ok_or("kernel text offset overflows")?;
    let image_end = entry
        .checked_add(image_size.max(image.len() as u64))
        .ok_or("kernel size overflows")?;
    if image_end > DTB_OFFSET {
        return Err("kernel overlaps the device tree".into());
    }
    let ram_bytes = machine.soc.ram.len() as u64;
    let initrd_range = initrd
        .map(|bytes| {
            let end = INITRD_OFFSET
                .checked_add(bytes.len() as u64)
                .ok_or("initrd size overflows")?;
            if end > ram_bytes {
                return Err("initrd does not fit in RAM");
            }
            if machine.display_size().is_some() && RAM_BASE + end > crate::FRAMEBUFFER {
                return Err("initrd overlaps the framebuffer");
            }
            Ok((RAM_BASE + INITRD_OFFSET, RAM_BASE + end))
        })
        .transpose()?;
    let dtb = device_tree(machine, cmdline, initrd_range);
    machine.set_console_tcu(console_is_tcu(cmdline));
    if dtb.len() as u64 > INITRD_OFFSET - DTB_OFFSET {
        return Err("device tree exceeds 2 MiB".into());
    }
    let ram = &mut machine.soc.ram;
    let entry = entry as usize;
    ram[entry..entry + image.len()].copy_from_slice(&image);
    let dtb_offset = DTB_OFFSET as usize;
    ram[dtb_offset..dtb_offset + dtb.len()].copy_from_slice(&dtb);
    if let Some(bytes) = initrd {
        let offset = INITRD_OFFSET as usize;
        ram[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    let cpu = &mut machine.cpus[0];
    cpu.el = 1;
    cpu.spsel = true;
    cpu.daif = 0x3c0;
    cpu.pc = RAM_BASE + entry as u64;
    cpu.x = [0; 31];
    cpu.x[0] = RAM_BASE + DTB_OFFSET;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::console_is_tcu;

    #[test]
    fn the_last_serial_console_decides() {
        assert!(console_is_tcu("console=ttyTCU0,115200 fbcon=map:0 console=tty0"));
        assert!(!console_is_tcu("earlycon=pl011,mmio32,0x031d0000 console=ttyAMA0,115200"));
        assert!(!console_is_tcu("console=ttyTCU0 console=ttyAMA0"));
        assert!(!console_is_tcu("root=/dev/sda1"));
    }
}
