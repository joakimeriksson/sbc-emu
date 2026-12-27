//! Raspberry Pi 5 (BCM2712) adapter: the console on the debug UART (ttyAMA10), boot like the
//! firmware from an SD card image (`config.txt` with its `[pi5]` sections, `cmdline.txt`,
//! `kernel_2712.img`, `initramfs_2712`, `bcm2712-rpi-5-b.dtb`) or a kernel and the board's
//! device tree given directly (`--kernel Image --dtb bcm2712-rpi-5-b.dtb [--initrd FILE]`).
//! The RP1 behind `pcie2`: its Ethernet on sbc-net's virtual network (`--net nat|local|none`,
//! `--hostfwd`) or a lock-step kernel's port `eth0` (`--net lockstep`, docs/lockstep.md), its
//! USB hosts with the emulated keyboard and tablet (and a USB stick with `--usb-drive IMAGE`:
//! copy-on-write, the image file is never written), its GPIO lines (the script's
//! `gpio GPIOn 1|0|float`).
//!
//! `--board asimov-head` is the same machine as the Asimov 1 humanoid's head computer
//! (`bcm2712::asimov_head`): the HAT's button, LED and buzzer on the GPIO header (their changes
//! logged, the `button` script command), the PCM2900C USB audio codec in place of the tablet
//! (`--audio-in`, `--audio-out`), and optionally a USB webcam in place of the keyboard
//! (`--camera`, `--camera-source`).
use crate::{arg, serial_board::{self, GpioChange, GpioEvent, RunConfig, SerialBoard}};
use bcm2712::{asimov_head::Change, boot, Machine};
use sbc_machine::Machine as HostMachine;
use std::process::ExitCode;

impl SerialBoard for Machine {
    fn host(&mut self) -> HostMachine<'_> { HostMachine::Pi5(self) }
    fn now(&self) -> u64 { self.now }
    fn instret(&self) -> u64 { Machine::instret(self) }
    fn report(&self, tag: &str) {
        eprintln!(
            "[{tag}] pc={:#x} el={} insns={} virtual={:.3}s irqs={} exceptions={} cores={:?}",
            self.cpu().pc, self.cpu().el, Machine::instret(self), self.now as f64 / 1e9, self.irqs, self.exceptions, self.state
        );
        if self.soc.sd.reads + self.soc.sd.writes > 0 {
            eprintln!("[{tag}] SD card: {} reads, {} writes", self.soc.sd.reads, self.soc.sd.writes);
        }
        let rp1 = &self.soc.pcie.rp1;
        if self.soc.pcie.link_up() {
            eprintln!("[{tag}] RP1: Ethernet {} frames sent, {} received; USB {} + {} transfers", rp1.gem.tx_frames, rp1.gem.rx_frames,
                      rp1.usb[0].xhci.transfers, rp1.usb[1].xhci.transfers);
        }
        if let Some(a) = rp1.usb.iter().find_map(|u| u.devs.audio.as_ref()) {
            eprintln!("[{tag}] USB audio (PCM2900C): {} frames played, {} recorded", a.played, a.recorded);
        }
        if let Some(n) = self.soc.net.as_ref() {
            eprintln!("[{tag}] network: {} DHCP acks, {} DNS answers, {} pings answered", n.dhcp_acks, n.dns_answers, n.pings);
        }
        if !rp1.unknown.is_empty() {
            let pages: Vec<String> = rp1.unknown.iter().map(|p| format!("{p:#x}")).collect();
            eprintln!("[{tag}] RP1 blocks not modelled that were accessed (BAR1 offsets): {}", pages.join(" "));
        }
        if !self.soc.mbox.unknown.is_empty() {
            let tags: Vec<String> = self.soc.mbox.unknown.iter().map(|t| format!("{t:#x}")).collect();
            eprintln!("[{tag}] firmware property tags answered as unknown: {}", tags.join(" "));
        }
    }
    /// `gpio GPIO17 1`: RP1 GPIO 17 (the 40-pin header's BCM numbering) driven from outside.
    fn set_gpio(&mut self, pin: &str, level: Option<bool>) -> Result<(), String> {
        let n = pin.strip_prefix("GPIO").or_else(|| pin.strip_prefix("gpio")).unwrap_or(pin).parse::<usize>()
            .map_err(|_| format!("{pin}: not a pin (GPIO0 to GPIO{})", bcm2712::rp1::gpio::NGPIO - 1))?;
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
    fn save(&self) -> Result<Vec<u8>, String> { Machine::save(self) }
    fn restore(&mut self, file: &[u8]) -> Result<(), String> { Machine::restore(self, file) }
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
    /// `--board asimov-head` under lock-step: the button comes in as the signal `button`, the
    /// LED and the buzzer go out as `led`, `buzzer` and `buzzer_hz`.
    fn lockstep_signals_in(&self) -> Vec<crate::lockstep::Signal> {
        if self.soc.hat.is_some() { vec![crate::lockstep::BUTTON] } else { Vec::new() }
    }
    fn lockstep_signals_out(&self) -> Vec<crate::lockstep::Signal> {
        if self.soc.hat.is_some() { crate::lockstep::HEAD_OUT.to_vec() } else { Vec::new() }
    }
    fn signal_in(&mut self, _t: u64, name: &str, value: &[f64]) -> Result<(), String> {
        match (name, value) {
            ("button", [v]) if self.soc.hat.is_some() => SerialBoard::press_button(self, *v != 0.0),
            ("button", _) if self.soc.hat.is_some() => Err(format!("signal button: expected one value (1 pressed, 0 released), got {}", value.len())),
            _ => Err(format!("this board takes no signal {name}")),
        }
    }
    fn set_horizon(&mut self, t: u64) { self.horizon = t; }
    fn next_wake(&mut self) -> Option<u64> { Machine::next_wake(self) }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    match execute(args, false) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[pi5] {e}");
            ExitCode::FAILURE
        }
    }
}

/// The Asimov 1's head computer: the Pi 5 with the HAT and the PCM2900C.
pub(crate) fn run_asimov_head(args: &[String]) -> ExitCode {
    match execute(args, true) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[{HEAD}] {e}");
            ExitCode::FAILURE
        }
    }
}

const HEAD: &str = "asimov-head";

fn execute(args: &[String], head: bool) -> Result<(), String> {
    let tag = if head { HEAD } else { "pi5" };
    let common = ["--sd", "--dtb", "--threads", "--seed", "--restore", "--snapshot", "--net", "--hostfwd", "--usb-drive", "--lockstep-live"];
    if head {
        // (--camera takes no value)
        let valued: Vec<String> = args.iter().filter(|a| *a != "--camera").cloned().collect();
        serial_board::validate_options(&valued, &[&common[..], &["--audio-in", "--audio-out", "--camera-source"]].concat())?;
        // the USB camera is not in the Pi 5's snapshot format (the head's sound card and HAT are)
        if args.iter().any(|a| a == "--camera") && (arg(args, "--restore").is_some() || arg(args, "--snapshot").is_some()) {
            return Err("--restore, --snapshot: not with --camera (the USB camera is not in the snapshot format)".into());
        }
    } else {
        serial_board::validate_options(args, &common)?;
    }
    // --audio-in FILE.wav: what the PCM2900C's line input hears (from its start in each
    // recording, mono or stereo; silence after it, and without it)
    let audio_in = if head { arg(args, "--audio-in").map(crate::wav::read).transpose()? } else { None };
    let camera_source = if head { arg(args, "--camera-source") } else { None };
    let camera = head && args.iter().any(|a| a == "--camera");
    // the RP1's Ethernet on the virtual network: nat (default), local (gateway, DHCP and DNS
    // only) or none, or lockstep (a lock-step kernel's eth0); --hostfwd relays host TCP ports
    // into the guest (with nat)
    let net = arg(args, "--net").unwrap_or("nat");
    if !["nat", "local", "none", "lockstep"].contains(&net) { return Err(format!("--net {net}: nat, local, none or lockstep")); }
    let mut specs = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if a != "--hostfwd" { continue; }
        let spec = args.get(i + 1).map(String::as_str).unwrap_or("");
        specs.push(crate::parse_hostfwd(spec).ok_or(format!("--hostfwd {spec}: expected tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT"))?);
    }
    // --net lockstep --lockstep-live: the Ethernet stays the kernel's, and the Wi-Fi's access
    // points get a network of their own that --hostfwd reaches (forwards in only, no NAT out);
    // the board tells the kernel its run does not repeat
    let live = args.iter().any(|a| a == "--lockstep-live");
    if live && net != "lockstep" { return Err("--lockstep-live: with --net lockstep (the Wi-Fi then takes --hostfwd)".into()); }
    if !specs.is_empty() && net != "nat" && !live { return Err("--hostfwd needs --net nat (or, under lock-step, --lockstep-live: into the Wi-Fi)".into()); }
    let trace_net = std::env::var_os("SBC_NET_LOG").is_some();
    let multi = match arg(args, "--threads") {
        None | Some("single") => false,
        Some("multi") => true,
        Some(_) => return Err("--threads single|multi".into()),
    };
    let smp = arg(args, "--smp").map_or(Ok(4), |v| v.parse::<usize>().ok().filter(|n| (1..=4).contains(n)).ok_or("--smp 1..4"))?;
    // the board's RAM: 2 GiB by default, 4 or 8 with --ram-mb (other sizes for experiments)
    let ram = serial_board::ram_bytes(args, 2048)?;
    if !(256 << 20..=8 << 30).contains(&ram) { return Err("--ram-mb: 256 to 8192 (the board has 2048, 4096 or 8192)".into()); }
    let seed = arg(args, "--seed").map(|v| v.parse::<u64>().map_err(|_| "--seed N")).transpose()?;
    // the run's own options (--net lockstep needs a lock-step kernel) before any file is opened
    let config = RunConfig::from_args(tag, args)?;
    // --usb-drive IMAGE: a USB stick (copy-on-write: writes stay in memory, each boot starts
    // from the image), opened here so that a missing file stops the run before it starts
    let usb_drive = arg(args, "--usb-drive");
    if let Some(path) = usb_drive { crate::disk::CowFile::open(path).map_err(|e| format!("{path}: {e}"))?; }
    let read = |path: &str| std::fs::read(path).map_err(|e| format!("{path}: {e}"));
    let kernel = arg(args, "--kernel").map(read).transpose()?;
    let dtb = arg(args, "--dtb").map(read).transpose()?;
    let initrd = arg(args, "--initrd").map(read).transpose()?;
    let append = arg(args, "--append").map(str::to_string);
    if kernel.is_none() && arg(args, "--sd").is_none() { return Err("--kernel Image --dtb bcm2712-rpi-5-b.dtb, or --sd IMAGE, is required".into()); }
    if kernel.is_some() && dtb.is_none() { return Err("--kernel needs --dtb (the board's bcm2712-rpi-5-b.dtb, from the image's boot partition)".into()); }
    let no_jit = args.iter().any(|a| a == "--no-jit") || std::env::var("SBC_JIT").is_ok_and(|v| v == "0");
    // the card survives guest reboots (one disk shared by the successive machines)
    let persist = args.iter().any(|a| a == "--sd-persist");
    let disk = arg(args, "--sd")
        .map(|path| crate::disk::SharedDisk::open(path, persist).map_err(|e| format!("{path}: {e}")))
        .transpose()?;
    // bound once for the whole run: a reboot's new machine takes the same sockets
    let forwards = crate::BoundForwards::bind("--hostfwd", specs)?;
    let announced = std::cell::Cell::new(false);
    let make_machine = || -> Result<Machine, String> {
        let mut m = Machine::new(ram, smp);
        m.multi = multi;
        let jit = !no_jit && m.enable_jit();
        match seed {
            Some(s) => m.soc.rng.reseed(s),
            None if multi => m.soc.rng.reseed(bcm2711::periph::Rng200::host_seed()),
            None => {}
        }
        // SBC_SD_TRACE=1: the SD host's commands and data on stderr
        m.soc.sd.trace = std::env::var("SBC_SD_TRACE").is_ok_and(|v| v == "1");
        // SBC_WIFI_TRACE=1: the Wi-Fi's SDIO commands and the emulated firmware's ioctls and events
        let wifi_trace = std::env::var("SBC_WIFI_TRACE").is_ok_and(|v| v == "1");
        m.trace_wifi(wifi_trace, wifi_trace);
        let (k, d, i, c) = match (&kernel, disk.clone()) {
            (Some(k), _) => (k.clone(), dtb.clone().unwrap_or_default(), initrd.clone(), append.clone().unwrap_or_else(|| boot::DEFAULT_CMDLINE.to_string())),
            (None, Some(mut d)) => {
                let (b, stock) = boot::read_sd_boot(&mut d)?;
                if !announced.get() { for n in &b.notes { eprintln!("[{tag}] firmware: {n}"); } }
                // --dtb overrides the partition's tree (a newer one, a modified one)
                (b.kernel, dtb.clone().unwrap_or(stock), b.initramfs, append.clone().unwrap_or(b.cmdline))
            }
            (None, None) => return Err("nothing to boot".into()),
        };
        if let Some(d) = disk.clone() { m.attach_sd(Box::new(d)); }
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
        match net {
            "none" => {}
            // the RP1's port is a lock-step kernel's eth0 (docs/lockstep.md)
            "lockstep" => {
                m.connect_wire();
                if live { m.connect_wifi_network(trace_net); }
            }
            _ => m.connect_network(net == "nat", trace_net),
        }
        for (listener, guest) in forwards.for_machine()? {
            if live { m.forward_tcp_wifi(listener, guest)?; } else { m.forward_tcp(listener, guest)?; }
        }
        if !announced.get() {
            let usb = match (head, camera || camera_source.is_some()) {
                (false, _) => "keyboard, tablet",
                (true, false) => "keyboard, PCM2900C audio codec",
                (true, true) => "USB camera, PCM2900C audio codec",
            };
            let usb = if usb_drive.is_some() { format!("{usb}, a stick") } else { usb.to_string() };
            eprintln!(
                "[{tag}] {} (BCM2712, revision {:x}): {smp} Cortex-A76 core(s) ({}, {}), {} MiB RAM, GIC-400, generic timer at 54 MHz, \
                 debug UART (PL011, ttyAMA10), mailbox, SD card on the SDHCI{}, RNG200, thermal sensor, watchdog; \
                 Wi-Fi (CYW43455 on SDIO: {}); PCIe to the RP1: Ethernet ({}), USB ({usb}), GPIO; no RP1 I2C/SPI/UARTs, Bluetooth or display yet",
                bcm2712::MODEL, m.revision, crate::cpu_backend(jit), if multi { "a host thread each" } else { "one host thread" }, ram >> 20,
                if disk.is_some() { "" } else { " (no card)" },
                if matches!(net, "nat" | "local") { "access points `sbc-emu`, open, and `sbc-emu-wpa2`, on their own local network" }
                else if live { "access points `sbc-emu` and `sbc-emu-wpa2` on a local network of their own, the host's forwards in, nothing out (--lockstep-live)" }
                else { "access points, no network behind them" },
                match net { "none" => "no network".to_string(), "lockstep" => "eth0 of the lock-step kernel".to_string(), _ => format!("--net {net}") },
            );
            if head {
                eprintln!("[{tag}] the Asimov 1 head: the HAT's button (GPIO4, `button press|release`), LED (GPIO17) and buzzer (GPIO27) on the RP1's GPIO; \
                           TI PCM2900C USB audio codec on the second USB host{}", if audio_in.is_some() { " (line input from --audio-in)" } else { "" });
            }
            for (host, guest) in forwards.specs() { eprintln!("[{tag}] forwarding {host} -> guest port {guest}"); }
        }
        let missing = boot::boot_linux(&mut m, &k, &d, i.as_deref(), &c)?;
        if !announced.replace(true) && !missing.is_empty() {
            eprintln!("[{tag}] this device tree lacks nodes the stock one has (left as they are): {}", missing.join(" "));
        }
        Ok(m)
    };
    serial_board::run(config, make_machine)
}
