//! ASUS Tinker Board S (Rockchip RK3288) serial bring-up adapter: direct boot of an ARM32
//! zImage with the stock device tree, patched as U-Boot's distro boot would patch it, or
//! firmware-style boot of an SD card or eMMC image (Armbian's /boot).
//!
//! [`run_board`] is the RK3288 run loop; what a board adds to the SoC is its [`Profile`].
use crate::{arg, serial_board::{self, RunConfig, SerialBoard}, vnc::Screen};
use rockchip_rk3288::{boot, devices, HdmiMode as Mode, Machine};
use sbc_machine::Machine as HostMachine;
use std::process::ExitCode;

impl SerialBoard for Machine {
    fn host(&mut self) -> HostMachine<'_> {
        HostMachine::TinkerBoard(self)
    }
    fn now(&self) -> u64 {
        Machine::now(self)
    }
    fn instret(&self) -> u64 {
        Machine::instret(self)
    }
    fn save(&self) -> Result<Vec<u8>, String> {
        Machine::save(self)
    }
    fn restore(&mut self, file: &[u8]) -> Result<(), String> {
        Machine::restore(self, file)
    }
    fn report(&self, tag: &str) {
        eprintln!(
            "[{tag}] core {} pc={:#010x} insns={} virtual={:.3}s irqs={} exceptions={} cores={:?}",
            self.last_stop_core,
            self.cpus[self.last_stop_core].r[15],
            Machine::instret(self),
            self.now() as f64 / 1e9,
            self.irqs,
            self.exceptions,
            self.state
        );
        if self.soc.i2s.frames > 0 || self.soc.i2s.underruns > 0 {
            eprintln!("[{tag}] audio: {} frames played at {} Hz, {} underruns", self.soc.i2s.frames, self.soc.i2s.rate, self.soc.i2s.underruns);
        }
        let frames: u64 = self.soc.vop.iter().map(|v| v.frames).sum();
        if frames > 0 {
            let size = self.soc.shown_size().map_or("off".to_string(), |(w, h)| format!("{w}x{h}"));
            let dsi = self.soc.dsi.packets;
            let panel = if dsi > 0 { format!(", {dsi} DSI packets to the panel") } else { String::new() };
            eprintln!("[{tag}] display: {frames} frames scanned out, now {size}{panel}");
        }
        crate::orangepi_one::a32_jit_report(tag, &self.cpus);
        if !self.soc.stub_pages.is_empty() {
            let pages: Vec<String> = self.soc.stub_pages.iter().map(|p| format!("{p:#010x}")).collect();
            eprintln!("[{tag}] unmodelled device pages (read-back stubs): {}", pages.join(" "));
        }
    }
    fn screen(&mut self) -> Option<&mut dyn Screen> {
        Some(self)
    }
    fn capture_audio(&mut self) -> bool {
        self.soc.i2s.capture = true;
        true
    }
    fn take_audio(&mut self) -> (u32, Vec<i16>) {
        (self.soc.i2s.rate, std::mem::take(&mut self.soc.i2s.out))
    }
}

impl Screen for Machine {
    fn shown_size(&self) -> Option<(u32, u32)> {
        self.soc.shown_size()
    }
    fn display_size(&self) -> (u32, u32) {
        self.soc.shown_size().unwrap_or((1280, 800))
    }
    fn render(&self, out: &mut Vec<u8>) -> Option<(u32, u32)> {
        self.soc.render(out)
    }
    fn name(&self) -> &'static str {
        self.soc.display_name
    }
}

/// What differs between the RK3288 boards.
pub(crate) struct Profile<'a> {
    /// Log prefix and `RunConfig` tag.
    pub tag: &'static str,
    /// DRAM when `--ram-mb` is not given.
    pub default_ram_mb: usize,
    /// The error for a missing `--kernel` and `--dtb`.
    pub kernel_hint: &'static str,
    pub dtb_hint: &'static str,
    /// Kernel command line without `--append`.
    pub cmdline: &'a str,
    /// Firmware-style boot from `--sd`/`--emmc` without `--kernel` (Armbian's /boot layout).
    pub card_boot: bool,
    /// The power chips (PMIC, regulators, RTC) on I2C0; the RTC starts at the given Unix time.
    pub power: fn(&mut devices::Peripherals, i64),
    /// Startup banner.
    pub banner: &'static str,
    /// Board-specific machine setup, before the kernel is loaded.
    pub setup: &'a dyn Fn(&mut Machine),
    /// What the board's own boot loader changes in the device tree it passes on.
    pub fixup_dtb: fn(Vec<u8>) -> Result<Vec<u8>, String>,
    /// The default `--net` mode (nat, local or none) when the board has a modelled network
    /// interface; None: no network and no `--net`.
    pub network: Option<&'static str>,
    /// The HDMI port is in use: a monitor is connected (`--hdmi-mode WxH` picks its mode).
    pub hdmi: bool,
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    run_board(
        args,
        &Profile {
            tag: "tinkerboard",
            default_ram_mb: rockchip_rk3288::RAM_SIZE >> 20,
            kernel_hint: "--kernel zImage is required (or --sd IMAGE to boot from the card)",
            dtb_hint: "--dtb rk3288-tinker-s.dtb is required",
            cmdline: boot::DEFAULT_CMDLINE,
            card_boot: true,
            power: devices::Peripherals::attach_rk808,
            banner: "experimental Rockchip RK3288: four Cortex-A12, GIC-400, UART2, CRU/GRF/PMU, boot ROM SMP \
                     mailbox, SD/eMMC (dw_mmc), I2C with the RK808 PMIC, VOP + DW HDMI with a monitor \
                     (--hdmi-mode WxH), Mali-T760, RGA, I2S; no Ethernet or USB yet, other devices are stubs",
            setup: &|_| {},
            fixup_dtb: Ok,
            network: None,
            hdmi: true,
        },
    )
}

pub(crate) fn run_board(args: &[String], profile: &Profile) -> ExitCode {
    match execute(args, profile) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[{}] {e}", profile.tag);
            ExitCode::FAILURE
        }
    }
}

fn execute(args: &[String], profile: &Profile) -> Result<(), String> {
    let tag = profile.tag;
    let mut options = vec!["--dtb", "--dump-dtb", "--sd", "--emmc", "--screenshot", "--vnc", "--audio-out", "--restore", "--snapshot"];
    if profile.network.is_some() {
        options.push("--net");
    }
    if profile.hdmi {
        options.push("--hdmi-mode");
    }
    let hdmi_mode = arg(args, "--hdmi-mode").map(Mode::parse).transpose()?.unwrap_or(Mode::MODES[1]);
    serial_board::validate_options(args, &options)?;
    let net = arg(args, "--net").or(profile.network).unwrap_or("none");
    if !matches!(net, "nat" | "local" | "none") {
        return Err("--net nat|local|none".into());
    }
    let trace_net = std::env::var_os("SBC_NET_LOG").is_some();
    let read = |path: &str| std::fs::read(path).map_err(|e| format!("{path}: {e}"));
    // Without --kernel, a card (--sd, else --emmc) is booted the way the board's firmware
    // would: armbianEnv.txt, zImage, the board DTB and uInitrd from the card's /boot.
    let card_boot = profile.card_boot
        && arg(args, "--kernel").is_none()
        && (arg(args, "--sd").is_some() || arg(args, "--emmc").is_some());
    if card_boot {
        for option in ["--dtb", "--initrd", "--dump-dtb"] {
            if arg(args, option).is_some() {
                eprintln!("[{tag}] {option} is ignored when booting from a card (no --kernel)");
            }
        }
    }
    // a snapshot has the kernel in its RAM
    let restore = arg(args, "--restore").is_some();
    let no_kernel = arg(args, "--kernel").is_none();
    let (kernel, dtb) = if no_kernel && (card_boot || restore) {
        (Vec::new(), Vec::new())
    } else {
        (
            read(arg(args, "--kernel").ok_or(profile.kernel_hint)?)?,
            (profile.fixup_dtb)(read(arg(args, "--dtb").ok_or(profile.dtb_hint)?)?)?,
        )
    };
    let initrd = arg(args, "--initrd").filter(|_| !(no_kernel && restore)).map(read).transpose()?;
    let cmdline = arg(args, "--append").unwrap_or(profile.cmdline);
    let ram = serial_board::ram_bytes(args, profile.default_ram_mb)?;
    if ram == 0 || ram > 0xfe00_0000 {
        return Err("--ram-mb must be between 1 and 4064 (DRAM ends below the RK3288 device window)".into());
    }
    let config = RunConfig::from_args(tag, args)?;
    // The cards survive guest reboots (one disk shared by the successive machines).
    let persist = args.iter().any(|a| a == "--sd-persist");
    let open = |option: &str| {
        arg(args, option)
            .map(|path| {
                let disk = if option == "--emmc" { crate::disk::SharedDisk::open_emmc(path, persist) } else { crate::disk::SharedDisk::open(path, persist) };
                disk.map_err(|e| format!("{path}: {e}"))
            })
            .transpose()
    };
    let (sd, emmc) = (open("--sd")?, open("--emmc")?);
    // The RTC starts at the host's time, as on a board whose coin cell kept it.
    let unix_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let no_jit = args.iter().any(|a| a == "--no-jit");
    // the machine restored into is not booted first; when the guest reboots, a new one is
    let restored = std::cell::Cell::new(false);
    let make_machine = || -> Result<Machine, String> {
        let mut m = Machine::with_ram_size(ram);
        if no_jit {
            m.set_jit(false);
        }
        (profile.setup)(&mut m);
        if profile.hdmi {
            m.connect_hdmi(&hdmi_mode);
        }
        (profile.power)(&mut m.soc.periph, unix_now);
        if net != "none" {
            m.connect_network(net == "nat", trace_net);
        }
        let disk = |d: &Option<crate::disk::SharedDisk>| d.clone().map(|d| Box::new(d) as Box<dyn emu_core::disk::Disk>);
        m.soc.periph.insert_sd(disk(&sd));
        m.soc.periph.mmc[devices::EMMC].insert(disk(&emmc));
        if restore && !restored.replace(true) {
            // nothing: the snapshot has it all
        } else if no_kernel && !card_boot {
            return Err("the guest rebooted: give --kernel, --sd or --emmc with --restore to boot it again".into());
        } else if card_boot {
            let boot = boot::boot_from_card(&mut m, arg(args, "--append").unwrap_or(""))?;
            eprintln!(
                "[{tag}] boot from {}: {}, kernel {} bytes, initrd {} bytes, cmdline \"{}\"",
                if boot.controller == devices::SDMMC { "SD card" } else { "eMMC" },
                boot.dtb,
                boot.kernel_bytes,
                boot.initrd_bytes,
                boot.cmdline
            );
            for note in boot.notes {
                eprintln!("[{tag}] note: {note}");
            }
        } else {
            boot::boot_linux(&mut m, &kernel, &dtb, initrd.as_deref(), cmdline)?;
        }
        Ok(m)
    };
    if let Some(path) = arg(args, "--dump-dtb").filter(|_| !card_boot) {
        if restore {
            return Err("--dump-dtb: a restored machine is not booted from a device tree".into());
        }
        let range = initrd
            .as_ref()
            .map(|d| (boot::INITRD_ADDR, boot::INITRD_ADDR + d.len() as u32));
        let blob = boot::prepare_device_tree(&dtb, ram as u64, cmdline, range)?;
        std::fs::write(path, blob).map_err(|e| e.to_string())?;
    }
    let wanted = !no_jit && std::env::var("SBC_JIT").map_or(true, |v| v != "0");
    // `available` is false when the system refused the JIT executable memory
    let jit = wanted && arm_a32::jit::available();
    if wanted && arm_a32::jit::refused() {
        eprintln!("[{tag}] warning: the system refuses writable and executable memory (SELinux deny_execmem, MemoryDenyWriteExecute?): no JIT, interpreting");
    }
    let cores = if jit { format!("A32/T32 {}", crate::cpu_backend(true)) } else { crate::cpu_backend(false).to_string() };
    eprintln!("[{tag}] {} (cores: {cores}, one host thread)", profile.banner);
    serial_board::run(config, make_machine)
}
