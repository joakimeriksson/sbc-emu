//! The Raspberry Pi 5 (BCM2712): Linux from `--kernel` (and `--initrd`) on the debug UART
//! (`uart10`, ttyAMA10), with the RP1 behind `pcie2`: Ethernet on sbc-net's virtual network
//! (`--net nat|local|none`, `--hostfwd`), the two USB hosts (a keyboard and a tablet plugged
//! in, and a USB stick with `--usb-drive IMAGE`: copy-on-write, the image file is never
//! written), the GPIO lines (the `gpio` script command). The SD card is not modelled yet.
//!
//! `--board asimov-head` is the same machine as the Asimov 1 humanoid's head computer
//! (`bcm2712::asimov_head`): the HAT's button, LED and buzzer on the GPIO header (their changes
//! logged, the `button` script command), the PCM2900C USB audio codec in place of the tablet
//! (`--audio-in`, `--audio-out`), and optionally a USB webcam in place of the keyboard
//! (`--camera`, `--camera-source`).
use crate::{arg, serial_board::{self, GpioChange, GpioEvent, RunConfig, SerialBoard}};
use bcm2712::{asimov_head::Change, boot, CoreState, Machine};
use sbc_machine::Machine as HostMachine;
use std::process::ExitCode;

const TAG: &str = "pi5";
const HEAD: &str = "asimov-head";

impl SerialBoard for Machine {
    fn host(&mut self) -> HostMachine<'_> { HostMachine::Pi5(self) }
    fn now(&self) -> u64 { Machine::now(self) }
    fn instret(&self) -> u64 { Machine::instret(self) }
    fn save(&self) -> Result<Vec<u8>, String> { Machine::save(self) }
    fn restore(&mut self, file: &[u8]) -> Result<(), String> { Machine::restore(self, file) }
    /// `gpio GPIO17 1`: RP1 GPIO 17 (the 40-pin header's BCM numbering), driven from outside.
    fn set_gpio(&mut self, pin: &str, level: Option<bool>) -> Result<(), String> {
        let n = pin.trim_start_matches("GPIO").trim_start_matches("gpio").parse::<usize>().map_err(|_| format!("{pin}: not a pin (GPIO0 to GPIO53)"))?;
        Machine::set_gpio(self, n, level)
    }
    /// `button press`: the Asimov 1 head HAT's button (GPIO4 low).
    fn press_button(&mut self, down: bool) -> Result<(), String> {
        if Machine::press_button(self, down) { Ok(()) } else { Err("this board has no button (--board asimov-head has the HAT's)".into()) }
    }
    fn take_gpio_events(&mut self) -> Vec<GpioEvent> {
        self.take_hat_events().into_iter().map(|e| GpioEvent {
            t: e.t, pin: format!("GPIO{}", e.pin), name: e.name,
            change: match e.change { Change::Level(l) => GpioChange::Level(l), Change::Tone(hz) => GpioChange::Tone(hz) },
        }).collect()
    }
    /// `--audio-out`: what the guest plays on the USB sound card (the PCM2900C).
    fn capture_audio(&mut self) -> bool { self.usb_audio().map(|a| a.keep_output = true).is_some() }
    fn take_audio(&mut self) -> (u32, Vec<i16>) { self.usb_audio().map(|a| a.take_output()).unwrap_or_default() }
    /// `--net lockstep`: the RP1's Ethernet port as `eth0`.
    fn eth_ports(&self) -> &'static [&'static str] {
        if self.soc.wire.is_some() { &["eth0"] } else { &[] }
    }
    fn eth_send(&mut self, port: &str, frame: &[u8]) -> Result<bool, String> {
        if port != "eth0" || self.soc.wire.is_none() { return Err(format!("no Ethernet port {port} given to lock-step (eth0 with --net lockstep)")); }
        Ok(self.wire_receive(frame))
    }
    fn take_eth_frames(&mut self) -> Vec<(&'static str, u64, Vec<u8>)> {
        self.take_wire_sent().into_iter().map(|(t, f)| ("eth0", t, f)).collect()
    }
    fn set_horizon(&mut self, t: u64) { self.horizon = t; }
    fn next_wake(&mut self) -> Option<u64> { Machine::next_wake(self) }
    fn report(&self, tag: &str) {
        let pcs: Vec<String> = self.cpus.iter().zip(&self.state).map(|(c, s)| format!("{:#x}{}", c.pc, if *s == CoreState::Off { "(off)" } else { "" })).collect();
        eprintln!("[{tag}] pc={} insns={} virtual={:.3}s irqs={} exceptions={}", pcs.join(","), self.instret(), self.now() as f64 / 1e9, self.irqs, self.exceptions);
        if !self.soc.unknown.is_empty() { eprintln!("[{tag}] unmodelled peripheral pages accessed: {:x?}", self.soc.unknown); }
        let rp1 = &self.soc.pcie.rp1;
        if !rp1.unknown.is_empty() { eprintln!("[{tag}] unmodelled RP1 pages accessed (BAR1 offsets): {:x?}", rp1.unknown); }
        eprintln!("[{tag}] ethernet: {} frames sent, {} received", rp1.gem.tx_frames, rp1.gem.rx_frames);
        if let Some(a) = rp1.usb.iter().find_map(|u| u.devs.audio.as_ref()) {
            eprintln!("[{tag}] USB audio (PCM2900C): {} frames played, {} recorded", a.played, a.recorded);
        }
        let mut sys: Vec<u32> = self.cpus.iter().flat_map(|c| c.sys.unknown.iter().copied()).collect();
        sys.sort_unstable();
        sys.dedup();
        if !sys.is_empty() { eprintln!("[{tag}] unmodelled system registers: {sys:x?}"); }
    }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    match execute(args, false) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => { eprintln!("[{TAG}] {e}"); ExitCode::FAILURE }
    }
}

/// The Asimov 1's head computer: the Pi 5 with the HAT and the PCM2900C.
pub(crate) fn run_asimov_head(args: &[String]) -> ExitCode {
    match execute(args, true) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => { eprintln!("[{HEAD}] {e}"); ExitCode::FAILURE }
    }
}

fn execute(args: &[String], head: bool) -> Result<(), String> {
    let tag = if head { HEAD } else { TAG };
    let common = ["--smp", "--dump-dtb", "--restore", "--snapshot", "--net", "--hostfwd", "--usb-drive"];
    if head {
        // (--camera takes no value)
        let valued: Vec<String> = args.iter().filter(|a| *a != "--camera").cloned().collect();
        serial_board::validate_options(&valued, &[&common[..], &["--audio-in", "--audio-out", "--camera-source"]].concat())?;
        if arg(args, "--restore").is_some() { return Err("--restore: snapshots of this board are not implemented (its USB sound card is not in the snapshot format)".into()); }
    } else {
        serial_board::validate_options(args, &common)?;
    }
    // --audio-in FILE.wav: what the PCM2900C's line input hears (from its start in each
    // recording, mono or stereo; silence after it, and without it)
    let audio_in = if head { arg(args, "--audio-in").map(crate::wav::read).transpose()? } else { None };
    let camera_source = if head { arg(args, "--camera-source") } else { None };
    let camera = head && args.iter().any(|a| a == "--camera");
    let net = arg(args, "--net").unwrap_or("nat");
    if !matches!(net, "nat" | "local" | "none" | "lockstep") { return Err(format!("--net {net}: nat, local, none or lockstep")); }
    let mut forwards = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if a != "--hostfwd" { continue; }
        let spec = args.get(i + 1).map(String::as_str).unwrap_or("");
        forwards.push(crate::parse_hostfwd(spec).ok_or(format!("--hostfwd {spec}: expected tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT"))?);
    }
    if !forwards.is_empty() && net != "nat" { return Err("--hostfwd needs --net nat".into()); }
    let trace_net = std::env::var_os("SBC_TRACE_NET").is_some();
    let smp = arg(args, "--smp").map_or(Ok(bcm2712::MAX_CPUS), |s| {
        s.parse::<usize>().ok().filter(|n| (1..=bcm2712::MAX_CPUS).contains(n)).ok_or(format!("--smp takes 1..{}", bcm2712::MAX_CPUS))
    })?;
    // --usb-drive IMAGE: a USB stick (copy-on-write: writes stay in memory, each boot starts
    // from the image), opened here so that a missing file stops the run before it starts
    let usb_drive = arg(args, "--usb-drive");
    if let Some(path) = usb_drive { crate::disk::CowFile::open(path).map_err(|e| format!("{path}: {e}"))?; }
    let restore = arg(args, "--restore").is_some();
    let kernel = arg(args, "--kernel").map(std::fs::read).transpose().map_err(|e| e.to_string())?;
    if kernel.is_none() && !restore { return Err("provide --kernel Image (gunzip kernel_2712.img; the SD card is not modelled yet: --usb-drive IMAGE gives a disk)".into()); }
    if kernel.is_none() && arg(args, "--initrd").is_some() { return Err("--initrd requires --kernel".into()); }
    let initrd = arg(args, "--initrd").map(std::fs::read).transpose().map_err(|e| e.to_string())?;
    let cmdline = arg(args, "--append").unwrap_or(boot::DEFAULT_CMDLINE);
    let ram = serial_board::ram_bytes(args, 2048)?;
    let config = RunConfig::from_args(tag, args)?;
    let restored = std::cell::Cell::new(false);
    let make_machine = || -> Result<Machine, String> {
        let mut m = Machine::new(ram, smp)?;
        if restore && !restored.replace(true) {
            // nothing: the snapshot has it all
        } else if let Some(kernel) = kernel.as_ref() {
            boot::boot_linux(&mut m, kernel, initrd.as_deref(), cmdline)?;
        } else {
            return Err("the guest rebooted: give --kernel with --restore to boot it again".into());
        }
        if head {
            m.wire_asimov_head();
            if let Some((rate, channels, samples)) = audio_in.clone() {
                if let Some(a) = m.usb_audio() { a.set_input_channels(rate, channels, samples); }
            }
            // --camera: a USB webcam (UVC, a test pattern); --camera-source SPEC feeds it
            if let Some(spec) = camera_source {
                m.attach_camera(emu_core::usb::Camera::with_source(crate::camera::start(spec)?));
            } else if camera {
                m.attach_camera(emu_core::usb::Camera::new());
            }
        }
        if let Some(path) = usb_drive {
            m.attach_usb_drive(Box::new(crate::disk::CowFile::open(path).map_err(|e| format!("{path}: {e}"))?));
        }
        if !args.iter().any(|a| a == "--no-jit") { m.enable_jit(); }
        match net {
            "none" => {}
            // the RP1's port is a lock-step kernel's eth0 (docs/lockstep.md)
            "lockstep" => m.connect_wire(),
            _ => m.connect_network(net == "nat", trace_net),
        }
        for &(host, guest_port) in &forwards { m.forward_tcp(host, guest_port)?; }
        Ok(m)
    };
    if let Some(path) = arg(args, "--dump-dtb") {
        if restore { return Err("--dump-dtb: a restored machine is not booted from a device tree".into()); }
        std::fs::write(path, &make_machine()?.dtb).map_err(|e| format!("{path}: {e}"))?;
    }
    let extra = if head {
        format!(" as the Asimov 1 head: HAT (button GPIO4, LED GPIO17, buzzer GPIO27), PCM2900C USB audio{}", if camera || camera_source.is_some() { ", USB camera" } else { "" })
    } else { String::new() };
    eprintln!("[{tag}] experimental Raspberry Pi 5 (BCM2712){extra}: {smp} Cortex-A76 core(s), GIC-400, debug UART (uart10), RP1 (Ethernet: --net {net}, USB{}, GPIO); {} MiB; no SD card; emulated firmware, reduced DT", if usb_drive.is_some() { " with a stick" } else { "" }, ram >> 20);
    for &(host, guest_port) in &forwards { eprintln!("[{tag}] forwarding {host} -> guest port {guest_port}"); }
    serial_board::run(config, make_machine)
}
