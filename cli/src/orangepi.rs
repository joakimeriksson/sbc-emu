//! Native RK3588S adapters: the Orange Pi 5 and the Radxa CM5 (`run_cm5`). Unsupported
//! options fail explicitly.
use crate::{arg, lockstep, serial_board::{self, RunConfig, SerialBoard}, vnc::Screen};
use sbc_machine::Machine as HostMachine;
use std::process::ExitCode;

// Reboots reconstruct the SoC while preserving the same locked image and COW overlay.
use crate::disk::SharedDisk;

impl SerialBoard for rk3588::Machine {
    fn host(&mut self) -> HostMachine<'_> { HostMachine::OrangePi5(self) }
    fn now(&self) -> u64 { rk3588::Machine::now(self) }
    fn screen(&mut self) -> Option<&mut dyn Screen> { Some(self) }
    fn instret(&self) -> u64 { rk3588::Machine::instret(self) }
    fn save(&self) -> Result<Vec<u8>, String> { rk3588::Machine::save(self) }
    fn restore(&mut self, file: &[u8]) -> Result<(), String> { rk3588::Machine::restore(self, file) }
    // --audio-out: the headphone jack (ES8388); --hdmi-audio-out: HDMI0
    // (the Microduck: its speaker, I2S1 to the RK809)
    fn capture_audio(&mut self) -> bool {
        if let Some(e) = self.soc.ext.as_mut() { e.capture_audio(); return true; }
        match self.soc.duck_audio.as_mut() { Some(a) => a.capture(), None => self.soc.audio.capture(true, false) }
        true
    }
    fn take_audio(&mut self) -> (u32, Vec<i16>) {
        if let Some(e) = self.soc.ext.as_mut() { return e.take_audio(); }
        let i = match self.soc.duck_audio.as_mut() { Some(a) => &mut a.i2s1, None => &mut self.soc.audio.i2s1 };
        (i.rate, std::mem::take(&mut i.out))
    }
    fn capture_hdmi_audio(&mut self) -> bool { self.soc.audio.capture(false, true); true }
    fn take_hdmi_audio(&mut self) -> (u32, Vec<i16>) { let i = &mut self.soc.audio.i2s5; (i.rate, std::mem::take(&mut i.out)) }
    // the MCB's buses by name (can_left_leg) or SPI device (spi0.1)
    fn can_buses(&self) -> &'static [&'static str] {
        if self.board == rk3588::BoardModel::AsimovMcb { &rk3588::asimov_mcb::BUS_NAMES } else { &[] }
    }
    fn can_send(&mut self, bus: &str, f: &rk3588::asimov_mcb::CanFrame) -> Result<bool, String> {
        if self.board != rk3588::BoardModel::AsimovMcb { return Err("this board has no CAN buses".into()) }
        let k = rk3588::asimov_mcb::bus(bus).ok_or_else(|| format!("{bus}: not a bus ({})", rk3588::asimov_mcb::BUS_NAMES.join(", ")))?;
        Ok(self.soc.can_receive(k, f))
    }
    fn take_can_frames(&mut self) -> Vec<(&'static str, u64, rk3588::asimov_mcb::CanFrame)> {
        if self.board != rk3588::BoardModel::AsimovMcb { return Vec::new() }
        self.soc.take_can_sent().into_iter().map(|(bus, t, f)| (rk3588::asimov_mcb::BUS_NAMES[bus], t, f)).collect()
    }
    /// `--net lockstep`: the GMAC's port as `eth0`.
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
    /// `--dynamixel lockstep`: the RK3566's servo bus as `dynamixel`.
    fn serial_ports(&self) -> &'static [&'static str] {
        if self.bus_is_lockstep() { &["dynamixel"] } else { &[] }
    }
    fn serial_send(&mut self, port: &str, t: u64, t_end: Option<u64>, data: &[u8]) -> Result<bool, String> {
        if port != "dynamixel" {
            return Err(format!("no serial port {port} given to lock-step (dynamixel, with --dynamixel lockstep)"));
        }
        self.bus_give(t, t_end, data).ok_or_else(|| "the servo bus is not the lock-step kernel's: give --dynamixel lockstep".to_string())
    }
    fn take_serial_sent(&mut self) -> Vec<(&'static str, u64, Vec<u8>)> {
        self.take_bus_sent().into_iter().map(|(t, b)| ("dynamixel", t, b)).collect()
    }
    /// The Asimov 1 MCB's IMU as `imu`; the Microduck's world feeds (lock-step gives it empty
    /// ones) as `head_imu`, `tof` and `button`.
    fn lockstep_signals_in(&self) -> Vec<lockstep::Signal> {
        let mut v = Vec::new();
        if self.imu_bus().is_some() { v.push(lockstep::IMU); }
        if self.board == rk3588::BoardModel::Microduck && self.soc.world_feeds.is_some() {
            v.extend([lockstep::HEAD_IMU, lockstep::TOF, lockstep::BUTTON]);
        }
        v
    }
    fn signal_in(&mut self, t: u64, name: &str, value: &[f64]) -> Result<(), String> {
        let feeds = self.soc.world_feeds.clone().filter(|_| self.board == rk3588::BoardModel::Microduck);
        match (name, value, feeds) {
            ("head_imu", &[qw, qx, qy, qz, gx, gy, gz, ax, ay, az], Some(f)) => {
                *f.head.lock().unwrap() = Some(rk3588::camera_feed::HeadMotion { quat: [qw, qx, qy, qz], gyro: [gx, gy, gz], accel: [ax, ay, az] });
                Ok(())
            }
            ("tof", v, Some(f)) if v.len() == 64 => {
                let mut zones = [0u16; 64];
                for (z, &mm) in zones.iter_mut().zip(v) { *z = mm.clamp(0.0, 65535.0).round() as u16; }
                *f.depth.lock().unwrap() = Some(zones);
                Ok(())
            }
            ("button", &[pressed], Some(f)) => {
                f.button.store(pressed != 0.0, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            ("head_imu" | "tof" | "button", v, Some(_)) => {
                let want = match name { "head_imu" => lockstep::HEAD_IMU.layout.len(), "tof" => 64, _ => 1 };
                Err(format!("signal {name}: expected {want} values, got {}", v.len()))
            }
            ("imu", &[gx, gy, gz, ax, ay, az, ref rest @ ..], _) if self.imu_bus().is_some() && rest.len() <= 1 => {
                self.imu_sample(t, [gx, gy, gz], [ax, ay, az], rest.first().copied().unwrap_or(25.0));
                Ok(())
            }
            ("imu", v, _) if self.imu_bus().is_some() => Err(format!("signal imu: expected [gx, gy, gz, ax, ay, az, temp], got {} values", v.len())),
            _ => Err(format!("this board takes no signal {name}")),
        }
    }
    fn set_horizon(&mut self, t: u64) { self.horizon = t; }
    fn next_wake(&mut self) -> Option<u64> { rk3588::Machine::next_wake(self) }
    fn imu_bus(&self) -> Option<&'static str> {
        (self.board == rk3588::BoardModel::AsimovMcb).then_some("i2c7")
    }
    fn imu_sample(&mut self, t: u64, gyro: [f64; 3], accel: [f64; 3], temp: f64) {
        self.soc.imu_sample(t, gyro, accel, temp);
    }
    // the RK3588's banks by Rockchip name (GPIO4_A2)
    fn set_gpio(&mut self, pin: &str, level: Option<bool>) -> Result<(), String> {
        if let Some(e) = self.soc.ext.as_mut() { if e.control(pin, level).is_some() { self.soc.dirty = true; return Ok(()); } }
        let (bank, n) = rk3588::gpio::parse_pin(pin).ok_or_else(|| format!("{pin}: not a pin (GPIO0_A0 to GPIO4_D7)"))?;
        self.soc.set_gpio_input(bank, n, level);
        Ok(())
    }
    fn report(&self, tag: &str) {
        let m = self;
        let pcs: Vec<String> = m.cpus.iter().zip(&m.state).map(|(c, s)| format!("{:#x}{}", c.pc, if *s == rk3588::CoreState::Off { "(off)" } else { "" })).collect();
        eprintln!("[{tag}] pc={} insns={} virtual={:.3}s irqs={} acknowledgements={} exceptions={}",pcs.join(","),m.instret(),m.now() as f64/1e9,m.irqs,m.soc.gic.acknowledges,m.exceptions);
        if !m.soc.unknown.is_empty(){eprintln!("[{tag}] unmapped MMIO: {:x?}",m.soc.unknown);}
        if let Some(bus) = m.soc.bus.as_ref() { eprintln!("[{tag}] {}", bus.report()); }
        if let Some(remote) = m.soc.remote.as_ref() { eprintln!("[{tag}] {}", remote.report()); }
        if let Some(bt) = m.soc.bt.as_ref() { eprintln!("[{tag}] {}", bt.report()); }
        if let Some(w) = m.soc.wifi_chip_ref() { eprintln!("[{tag}] {}", w.report()); }
        if let Some(u) = m.soc.usb_otg.as_ref() { eprintln!("[{tag}] {}", u.report()); }
        if let Some(f) = m.soc.world_feeds.as_ref() { if let Ok(mic) = f.mic.lock() { eprintln!("[{tag}] {}", mic.report()); } }
        if let Some(e) = m.soc.ext.as_ref() { for l in e.report() { eprintln!("[{tag}] {l}"); } }
        let mut sys: Vec<u32> = m.cpus.iter().flat_map(|c| c.sys.unknown.iter().copied()).collect();
        sys.sort_unstable(); sys.dedup();
        if !sys.is_empty(){eprintln!("[{tag}] unmodelled system registers: {:x?}",sys);}
        // the CM5 alone has no USB host in its DT (the Orange Pi 5's xHCI is there, unused)
        if m.board == rk3588::BoardModel::OrangePi5 {
            let usb: Vec<String> = m.soc.xhci.attached().iter().map(|d| format!("{d:?}")).collect();
            eprintln!("[{tag}] USB: {}", usb.join(", "));
        }
        if let Some(n) = m.soc.pcie.nvme.as_ref() { eprintln!("[{tag}] NVMe (M.2): {} reads, {} writes", n.reads, n.writes); }
        if m.soc.display.frames.get() > 0 { eprintln!("[{tag}] HDMI (firmware framebuffer): {} frames shown", m.soc.display.frames.get()); }
        if m.soc.vop2.frames > 0 { eprintln!("[{tag}] HDMI (VOP2): {} frames, {} shown, mode {:?}, EDID bytes read {}, SCMI calls {}", m.soc.vop2.frames, m.soc.vop2.shown.get(), m.soc.vop2.size(), m.soc.hdmi.ddc_reads, m.soc.scmi.calls); }
        else if m.soc.scmi.calls > 0 { eprintln!("[{tag}] SCMI calls {}, EDID bytes read {}", m.soc.scmi.calls, m.soc.hdmi.ddc_reads); }
        for (name, i) in [("headphones (ES8388, I2S1)", &m.soc.audio.i2s1), ("HDMI (I2S5)", &m.soc.audio.i2s5)] {
            if i.frames > 0 || i.underruns > 0 { eprintln!("[{tag}] audio {name}: {} frames at {} Hz, {} underruns", i.frames, i.rate, i.underruns); }
        }
    }
}

impl Screen for rk3588::Machine {
    fn shown_size(&self) -> Option<(u32, u32)> { self.soc.shown_size() }
    fn display_size(&self) -> (u32, u32) { self.soc.shown_size().unwrap_or((1280, 720)) }
    fn render(&self, out: &mut Vec<u8>) -> Option<(u32, u32)> { self.soc.render(out) }
    fn name(&self) -> &'static str { if let Some(e) = &self.soc.ext { return e.name(); } match self.board { rk3588::BoardModel::OrangePi5 => "sbc-emu: Orange Pi 5", rk3588::BoardModel::RadxaCm5 => "sbc-emu: Radxa CM5", rk3588::BoardModel::AsimovMcb => "sbc-emu: Asimov 1 MCB", rk3588::BoardModel::RadxaZero3 => "sbc-emu: Radxa Zero 3W", rk3588::BoardModel::Microduck => "sbc-emu: Microduck" } }
    fn key(&mut self, usage: u8, down: bool) { if let Some(e) = self.soc.ext.as_mut() { e.key(usage, down); } self.soc.usb.kbd.key(usage, down); self.soc.dirty = true; }
    fn type_byte(&mut self, b: u8) { self.soc.usb.kbd.type_byte(b); self.soc.dirty = true; }
    fn pointer(&mut self, buttons: u8, x: u16, y: u16, wheel: i8) { if let Some(e) = self.soc.ext.as_mut() { e.pointer(buttons, x, y, wheel); } self.soc.usb.tablet.pointer(buttons, x, y, wheel); self.soc.dirty = true; }
}

pub(crate) fn run(args:&[String])->ExitCode {
    match execute(args) {Ok(())=>ExitCode::SUCCESS,Err(e)=>{eprintln!("[orangepi5] {e}");ExitCode::FAILURE}}
}
fn execute(args:&[String])->Result<(),String> {
    serial_board::validate_options(args, &["--threads", "--dump-dtb", "--sd", "--gpu", "--net", "--smp", "--hdmi-mode", "--vnc", "--screenshot", "--usb-drive", "--nvme", "--audio-out", "--hdmi-audio-out", "--restore", "--snapshot"])?;
    let (multi,smp)=(threads(args)?,smp(args)?);
    // HDMI: the firmware's framebuffer at the monitor's preferred mode, unless --no-display
    if arg(args,"--hdmi-mode").is_some() && args.iter().any(|a|a=="--no-display") {return Err("--hdmi-mode and --no-display contradict each other".into());}
    let hdmi=match arg(args,"--hdmi-mode") {
        Some(spec)=>{
            let (w,h)=spec.split_once('x').ok_or("--hdmi-mode WxH")?;
            let (w,h)=(w.parse().map_err(|_|"--hdmi-mode WxH")?,h.parse().map_err(|_|"--hdmi-mode WxH")?);
            Some(rk3588::display::Mode::find(w,h).ok_or("--hdmi-mode: the emulated monitor offers 1280x720, 1920x1080 and 640x480")?)
        }
        None=>(!args.iter().any(|a|a=="--no-display")).then_some(rk3588::display::Mode::MODES[0]),
    };
    let gpu=arg(args,"--gpu").unwrap_or("none");
    if !["none","probe"].contains(&gpu) {return Err("--gpu accepts none (the default) or probe: the experimental Mali-G610 for Panthor and Mesa's Panfrost (GLES rendering, kmscube and glmark2 on HDMI)".into());}
    let net=net(args)?;
    let kernel=arg(args,"--kernel").map(std::fs::read).transpose().map_err(|e|e.to_string())?;
    // a snapshot has the kernel in its RAM
    let restore=arg(args,"--restore").is_some();
    if kernel.is_none() && arg(args,"--sd").is_none() && !restore { return Err("provide --kernel Image or --sd IMAGE".into()); }
    if kernel.is_none() && arg(args,"--initrd").is_some() { return Err("--initrd requires --kernel".into()); }
    let initrd=arg(args,"--initrd").map(std::fs::read).transpose().map_err(|e|e.to_string())?;
    let cmdline=arg(args,"--append").unwrap_or(rk3588::boot::DEFAULT_CMDLINE);
    let ram=serial_board::ram_bytes(args, if kernel.is_some() {256} else {1024})?;
    let config=RunConfig::from_args("orangepi5", args)?;
    let persist=args.iter().any(|a|a=="--sd-persist");
    let disk=arg(args,"--sd").map(|p|SharedDisk::open(p,persist).map_err(|e|format!("{p}: {e}"))).transpose()?;
    // the machine restored into is not booted first; when the guest reboots, a new one is
    let restored=std::cell::Cell::new(false);
    let make_machine=||->Result<rk3588::Machine,String>{
        let mut m=rk3588::Machine::with_cpus(ram,smp)?;
        m.gpu_probe=gpu=="probe";
        m.multi=multi;
        if let Some(mode)=hdmi { m.enable_hdmi(mode); }
        // --usb-drive IMAGE: a USB stick (copy-on-write; each boot starts from the image)
        // --nvme IMAGE: an NVMe SSD in the M.2 slot (copy-on-write; each boot starts from the image)
        if let Some(path)=arg(args,"--nvme") {
            m.attach_nvme(Box::new(crate::disk::CowFile::open(path).map_err(|e|format!("{path}: {e}"))?));
        }
        if let Some(path)=arg(args,"--usb-drive") {
            m.attach_usb_drive(Box::new(crate::disk::CowFile::open(path).map_err(|e|format!("{path}: {e}"))?));
        }
        match net { "none"=>{}, "lockstep"=>m.connect_wire(), _=>m.connect_network(net == "nat", false) }
        m.soc.mmc.card.disk=disk.clone().map(|d|Box::new(d) as Box<dyn emu_core::disk::Disk>);
        if restore && !restored.replace(true) {
            // nothing: the snapshot has it all
        } else if let Some(kernel)=kernel.as_ref() {
            rk3588::boot::boot_linux(&mut m,kernel,initrd.as_deref(),cmdline)?;
        } else if arg(args,"--sd").is_none() {
            return Err("the guest rebooted: give --kernel or --sd with --restore to boot it again".into());
        } else {
            let card=rk3588::boot::read_card(m.soc.mmc.card.disk.as_mut().ok_or("no SD image")?.as_mut())?;
            for note in &card.notes {eprintln!("[orangepi5 firmware] {note}");}
            let bootargs=image_cmdline(&card.cmdline,arg(args,"--append"));
            rk3588::boot::boot_linux(&mut m,&card.kernel,card.initrd.as_deref(),&bootargs)?;
        }
        if !args.iter().any(|a|a=="--no-jit") {m.enable_jit();}
        Ok(m)
    };
    if let Some(path)=arg(args,"--dump-dtb") {
        if restore {return Err("--dump-dtb: a restored machine is not booted from a device tree".into());}
        std::fs::write(path,&make_machine()?.dtb).map_err(|e|format!("{path}: {e}"))?;
    }
    eprintln!("[orangepi5] experimental RK3588S: {} core(s) ({} Cortex-A55, {} Cortex-A76), GICv3, UART2, microSD, Ethernet, USB (keyboard, tablet{}), HDMI ({}), audio (headphones, HDMI); emulated firmware, reduced DT",smp,smp.min(4),smp.saturating_sub(4),if arg(args,"--usb-drive").is_some() {", stick"} else {""},hdmi.map_or("off".to_string(),|m|format!("{}x{} framebuffer",m.width,m.height)));
    serial_board::run(config, make_machine)
}

/// The Microduck's RTC at power-on in a lock-step run (`Soc::rtc_unix`): 2027-01-01 00:00 UTC,
/// after the build time of Pollen's image (systemd will not run its clock before that).
const LOCKSTEP_RTC_UNIX: i64 = 1_798_761_600;

/// The Radxa Zero 3W (RK3566): Pollen Robotics' Microduck computer. Armbian from the microSD card
/// (`--sd`: the firmware's kernel, initramfs and armbianEnv.txt, a generated DT), or `--kernel`.
/// `--dynamixel HOST:PORT` wires UART2 (`/dev/ttyS2`, the robot's servo bus) to a TCP server as
/// raw bytes (duck-sim's `--tcp`, or socat to a real bus); `--dynamixel clocked:HOST:PORT` to
/// duck-sim's clocked link (`--sbc`), where the world runs on this machine's clock. Either way the
/// console is then UART3 (`ttyS3`). `--uart4 HOST:PORT`: UART4 (`ttyS4`) to a TCP server as raw
/// bytes, a second line out of the board (duck-sim's remote control).
pub(crate) fn run_zero3(args:&[String])->ExitCode {
    match execute_rk3566(args,rk3588::BoardModel::RadxaZero3) {Ok(())=>ExitCode::SUCCESS,Err(e)=>{eprintln!("[radxa-zero3] {e}");ExitCode::FAILURE}}
}
/// Pollen Robotics' Microduck as it ships: Seeed's RK3566 board with the V1.0 face board, booting
/// Pollen's own `microduck_yocto` image (`--emmc`, the `.wic` of a `microduck-face-board-v1`
/// release) from RAUC slot A (`--slot b` for B), as its U-Boot does. The servo bus is UART3
/// (`/dev/ttyS2` by the image's alias swap), the console UART2 (`ttyS3`); `--dynamixel` and
/// `--uart4` as on the Zero 3W.
pub(crate) fn run_microduck(args:&[String])->ExitCode {
    match execute_rk3566(args,rk3588::BoardModel::Microduck) {Ok(())=>ExitCode::SUCCESS,Err(e)=>{eprintln!("[microduck] {e}");ExitCode::FAILURE}}
}
fn execute_rk3566(args:&[String],board:rk3588::BoardModel)->Result<(),String> {
    let duck=board==rk3588::BoardModel::Microduck;
    let tag=board.id();
    serial_board::validate_options(args, &["--threads", "--dump-dtb", "--sd", "--emmc", "--slot", "--smp", "--dynamixel", "--lockstep-live", "--uart4", "--usb-device", "--usb-device-fwd", "--audio-out", "--wifi", "--wifi-fwd", "--wifi-nat", "--identity", "--camera-feed", "--restore", "--snapshot"])?;
    // the Microduck's USB-C port: --usb-device on plugs in a PC (it enumerates the gadget, takes an
    // address from the board's DHCP server and drives its NCM link); each --usb-device-fwd
    // tcp:|udp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT carries a host port to 192.168.42.1
    let mut usb_tcp=Vec::new(); let mut usb_udp=Vec::new();
    for (i,_) in args.iter().enumerate().filter(|(_,a)|*a=="--usb-device-fwd") {
        let spec=args.get(i+1).map_or("",String::as_str);
        let bad=||format!("--usb-device-fwd {spec}: expected tcp:|udp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT");
        if let Some(rest)=spec.strip_prefix("udp:") {
            let (host,guest)=crate::parse_hostfwd(&format!("tcp:{rest}")).ok_or_else(bad)?;
            usb_udp.push((std::net::UdpSocket::bind(host).map_err(|e|format!("--usb-device-fwd {host}: {e}"))?,guest));
        } else {
            let (host,guest)=crate::parse_hostfwd(spec).ok_or_else(bad)?;
            usb_tcp.push((std::net::TcpListener::bind(host).map_err(|e|format!("--usb-device-fwd {host}: {e}"))?,guest));
        }
        eprintln!("[{tag}] forwarding {spec} -> 192.168.42.1 over the USB-C link");
    }
    let usb_device=match arg(args,"--usb-device") {
        None=>!usb_tcp.is_empty()||!usb_udp.is_empty(),
        Some("on")=>true,
        Some("off") if usb_tcp.is_empty()&&usb_udp.is_empty()=>false,
        Some("off")=>return Err("--usb-device-fwd needs --usb-device on".into()),
        Some(_)=>return Err("--usb-device expects on or off".into()),
    };
    if usb_device && !duck {return Err("--usb-device: only the microduck board has the USB-C gadget port".into());}
    let usb_log=std::env::var("SBC_USB_LOG").is_ok_and(|v|v=="1");
    // the Microduck's Wi-Fi: --wifi ssid=NAME[,psk=PASS][,chan=N] puts an access point in range
    // (DHCP and DNS behind it, 192.168.4.0/24: the duck gets .15); each --wifi-fwd tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT
    // carries a host port to the duck over it, through a NAT to the host's network
    let wifi=arg(args,"--wifi").map(str::to_owned);
    let mut wifi_tcp=Vec::new();
    for (i,_) in args.iter().enumerate().filter(|(_,a)|*a=="--wifi-fwd") {
        let spec=args.get(i+1).map_or("",String::as_str);
        let (host,guest)=crate::parse_hostfwd(spec).ok_or_else(||format!("--wifi-fwd {spec}: expected tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT"))?;
        wifi_tcp.push((std::net::TcpListener::bind(host).map_err(|e|format!("--wifi-fwd {host}: {e}"))?,guest));
        eprintln!("[{tag}] forwarding {spec} -> the duck over Wi-Fi");
    }
    if (wifi.is_some()||!wifi_tcp.is_empty()) && !duck {return Err("--wifi: only the microduck board has the WQ9201S".into());}
    if !wifi_tcp.is_empty() && wifi.is_none() {return Err("--wifi-fwd needs --wifi ssid=...".into());}
    // --wifi-nat on: the duck reaches the host's network (and the internet) over Wi-Fi; off by
    // default, so the forwards come in and nothing goes out
    let wifi_nat=match arg(args,"--wifi-nat") {None|Some("off")=>false,Some("on")=>true,Some(_)=>return Err("--wifi-nat expects on or off".into())};
    if wifi_nat && wifi.is_none() {return Err("--wifi-nat needs --wifi ssid=...".into());}
    // --identity FILE: the duck's factory identity (OTP chip id, ID EEPROM label and setup code),
    // made at random into FILE the first time
    #[cfg(not(target_arch = "wasm32"))]
    let identity=match arg(args,"--identity") {
        Some(path) if duck => {
            let (id,made)=rk3588::duck_board::Identity::load_or_create(path).map_err(|e|format!("--identity {e}"))?;
            eprintln!("[identity] {} (serial {}){}: setup code {}", id.first_name(), id.serial(), if made {format!(", new, kept in {path}")} else {String::new()}, id.setup_code());
            Some(id)
        }
        Some(_) => return Err("--identity is the Microduck's".into()),
        None => None,
    };
    // --camera-feed tcp:HOST:PORT: what the duck's camera sees, its ToF measures and the NFC tag
    // held to it (duck-sim's world)
    #[cfg(not(target_arch = "wasm32"))]
    let camera_feed=match arg(args,"--camera-feed") {
        Some(spec) if duck => Some(rk3588::camera_feed::connect(spec)?),
        Some(_) => return Err("--camera-feed is the Microduck's".into()),
        None => None,
    };
    let slot=arg(args,"--slot").map_or(Ok('A'),|s|match s {"a"|"A"=>Ok('A'),"b"|"B"=>Ok('B'),_=>Err("--slot takes a or b".to_string())})?;
    let image=arg(args,"--emmc").or_else(||arg(args,"--sd"));
    let multi=threads(args)?;
    let smp=arg(args,"--smp").map_or(Ok(rk3588::rk3566::MAX_CPUS),|s|s.parse::<usize>().ok().filter(|n|(1..=rk3588::rk3566::MAX_CPUS).contains(n)).ok_or(format!("--smp takes 1..{}",rk3588::rk3566::MAX_CPUS)))?;
    let restore=arg(args,"--restore").is_some();
    let kernel=arg(args,"--kernel").map(std::fs::read).transpose().map_err(|e|e.to_string())?;
    if kernel.is_none() && image.is_none() && !restore { return Err(if duck {"provide --emmc IMAGE (a microduck-face-board-v1 .wic from microduck_yocto) or --kernel Image".into()} else {"provide --sd IMAGE (Armbian for the Radxa Zero 3) or --kernel Image".into()}); }
    if kernel.is_none() && arg(args,"--initrd").is_some() { return Err("--initrd requires --kernel".into()); }
    let initrd=arg(args,"--initrd").map(std::fs::read).transpose().map_err(|e|e.to_string())?;
    let bus=arg(args,"--dynamixel").map(str::to_owned);
    let uart4=arg(args,"--uart4").map(str::to_owned);
    let ram=serial_board::ram_bytes(args, 1024)?;
    let mut config=RunConfig::from_args(tag, args)?;
    // the world on the clocked bus follows this machine's clock: at the wall clock's pace while
    // the guest idles, never in fast-forward to make up a slow boot
    config.no_catch_up|=bus.as_deref().is_some_and(|a|a.starts_with("clocked:"));
    // --dynamixel lockstep: the servo bus is the lock-step kernel's port `dynamixel`, and the
    // world's other senses (the face board's IMU, the time of flight, the button) its signals
    let lockstep_bus=bus.as_deref()==Some("lockstep");
    let lockstep_on=config.lockstep.active();
    if lockstep_bus && !config.lockstep.active() {
        return Err("--dynamixel lockstep gives the servo bus to a lock-step kernel: give --lockstep ADDR (or --lockstep-replay FILE) too".into());
    }
    // --lockstep-live lets them be: the board tells the kernel its run does not repeat
    if config.lockstep.active() && !config.lockstep.live {
        for o in ["--camera-feed","--uart4","--usb-device-fwd","--wifi-fwd","--wifi-nat"] {
            if arg(args,o).is_some() || args.iter().any(|a|a==o) {
                return Err(format!("{o} cannot be used with lock-step: its host connection runs on the wall clock, and the run would not repeat (the world's senses come as the kernel's signals head_imu, tof and button with --dynamixel lockstep; --lockstep-live allows it, in a run that does not repeat)"));
            }
        }
    }
    let persist=args.iter().any(|a|a=="--sd-persist");
    let disk=image.map(|p|SharedDisk::open(p,persist).map_err(|e|format!("{p}: {e}"))).transpose()?;
    let restored=std::cell::Cell::new(false);
    let make_machine=||->Result<rk3588::Machine,String>{
        let mut m=rk3588::Machine::with_cpus(ram,smp)?;
        // lock-step: the RTC starts at the same time every run, not at the host's (a guest
        // reboot starts it there again); set_board makes the RK817 that keeps it
        if lockstep_on { m.soc.rtc_unix=Some(LOCKSTEP_RTC_UNIX); }
        m.set_board(board)?;
        m.multi=multi;
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(addr)=bus.as_deref() {
            let port:Box<dyn rk3588::rk3566::Port>=match addr.strip_prefix("clocked:") {
                _ if addr=="lockstep"=>Box::new(rk3588::rk3566::LockstepPort::new()),
                Some(a)=>Box::new(rk3588::rk3566::ClockedPort::connect(a)?),
                None=>Box::new(rk3588::rk3566::TcpPort::connect(addr)?),
            };
            m.attach_uart2(port);   // UART3 on the Microduck's own board (set_board)
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(addr)=uart4.as_deref() { m.attach_uart4(Box::new(rk3588::rk3566::TcpPort::connect_as(addr,"UART4")?)); }
        #[cfg(not(target_arch = "wasm32"))]
        if usb_device {
            let tcp=usb_tcp.iter().map(|(l,p)|Ok((l.try_clone().map_err(|e|e.to_string())?,*p))).collect::<Result<Vec<_>,String>>()?;
            let udp=usb_udp.iter().map(|(u,p)|Ok((u.try_clone().map_err(|e|e.to_string())?,*p))).collect::<Result<Vec<_>,String>>()?;
            m.attach_usb_pc(tcp,udp,usb_log)?;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(spec)=wifi.as_deref() {
            let tcp=wifi_tcp.iter().map(|(l,p)|Ok((l.try_clone().map_err(|e|e.to_string())?,*p))).collect::<Result<Vec<_>,String>>()?;
            m.attach_wifi(spec,tcp,wifi_nat,std::env::var("SBC_WIFI_LOG").is_ok()).map_err(|e|format!("--wifi {spec}: {e}"))?;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(id)=identity.clone() { m.set_identity(id); }
        #[cfg(not(target_arch = "wasm32"))]
        // lock-step: the world's senses come as the kernel's signals, into feeds nothing else fills
        // (with --lockstep-live, the camera feed's: its picture from the host, the senses still the kernel's)
        if let Some(feeds)=if lockstep_bus && duck {Some(camera_feed.clone().unwrap_or_default())} else {camera_feed.clone()} { m.set_world_feeds(feeds); }
        m.soc.mmc.card.disk=disk.clone().map(|d|Box::new(d) as Box<dyn emu_core::disk::Disk>);
        let console=if duck || bus.is_some() {rk3588::boot::DEFAULT_CMDLINE_RK3566_BUS} else {rk3588::boot::DEFAULT_CMDLINE_RK3566};
        if restore && !restored.replace(true) {
            // nothing: the snapshot has it all
        } else if let Some(kernel)=kernel.as_ref() {
            rk3588::boot::boot_linux(&mut m,kernel,initrd.as_deref(),arg(args,"--append").unwrap_or(console))?;
        } else if image.is_none() {
            return Err("the guest rebooted: give --kernel or --sd/--emmc with --restore to boot it again".into());
        } else {
            let d=m.soc.mmc.card.disk.as_mut().ok_or("no disk image")?.as_mut();
            let card=if duck {rk3588::boot::read_rauc_slot(d,slot)?} else {rk3588::boot::read_card_for(d,board,bus.is_some())?};
            for note in &card.notes {eprintln!("[{tag} firmware] {note}");}
            let bootargs=image_cmdline(&card.cmdline,arg(args,"--append"));
            rk3588::boot::boot_linux(&mut m,&card.kernel,card.initrd.as_deref(),&bootargs)?;
        }
        if !args.iter().any(|a|a=="--no-jit") {m.enable_jit();}
        Ok(m)
    };
    if let Some(path)=arg(args,"--dump-dtb") {
        if restore {return Err("--dump-dtb: a restored machine is not booted from a device tree".into());}
        std::fs::write(path,&make_machine()?.dtb).map_err(|e|format!("{path}: {e}"))?;
    }
    let busname=|a:&str|if a=="lockstep" {"the lock-step kernel (port dynamixel)".to_string()} else if a.starts_with("clocked:") {a.to_string()} else {format!("tcp:{a}")};
    if duck {
        eprintln!("[microduck] experimental Microduck (Seeed RK3566 board, face board V1.0): {smp} Cortex-A55, GICv3, UART2 (console), UART3 = servo bus{}, the eMMC image on the SD host; {} MiB; emulated firmware, reduced DT",
            bus.as_deref().map_or(" (nothing attached)".to_string(),|a|format!(" <-> {}",busname(a))),ram>>20);
    } else {
        eprintln!("[radxa-zero3] experimental Radxa Zero 3W (RK3566): {smp} Cortex-A55, GICv3, {}, microSD; {} MiB; emulated firmware, reduced DT",
            bus.as_deref().map_or("UART2 (console)".to_string(),|a|format!("UART2 = servo bus <-> {}, UART3 (console)",busname(a))),ram>>20);
    }
    serial_board::run(config, make_machine)
}

/// A board made outside this repository on the RK3566 (`rk3588::rk3566::Extension`), with the usual
/// options of a serial board: `--sd`, `--append`, `--script`, `--vnc`, `--screenshot`,
/// `--audio-out`, `--ram-mb`, `--smp`. `tree` makes the whole device tree from (RAM bytes, command
/// line); `device` makes the board's devices, once per boot.
pub fn run_rk3566_extension(
    args:&[String],tag:&'static str,cmdline:&str,
    tree:impl Fn(u64,&str)->Result<Vec<u8>,String>,
    device:impl Fn()->Box<dyn rk3588::rk3566::Extension>,
    own_options:&[&str],
)->Result<(),String> {
    let mut options=vec!["--threads","--dump-dtb","--sd","--smp","--audio-out","--vnc","--screenshot"];
    options.extend_from_slice(own_options);
    serial_board::validate_options(args,&options)?;
    let kernel=std::fs::read(arg(args,"--kernel").ok_or("--kernel Image is required")?).map_err(|e|format!("--kernel: {e}"))?;
    let ram=serial_board::ram_bytes(args,2048)?;
    let multi=threads(args)?;
    let max=rk3588::rk3566::MAX_CPUS;
    let smp=arg(args,"--smp").map_or(Ok(max),|s|s.parse::<usize>().ok().filter(|n|(1..=max).contains(n)).ok_or(format!("--smp takes 1..{max}")))?;
    let dtb=tree(ram as u64,arg(args,"--append").unwrap_or(cmdline))?;
    if let Some(path)=arg(args,"--dump-dtb") {std::fs::write(path,&dtb).map_err(|e|format!("{path}: {e}"))?;}
    let config=RunConfig::from_args(tag,args)?;
    let persist=args.iter().any(|a|a=="--sd-persist");
    let disk=arg(args,"--sd").map(|p|SharedDisk::open(p,persist).map_err(|e|format!("{p}: {e}"))).transpose()?;
    serial_board::run(config,||{
        let mut m=rk3588::Machine::with_cpus(ram,smp)?;
        m.set_board(rk3588::BoardModel::RadxaZero3)?;
        m.multi=multi;
        m.attach_extension(device());
        m.soc.mmc.card.disk=disk.clone().map(|d|Box::new(d) as Box<dyn emu_core::disk::Disk>);
        rk3588::boot::boot_linux_with_tree(&mut m,&kernel,dtb.clone())?;
        if !args.iter().any(|a|a=="--no-jit") {m.enable_jit();}
        Ok(m)
    })
}

/// --threads multi: a host thread per core (faster, not repeatable); single (default): turns
fn threads(args:&[String])->Result<bool,String> {
    match arg(args,"--threads") { None|Some("single")=>Ok(false), Some("multi")=>Ok(true), Some(_)=>Err("--threads single|multi".into()) }
}
/// --smp N: the first N cores (cores 0..3 are the A55s); all eight by default
fn smp(args:&[String])->Result<usize,String> {
    arg(args,"--smp").map_or(Ok(rk3588::MAX_CPUS),|s|s.parse::<usize>().ok().filter(|n|(1..=rk3588::MAX_CPUS).contains(n)).ok_or(format!("--smp takes 1..{}",rk3588::MAX_CPUS)))
}
fn net(args:&[String])->Result<&str,String> {
    let net=arg(args,"--net").unwrap_or("nat");
    if ["none","local","nat","lockstep"].contains(&net) {Ok(net)} else {Err("--net must be none, local, nat or lockstep".into())}
}

pub(crate) fn run_cm5(args:&[String])->ExitCode {
    match execute_cm5(args,rk3588::BoardModel::RadxaCm5) {Ok(())=>ExitCode::SUCCESS,Err(e)=>{eprintln!("[radxa-cm5] {e}");ExitCode::FAILURE}}
}
/// The CM5 on the Asimov 1's motion control board: six MCP2518FD CAN controllers on SPI
/// (`rk3588::asimov_mcb`).
pub(crate) fn run_asimov_mcb(args:&[String])->ExitCode {
    match execute_cm5(args,rk3588::BoardModel::AsimovMcb) {Ok(())=>ExitCode::SUCCESS,Err(e)=>{eprintln!("[asimov-mcb] {e}");ExitCode::FAILURE}}
}
/// The Radxa CM5 as a module on a carrier that adds nothing: Linux from `--kernel` (and
/// `--initrd`) on the debug UART (UART2, 1.5 Mbaud) and the module's Ethernet. Its eMMC is not
/// modelled; carriers (the Asimov 1's motion control board) build on this.
fn execute_cm5(args:&[String],board:rk3588::BoardModel)->Result<(),String> {
    let mcb=board==rk3588::BoardModel::AsimovMcb;
    // the carrier's chips are on every chip select: no room for loopbacks
    let options:&[&str]=if mcb {&["--threads", "--dump-dtb", "--net", "--smp", "--restore", "--snapshot", "--sd", "--can-log", "--cosim", "--can-record", "--can-replay"]} else {&["--threads", "--dump-dtb", "--net", "--smp", "--restore", "--snapshot", "--sd", "--spi-loopback"]};
    serial_board::validate_options(args, options)?;
    let (mut multi,smp,net)=(threads(args)?,smp(args)?,net(args)?);
    // lock-step runs repeat: the cores take turns on one thread
    let lockstep=arg(args,"--cosim").is_some()||arg(args,"--can-replay").is_some()||arg(args,"--lockstep").is_some()||arg(args,"--lockstep-replay").is_some();
    if lockstep {
        if multi && arg(args,"--threads").is_some() { return Err("lock-step (--lockstep, --cosim) runs the cores on one thread: leave out --threads multi".into()); }
        multi=false;
    }
    let loopbacks=spi_loopbacks(arg(args,"--spi-loopback"))?;
    let restore=arg(args,"--restore").is_some();
    let kernel=arg(args,"--kernel").map(std::fs::read).transpose().map_err(|e|e.to_string())?;
    if kernel.is_none() && !restore { return Err("provide --kernel Image (the CM5's eMMC is not modelled; --sd IMAGE is a card in the IO board's microSD slot, for the root filesystem)".into()); }
    if kernel.is_none() && arg(args,"--initrd").is_some() { return Err("--initrd requires --kernel".into()); }
    let initrd=arg(args,"--initrd").map(std::fs::read).transpose().map_err(|e|e.to_string())?;
    let cmdline=arg(args,"--append").unwrap_or(rk3588::boot::DEFAULT_CMDLINE);
    let ram=serial_board::ram_bytes(args, 1024)?;
    let config=RunConfig::from_args(board.id(), args)?;
    // --sd IMAGE: a card in the CM5 IO board's microSD slot (copy-on-write unless --sd-persist)
    let persist=args.iter().any(|a|a=="--sd-persist");
    let disk=arg(args,"--sd").map(|p|SharedDisk::open(p,persist).map_err(|e|format!("{p}: {e}"))).transpose()?;
    let restored=std::cell::Cell::new(false);
    let make_machine=||->Result<rk3588::Machine,String>{
        let mut m=rk3588::Machine::with_cpus(ram,smp)?;
        m.board=board;
        m.soc.mmc.card.disk=disk.clone().map(|d|Box::new(d) as Box<dyn emu_core::disk::Disk>);
        m.multi=multi;
        if mcb { m.soc.wire_asimov_mcb(); }
        for &(k,cs) in &loopbacks { m.soc.spi[k].devices[cs]=Some(Box::new(rk3588::spi::Loopback)); }
        match net { "none"=>{}, "lockstep"=>m.connect_wire(), _=>m.connect_network(net == "nat", false) }
        if restore && !restored.replace(true) {
            // nothing: the snapshot has it all
        } else if let Some(kernel)=kernel.as_ref() {
            rk3588::boot::boot_linux(&mut m,kernel,initrd.as_deref(),cmdline)?;
        } else {
            return Err("the guest rebooted: give --kernel with --restore to boot it again".into());
        }
        if !args.iter().any(|a|a=="--no-jit") {m.enable_jit();}
        Ok(m)
    };
    if let Some(path)=arg(args,"--dump-dtb") {
        if restore {return Err("--dump-dtb: a restored machine is not booted from a device tree".into());}
        std::fs::write(path,&make_machine()?.dtb).map_err(|e|format!("{path}: {e}"))?;
    }
    eprintln!("[{}] experimental Radxa CM5 (RK3588S2){}: {} core(s) ({} Cortex-A55, {} Cortex-A76), GICv3, UART2, Ethernet (GMAC1, {}); {} MiB; emulated firmware, reduced DT",
        board.id(),if mcb {" on the Asimov 1 motion control board, six MCP2518FD CAN buses"} else {""},smp,smp.min(4),smp.saturating_sub(4),net,ram>>20);
    serial_board::run(config, make_machine)
}

/// `--spi-loopback spi0.0,spi4.1`: the chip selects that get a loopback (MOSI wired to MISO,
/// a spidev in Linux): (index in `Soc::spi`, chip select).
fn spi_loopbacks(list:Option<&str>)->Result<Vec<(usize,usize)>,String> {
    let Some(list)=list else {return Ok(Vec::new())};
    list.split(',').map(|item|{
        let bad=||format!("--spi-loopback {item}: give BUS.CS, BUS one of {} and CS 0 or 1",rk3588::spi::NAMES.join(", "));
        let (bus,cs)=item.trim().split_once('.').ok_or_else(bad)?;
        let k=rk3588::spi::NAMES.iter().position(|n|*n==bus).ok_or_else(bad)?;
        let cs:usize=cs.parse().ok().filter(|c|*c<rk3588::spi::CHIP_SELECTS).ok_or_else(bad)?;
        Ok((k,cs))
    }).collect()
}

/// For SD image boots keep the image's root and console settings and append extra options.
fn image_cmdline(base: &str, extra: Option<&str>) -> String {
    match extra.map(str::trim).filter(|s| !s.is_empty()) {
        Some(extra) => format!("{base} {extra}"),
        None => base.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn image_arguments_preserve_root_and_console() {
        let base = "root=UUID=example rootwait console=ttyS2";
        assert_eq!(super::image_cmdline(base, Some("  loglevel=7  ")), format!("{base} loglevel=7"));
        assert_eq!(super::image_cmdline(base, Some("  ")), base);
        assert_eq!(super::image_cmdline(base, None), base);
    }

    #[test]
    fn spi_loopbacks_name_a_bus_and_chip_select() {
        assert_eq!(super::spi_loopbacks(Some("spi0.0,spi4.1")), Ok(vec![(0, 0), (2, 1)]));
        assert_eq!(super::spi_loopbacks(None), Ok(vec![]));
        for bad in ["spi2.0", "spi0.2", "spi0", "spi1.x"] { assert!(super::spi_loopbacks(Some(bad)).is_err(), "{bad}") }
    }

    /// The world's senses as lock-step signals reach the Microduck's face board: the head IMU,
    /// the 8x8 depth zones (clamped to what a zone holds) and the button; a wrong count is refused,
    /// and so is a sense the board has no feeds for.
    #[test]
    fn the_ducks_senses_come_as_signals() {
        use crate::serial_board::SerialBoard;
        let mut m = rk3588::Machine::with_cpus(128 << 20, 1).unwrap();
        m.set_board(rk3588::BoardModel::Microduck).unwrap();
        assert!(m.signal_in(0, "tof", &[0.0; 64]).is_err(), "no feeds yet");
        let feeds = rk3588::camera_feed::Feeds::default();
        m.set_world_feeds(feeds.clone());
        let names: Vec<_> = m.lockstep_signals_in().iter().map(|s| s.name).collect();
        assert!(["head_imu", "tof", "button"].iter().all(|n| names.contains(n)), "{names:?}");
        m.signal_in(5, "head_imu", &[1.0, 0.0, 0.0, 0.0, 0.1, 0.2, 0.3, 0.0, 0.0, 9.81]).unwrap();
        let head = feeds.head.lock().unwrap().clone().unwrap();
        assert_eq!((head.quat, head.gyro, head.accel), ([1.0, 0.0, 0.0, 0.0], [0.1, 0.2, 0.3], [0.0, 0.0, 9.81]));
        let mut zones = [500.0; 64];
        zones[0] = -3.0;
        zones[63] = 1e9;
        m.signal_in(6, "tof", &zones).unwrap();
        let depth = feeds.depth.lock().unwrap().unwrap();
        assert_eq!((depth[0], depth[1], depth[63]), (0, 500, 65535));
        m.signal_in(7, "button", &[1.0]).unwrap();
        assert!(feeds.button.load(std::sync::atomic::Ordering::Relaxed));
        let err = m.signal_in(8, "head_imu", &[1.0; 6]).unwrap_err();
        assert!(err.contains("expected 10 values"), "{err}");
    }
}
