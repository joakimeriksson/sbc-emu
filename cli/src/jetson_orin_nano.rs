//! Jetson Orin Nano direct Linux boot through the headless serial runner.
use crate::{
    serial_board::{self, RunConfig, SerialBoard},
    vnc::Screen,
};
use sbc_machine::Machine as HostMachine;
use std::process::ExitCode;
use tegra234::{boot, Machine};

const TAG: &str = "jetson-orin-nano-4gb";

impl SerialBoard for Machine {
    fn host(&mut self) -> HostMachine<'_> {
        HostMachine::JetsonOrinNano(self)
    }

    fn now(&self) -> u64 {
        Machine::now(self)
    }

    fn instret(&self) -> u64 {
        Machine::instret(self)
    }

    fn screen(&mut self) -> Option<&mut dyn Screen> {
        Machine::display_size(self)?;
        Some(self)
    }

    fn capture_audio(&mut self) -> bool {
        self.capture_usb_audio()
    }

    fn take_audio(&mut self) -> (u32, Vec<i16>) {
        self.take_usb_audio()
    }

    fn report(&self, tag: &str) {
        eprintln!(
            "[{tag}] pc={:#x} el={} insns={} virtual={:.3}s irqs={}",
            self.cpus[self.current_core()].pc,
            self.cpus[self.current_core()].el,
            self.instret(),
            self.now() as f64 / 1e9,
            self.interrupts,
        );
        if std::env::var_os("SBC_UTLB_STATS").is_some() {
            // software-PAN kernels write a TTBR on every kernel entry and user access
            let (writes, scans) = self.cpus.iter().map(|c| c.utlb_ttbr_stats()).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
            eprintln!("[{tag}] TTBR writes: {writes}, micro-TLB scans: {scans}");
        }
        if self.gpu_submissions() > 0 {
            eprintln!(
                "[{tag}] GPU: {} completed GPFIFO entries",
                self.gpu_submissions()
            );
        }
        // SBC_JIT_STATS=1: the JIT counters, summed (flushes include the ones another core's
        // instruction-cache invalidation caused). Single-threaded, one JIT passes from core to
        // core; multi-threaded, each core has its own.
        if jit_stats_on(std::env::var("SBC_JIT_STATS").ok().as_deref()) {
            let js: Vec<&arm_a64::jit::Jit> = self.cpus.iter().filter_map(|c| c.jit.as_deref()).collect();
            let sum = |f: fn(&arm_a64::jit::Jit) -> u64| js.iter().map(|j| f(j)).sum::<u64>();
            eprintln!(
                "[{tag}] jit ({} for {} cores): {} blocks compiled, {} flushes ({} with the cache full), {} pages invalidated ({} blocks), IC IVAU: {} broadcast, {} skipped, {} block runs, {} code-page lanes claimed",
                if js.len() == 1 { "one JIT".to_string() } else { format!("{} JITs", js.len()) }, self.cpus.len(),
                sum(|j| j.compiled), sum(|j| j.flushes), sum(|j| j.full_flushes),
                sum(|j| j.inval_pages), sum(|j| j.inval_blocks), sum(|j| j.ivau_bcasts), sum(|j| j.ivau_skips), sum(|j| j.execs),
                self.cpus[0].code_lanes_claimed(),
            );
        }
    }
}

/// `SBC_JIT_STATS`: on for any value but empty or "0".
fn jit_stats_on(v: Option<&str>) -> bool {
    v.is_some_and(|v| !v.is_empty() && v != "0")
}

#[cfg(test)]
mod jit_stats_tests {
    #[test]
    fn jit_stats_switch() {
        for (v, on) in [(None, false), (Some(""), false), (Some("0"), false), (Some("1"), true), (Some("yes"), true)] {
            assert_eq!(super::jit_stats_on(v), on, "{v:?}");
        }
    }
}

impl Screen for Machine {
    fn shown_size(&self) -> Option<(u32, u32)> {
        self.display_size()
    }

    fn display_size(&self) -> (u32, u32) {
        tegra234::DISPLAY_SIZE
    }

    fn render(&self, out: &mut Vec<u8>) -> Option<(u32, u32)> {
        Machine::render(self, out)
    }

    fn name(&self) -> &'static str {
        "sbc-emu: Jetson Orin Nano"
    }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    match execute(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("[{TAG}] {err}");
            ExitCode::FAILURE
        }
    }
}

fn execute(args: &[String]) -> Result<(), String> {
    // (--camera and --usb-audio take no value)
    let valued: Vec<String> = args.iter().filter(|a| *a != "--camera" && *a != "--usb-audio").cloned().collect();
    serial_board::validate_options(
        &valued,
        &[
            "--usb-drive",
            "--camera-source",
            "--net",
            "--usb-net",
            "--hostfwd",
            "--usb-serial",
            "--audio-in",
            "--audio-out",
            "--smp",
            "--rover-uart",
            "--uart-driver",
            "--bpmp",
            "--gpu",
            "--vnc",
            "--screenshot",
            "--threads",
            "--wifi",
            "--usb-device",
            "--usb-device-fwd",
            "--usb-device-serial",
        ],
    )?;
    // --threads multi: a host thread per core (faster, not repeatable); single (default): turns
    let multi = match crate::arg(args, "--threads") {
        None | Some("single") => false,
        Some("multi") => true,
        Some(_) => return Err("--threads expects single or multi".into()),
    };
    let config = RunConfig::from_args(TAG, args)?;
    let display = config.vnc.is_some()
        || config.screenshot.is_some()
        || config
            .script
            .iter()
            .any(|line| line.starts_with("screenshot "));
    let cores = crate::arg(args, "--smp")
        .map_or(Ok(tegra234::AFFINITIES.len()), str::parse::<usize>)
        .map_err(|_| "invalid --smp")?;
    let high_speed_uart = match crate::arg(args, "--uart-driver") {
        None | Some("8250") => false,
        Some("tegra") => true,
        Some(_) => return Err("--uart-driver expects 8250 or tegra".into()),
    };
    // --gpu on: the GA10B as on a production module (secure boot, PMU, devfreq); qt: NVIDIA's QT
    // pre-silicon platform (non-secure falcons, no PMU)
    let (gpu, gpu_qt) = match crate::arg(args, "--gpu") {
        None | Some("off") => (false, false),
        Some("on") => (true, false),
        Some("qt") => (true, true),
        Some(_) => return Err("--gpu expects on, qt or off".into()),
    };
    let bpmp = match crate::arg(args, "--bpmp") {
        None => gpu || crate::arg(args, "--wifi").is_some() || matches!(crate::arg(args, "--net"), Some("nat" | "local")),
        Some("off") if gpu => return Err("--gpu on requires BPMP".into()),
        Some("off") => false,
        Some("on") => true,
        Some(_) => return Err("--bpmp expects on or off".into()),
    };
    // --net nat|local plugs the carrier's own Ethernet port (the RTL8111 on PCIe C8) into the
    // virtual network (none by default); --usb-net nat|local plugs a USB Ethernet adapter
    // (CDC-ECM) in, on a network of its own; --hostfwd tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT,
    // repeatable, needs nat (on the onboard port's network, else the adapter's, else the Wi-Fi's)
    let network = |flag: &str| match crate::arg(args, flag) {
        None | Some("none") => Ok(None),
        Some("nat") => Ok(Some(true)),
        Some("local") => Ok(Some(false)),
        Some(_) => Err(format!("{flag} expects nat, local or none")),
    };
    let net = network("--net")?;
    let usb_net = network("--usb-net")?;
    if net.is_some() && !bpmp {
        return Err("--net needs the BPMP (--bpmp on): PCIe power, clocks and resets".into());
    }
    let forwards = args
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "--hostfwd")
        .map(|(i, _)| {
            let spec = args.get(i + 1).map_or("", String::as_str);
            crate::parse_hostfwd(spec).ok_or(format!("--hostfwd {spec}: expected tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    // --wifi SSID[:PASSPHRASE]: a Wi-Fi card (BCM4350 on PCIe C1, the M.2 Key E slot) whose
    // virtual access point is SSID, open or WPA2-PSK; behind it the same virtual network as
    // --net (NAT unless --net local)
    let wifi = crate::arg(args, "--wifi").map(parse_wifi).transpose()?;
    if wifi.is_some() && !bpmp {
        return Err("--wifi needs the BPMP (--bpmp on): PCIe power, clocks and resets".into());
    }
    let wifi_nat = net != Some(false);
    let forward_nat = match (net, usb_net) {
        (Some(nat), _) => nat,
        (None, Some(nat)) => nat,
        (None, None) => wifi.is_some(),
    };
    if !forwards.is_empty() && !forward_nat {
        return Err("--hostfwd needs --net nat (or --usb-net nat, or --wifi without --net)".into());
    }
    // The ports are bound once for the whole run and each machine gets a clone: on a guest reboot
    // the serial runner builds the new machine while the old one still holds them.
    let forwards = crate::BoundForwards::bind("--hostfwd", forwards)?;
    for (host, guest) in forwards.specs() {
        eprintln!("[{TAG}] forwarding {host} -> guest port {guest}");
    }
    // --usb-device on: a PC plugged into the USB-C device-mode port; --usb-device-fwd forwards a
    // host port to the board's 192.168.55.1 over it, --usb-device-serial HOST:PORT listens for a
    // terminal on the gadget's serial port (both imply --usb-device on)
    let device_forwards = args
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "--usb-device-fwd")
        .map(|(i, _)| {
            let spec = args.get(i + 1).map_or("", String::as_str);
            crate::parse_hostfwd(spec).ok_or(format!("--usb-device-fwd {spec}: expected tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let device_serial: Option<std::net::SocketAddr> = crate::arg(args, "--usb-device-serial")
        .map(|a| a.parse().map_err(|_| "--usb-device-serial expects a numeric HOST:PORT"))
        .transpose()?;
    let usb_device = match crate::arg(args, "--usb-device") {
        None => !device_forwards.is_empty() || device_serial.is_some(),
        Some("on") => true,
        Some("off") if device_forwards.is_empty() && device_serial.is_none() => false,
        Some("off") => return Err("--usb-device-fwd and --usb-device-serial need --usb-device on".into()),
        Some(_) => return Err("--usb-device expects on or off".into()),
    };
    if usb_device && crate::arg(args, "--bpmp") == Some("off") {
        return Err("--usb-device needs BPMP (its clocks, reset and power domains)".into());
    }
    // bound once for the whole run, as the --hostfwd ports
    let device_forwards = crate::BoundForwards::bind("--usb-device-fwd", device_forwards)?;
    for (host, guest) in device_forwards.specs() {
        eprintln!("[{TAG}] forwarding {host} -> 192.168.55.1:{guest} over the USB device port");
    }
    let mut device_serial = DeviceSerial::open(device_serial)?;
    let ram = serial_board::ram_bytes(args, 4096)?;
    let read = |path: &str| std::fs::read(path).map_err(|err| format!("{path}: {err}"));
    let kernel = read(crate::arg(args, "--kernel").ok_or("expected --kernel IMAGE")?)?;
    let initrd = crate::arg(args, "--initrd").map(read).transpose()?;
    let cmdline = crate::arg(args, "--append").unwrap_or(boot::DEFAULT_CMDLINE);
    let no_jit = args.iter().any(|arg| arg == "--no-jit")
        || std::env::var("SBC_JIT").is_ok_and(|v| v == "0");
    let announced = std::cell::Cell::new(false);
    let mut rover = RoverLink::open(crate::arg(args, "--rover-uart"))?;
    let usb_serial: Option<std::net::SocketAddr> = crate::arg(args, "--usb-serial")
        .map(|a| a.parse().map_err(|_| "--usb-serial expects a numeric HOST:PORT"))
        .transpose()?;
    let mut serial = UsbSerialLink::new(usb_serial);
    // --usb-audio: a USB sound card; --audio-out FILE.wav keeps what it plays, --audio-in FILE.wav
    // is what its microphone hears (from its start in each recording; silence after it, and without it)
    let audio_in = crate::arg(args, "--audio-in").map(crate::wav::read_mono).transpose()?;
    let usb_audio = args.iter().any(|a| a == "--usb-audio");
    if !usb_audio && (audio_in.is_some() || crate::arg(args, "--audio-out").is_some()) {
        return Err("--audio-in and --audio-out need --usb-audio (the board's own audio is not modelled)".into());
    }
    serial_board::run_with_io(
        config,
        || {
            let mut machine = Machine::with_uart_mode(ram, cores, high_speed_uart)?;
            if display {
                machine.enable_display();
            }
            if gpu_qt {
                machine.enable_gpu_qt();
            } else if gpu {
                machine.enable_gpu();
            } else if bpmp {
                machine.enable_bpmp();
            }
            // --usb-drive IMAGE: a USB stick (copy-on-write; each boot starts from the image), as large
            // as its GPT says when the image was cut short after its last partition
            if let Some(path) = crate::arg(args, "--usb-drive") {
                machine.attach_usb_drive(Box::new(
                    crate::disk::CowFile::open(path).map_err(|e| format!("{path}: {e}"))?.fit_gpt(),
                ));
            }
            // --camera: a USB webcam (UVC, 640x480 YUYV, a test pattern); --camera-source SPEC feeds it
            if let Some(spec) = crate::arg(args, "--camera-source") {
                machine.attach_camera(emu_core::usb::Camera::with_source(crate::camera::start(spec)?));
            } else if args.iter().any(|a| a == "--camera") {
                machine.attach_camera(emu_core::usb::Camera::new());
            }
            if let Some(nat) = net {
                machine.connect_ethernet(nat, std::env::var_os("SBC_NET_LOG").is_some());
            }
            if let Some(nat) = usb_net {
                machine.connect_usb_network(nat, std::env::var_os("SBC_NET_LOG").is_some());
            }
            if let Some(network) = &wifi {
                machine.connect_wifi(vec![network.clone()], wifi_nat, std::env::var_os("SBC_NET_LOG").is_some());
            }
            for (listener, guest) in forwards.for_machine()? {
                machine.forward_tcp(listener, guest).map_err(|e| format!("--hostfwd: {e}"))?;
            }
            // --usb-serial HOST:PORT: a USB serial port (/dev/ttyACM0) whose bytes a TCP peer sends and reads
            if usb_serial.is_some() {
                machine.attach_usb_serial(emu_core::usb::Serial::new("Virtual USB Serial"));
            }
            if usb_audio {
                let mut audio = emu_core::usb::Audio::new();
                if let Some((rate, samples)) = audio_in.clone() {
                    audio.set_input(rate, samples);
                }
                machine.attach_usb_audio(audio);
            }
            if usb_device {
                machine.attach_usb_device_pc(std::env::var_os("SBC_NET_LOG").is_some());
                for (listener, guest) in device_forwards.for_machine()? {
                    machine.forward_usb_device_tcp(listener, guest).map_err(|e| format!("--usb-device-fwd: {e}"))?;
                }
            }
            machine.multi = multi;
            let jit = machine.set_jit(!no_jit);
            if !announced.replace(true) {
                eprintln!(
                "[{TAG}] experimental Tegra234: {cores} Cortex-A78AE cores ({}, {}), GICv3, ARM timer, SBSA UART and TCU",
                crate::cpu_backend(jit),
                if multi { "a host thread each" } else { "one host thread" },
            );
            }
            boot::boot_linux(&mut machine, &kernel, initrd.as_deref(), cmdline)?;
            Ok(machine)
        },
        |machine| {
            rover.poll(machine)?;
            serial.poll(machine);
            device_serial.poll(machine);
            Ok(())
        },
    )
}

// Bound queued bytes separately from the guest-visible UART FIFO.
const UART_QUEUE_LIMIT: usize = 64 * 1024;

enum RoverUart {
    Detached,
    Loopback,
    Tcp(std::net::TcpStream),
}

struct RoverLink {
    mode: RoverUart,
    transmit: std::collections::VecDeque<u8>,
    receive: std::collections::VecDeque<u8>,
}

impl RoverLink {
    fn open(spec: Option<&str>) -> Result<Self, String> {
        let mode = match spec {
            None => RoverUart::Detached,
            Some("loopback") => RoverUart::Loopback,
            Some(address) => {
                let address = address.parse().map_err(|_| {
                    "--rover-uart expects loopback or a numeric HOST:PORT".to_owned()
                })?;
                let stream = std::net::TcpStream::connect_timeout(
                    &address,
                    std::time::Duration::from_secs(3),
                )
                .map_err(|error| format!("rover UART {address}: {error}"))?;
                stream
                    .set_nonblocking(true)
                    .map_err(|error| format!("rover UART: {error}"))?;
                stream
                    .set_nodelay(true)
                    .map_err(|error| format!("rover UART: {error}"))?;
                RoverUart::Tcp(stream)
            }
        };
        Ok(Self {
            mode,
            transmit: Default::default(),
            receive: Default::default(),
        })
    }

    fn poll(&mut self, machine: &mut Machine) -> Result<(), String> {
        use std::io::{Read, Write};

        let output = machine.take_rover_uart_output();
        match &mut self.mode {
            RoverUart::Detached => return Ok(()),
            RoverUart::Loopback => Self::enqueue(&mut self.receive, output)?,
            RoverUart::Tcp(stream) => {
                Self::enqueue(&mut self.transmit, output)?;
                if !self.transmit.is_empty() {
                    match stream.write(self.transmit.as_slices().0) {
                        Ok(0) => return Err("rover UART peer closed".into()),
                        Ok(bytes) => {
                            self.transmit.drain(..bytes);
                        }
                        Err(error) if Self::retry(&error) => {}
                        Err(error) => return Err(format!("rover UART send: {error}")),
                    }
                }

                let mut buffer = [0; 4096];
                let limit = buffer.len().min(UART_QUEUE_LIMIT - self.receive.len());
                if limit != 0 {
                    match stream.read(&mut buffer[..limit]) {
                        Ok(0) => return Err("rover UART peer closed".into()),
                        Ok(bytes) => self.receive.extend(&buffer[..bytes]),
                        Err(error) if Self::retry(&error) => {}
                        Err(error) => return Err(format!("rover UART receive: {error}")),
                    }
                }
            }
        }
        while let Some(&byte) = self.receive.front() {
            if !machine.rover_uart_input(byte) {
                break;
            }
            self.receive.pop_front();
        }
        Ok(())
    }

    fn enqueue(queue: &mut std::collections::VecDeque<u8>, bytes: Vec<u8>) -> Result<(), String> {
        if bytes.len() > UART_QUEUE_LIMIT - queue.len() {
            return Err("rover UART peer did not drain its byte queue".into());
        }
        queue.extend(bytes);
        Ok(())
    }

    fn retry(error: &std::io::Error) -> bool {
        matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
        )
    }
}

/// The guest's side of `--usb-serial`: the board's USB serial port (a test drives the link with
/// the bare device).
trait SerialPort {
    /// what the guest wrote since the last call
    fn take_output(&mut self) -> Vec<u8>;
    /// how many bytes `input` keeps now
    fn room(&self) -> usize;
    fn input(&mut self, bytes: &[u8]);
}

impl SerialPort for Machine {
    fn take_output(&mut self) -> Vec<u8> { self.take_usb_serial_output() }
    fn room(&self) -> usize { self.usb_serial_room() }
    fn input(&mut self, bytes: &[u8]) { self.usb_serial_input(bytes) }
}

/// What the guest wrote and the peer has not taken yet, at most (the port holds as much again).
const USB_SERIAL_UNSENT: usize = 64 * 1024;

/// The TCP peer of `--usb-serial`. The connect runs on a helper thread, retried every second while
/// no peer listens, so a peer that is down or drops SYNs never holds up the board; a peer that goes
/// away only leaves the port idle.
struct UsbSerialLink {
    addr: Option<std::net::SocketAddr>,
    connect: fn(std::net::SocketAddr) -> std::io::Result<std::net::TcpStream>,
    stream: Option<std::net::TcpStream>,
    /// the helper thread's result, while it connects
    connecting: Option<std::sync::mpsc::Receiver<std::io::Result<std::net::TcpStream>>>,
    next_try: std::time::Instant,
    said: bool,
    /// what the guest wrote and the peer has not taken yet: sent first, before more is taken
    unsent: std::collections::VecDeque<u8>,
}

impl UsbSerialLink {
    fn new(addr: Option<std::net::SocketAddr>) -> Self {
        Self::with_connect(addr, |a| std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_secs(2)))
    }

    fn with_connect(
        addr: Option<std::net::SocketAddr>,
        connect: fn(std::net::SocketAddr) -> std::io::Result<std::net::TcpStream>,
    ) -> Self {
        Self {
            addr,
            connect,
            stream: None,
            connecting: None,
            next_try: std::time::Instant::now(),
            said: false,
            unsent: Default::default(),
        }
    }

    /// The peer, once connected. Until then each call only starts a connect on a helper thread
    /// (one at a time, at most one a second) or picks up its result: it never waits.
    fn stream(&mut self) -> Option<&mut std::net::TcpStream> {
        use std::sync::mpsc::TryRecvError;
        let addr = self.addr?;
        if self.stream.is_none() {
            if let Some(result) = &self.connecting {
                let result = match result.try_recv() {
                    Err(TryRecvError::Empty) => return None,
                    Err(TryRecvError::Disconnected) => Err(std::io::ErrorKind::ConnectionAborted.into()),
                    Ok(result) => result,
                };
                self.connecting = None;
                match result.and_then(|s| s.set_nonblocking(true).map(|()| s)) {
                    Ok(s) => {
                        let _ = s.set_nodelay(true);
                        eprintln!("[{TAG}] USB serial connected to {addr}");
                        self.stream = Some(s);
                        self.said = false;
                    }
                    Err(_) if !std::mem::replace(&mut self.said, true) => {
                        eprintln!("[{TAG}] USB serial: waiting for {addr}");
                    }
                    Err(_) => {}
                }
            } else if std::time::Instant::now() >= self.next_try {
                self.next_try = std::time::Instant::now() + std::time::Duration::from_secs(1);
                let (tx, rx) = std::sync::mpsc::channel();
                let connect = self.connect;
                let spawned = std::thread::Builder::new()
                    .name("usb-serial-connect".into())
                    .spawn(move || { let _ = tx.send(connect(addr)); });
                if spawned.is_ok() {
                    self.connecting = Some(rx);
                }
            }
        }
        self.stream.as_mut()
    }

    fn poll(&mut self, port: &mut impl SerialPort) {
        use std::io::{Read, Write};
        if self.addr.is_none() {
            return;
        }
        if self.stream().is_none() {
            // nobody on the line: what the guest writes meanwhile is lost
            port.take_output();
            return;
        }
        if self.unsent.is_empty() {
            self.unsent.extend(port.take_output());
        }
        let Some(stream) = self.stream.as_mut() else { return };
        let busy = |e: &std::io::Error| matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted);
        let mut closed = false;
        // what the guest wrote, as far as the peer takes it; the rest waits for the next poll, and
        // meanwhile the port holds what the guest writes next (up to its own 64 KiB)
        while !self.unsent.is_empty() && !closed {
            match stream.write(self.unsent.as_slices().0) {
                Ok(0) => closed = true,
                Ok(n) => { self.unsent.drain(..n); }
                Err(e) if busy(&e) => break,
                Err(_) => closed = true,
            }
        }
        debug_assert!(self.unsent.len() <= USB_SERIAL_UNSENT);
        // what the peer sent, as much as the port has room for (up to 64 KiB a poll: polls are far
        // apart while the guest is busy); the rest stays in the socket, which holds the peer back
        let mut buffer = [0; 4096];
        for _ in 0..16 {
            let room = port.room().min(buffer.len());
            if room == 0 || closed {
                break;
            }
            match stream.read(&mut buffer[..room]) {
                Ok(0) => closed = true,
                Ok(n) => {
                    port.input(&buffer[..n]);
                    if n == room {
                        continue;
                    }
                }
                Err(e) => closed |= !busy(&e),
            }
            break;
        }
        if closed {
            eprintln!("[{TAG}] USB serial: {} went away", self.addr.unwrap());
            self.stream = None;
            self.unsent.clear();
        }
    }
}

/// `--wifi SSID[:PASSPHRASE]`: the access point (WPA2-PSK with a passphrase of 8 to 63
/// characters, open without one).
fn parse_wifi(spec: &str) -> Result<tegra234::WifiNetwork, String> {
    let (ssid, psk) = match spec.split_once(':') {
        Some((ssid, pass)) => (ssid, Some(pass)),
        None => (spec, None),
    };
    if ssid.is_empty() || ssid.len() > 32 {
        return Err(format!("--wifi {spec}: the SSID must be 1 to 32 bytes"));
    }
    if psk.is_some_and(|p| !(8..=63).contains(&p.len())) {
        return Err("--wifi: a WPA2 passphrase has 8 to 63 characters".into());
    }
    Ok(tegra234::WifiNetwork {
        ssid: ssid.into(),
        bssid: [0x02, 0x5b, 0xc0, 0xa9, 0x00, 0x01],
        psk: psk.map(Into::into),
    })
}

/// The terminal on the gadget's serial port (`--usb-device-serial`): the PC's `/dev/ttyACM0`
/// as a TCP listener; one client at a time types into the board's `/dev/ttyGS0` and reads it.
/// The PC reads the port only while a client is attached and has taken what it read, so the
/// board's output waits in the gadget meanwhile instead of piling up or getting lost.
struct DeviceSerial {
    listener: Option<std::net::TcpListener>,
    client: Option<std::net::TcpStream>,
    /// typed before the PC had the port
    pending: Vec<u8>,
    /// the board's output the client has not taken yet: sent first, before more is taken
    unsent: std::collections::VecDeque<u8>,
}

impl DeviceSerial {
    fn open(addr: Option<std::net::SocketAddr>) -> Result<Self, String> {
        let listener = addr
            .map(|a| {
                let l = std::net::TcpListener::bind(a).map_err(|e| format!("--usb-device-serial {a}: {e}"))?;
                l.set_nonblocking(true).map_err(|e| format!("--usb-device-serial: {e}"))?;
                eprintln!("[{TAG}] the USB device port's serial line listens on {a}");
                Ok::<_, String>(l)
            })
            .transpose()?;
        Ok(Self { listener, client: None, pending: Vec::new(), unsent: Default::default() })
    }

    fn poll(&mut self, machine: &mut Machine) {
        use std::io::{Read, Write};
        let Some(listener) = &self.listener else { return };
        if let Ok((s, peer)) = listener.accept() {
            if s.set_nonblocking(true).is_ok() {
                let _ = s.set_nodelay(true);
                eprintln!("[{TAG}] USB device serial: {peer} connected");
                self.client = Some(s);
            }
        }
        // (every poll: a rebooted board has a new PC)
        machine.set_usb_device_serial_open(self.client.is_some());
        let Some(client) = self.client.as_mut() else { return };
        let busy = |e: &std::io::Error| matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted);
        let mut closed = false;
        if self.unsent.is_empty() {
            self.unsent.extend(machine.take_usb_device_serial_output());
        }
        // as much as the client takes; the rest waits for the next poll
        while !self.unsent.is_empty() && !closed {
            match client.write(self.unsent.as_slices().0) {
                Ok(0) => closed = true,
                Ok(n) => { self.unsent.drain(..n); }
                Err(e) if busy(&e) => break,
                Err(_) => closed = true,
            }
        }
        let mut buffer = [0; 4096];
        match client.read(&mut buffer) {
            Ok(0) => closed = true,
            Ok(n) => self.pending.extend_from_slice(&buffer[..n]),
            Err(e) => closed |= !busy(&e),
        }
        if !self.pending.is_empty() && machine.usb_device_serial_input(&self.pending) {
            self.pending.clear();
        }
        self.pending.truncate(64 * 1024);
        if closed {
            eprintln!("[{TAG}] USB device serial: the client went away");
            self.client = None;
            self.unsent.clear();
            machine.set_usb_device_serial_open(false);
        }
    }
}

#[cfg(test)]
mod usb_serial_tests {
    use super::{SerialPort, UsbSerialLink};
    use emu_core::usb::{Serial, UsbDevice};
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    impl SerialPort for Serial {
        fn take_output(&mut self) -> Vec<u8> { self.take_tx() }
        fn room(&self) -> usize { Serial::room(self) }
        fn input(&mut self, bytes: &[u8]) { self.push_rx(bytes) }
    }

    /// A port that cdc-acm configured and a program opened.
    fn open_port() -> Serial {
        let mut d = Serial::new("test");
        assert!(d.setup([0x00, 9, 1, 0, 0, 0, 0, 0]));
        assert!(d.setup([0x21, 0x22, 3, 0, 0, 0, 0, 0]));
        d
    }

    /// A peer that is slow to answer (down, or dropping SYNs) must not hold up the run loop: the
    /// connect used to run on it, 200 ms out of every second.
    #[test]
    fn a_slow_connect_does_not_hold_up_the_board() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut link = UsbSerialLink::with_connect(Some(listener.local_addr().unwrap()), |a| {
            std::thread::sleep(Duration::from_millis(400));
            std::net::TcpStream::connect(a)
        });
        let mut port = open_port();
        let start = Instant::now();
        for _ in 0..20 {
            link.poll(&mut port);
        }
        assert!(start.elapsed() < Duration::from_millis(100), "polls waited {:?} for the connect", start.elapsed());
        let deadline = Instant::now() + Duration::from_secs(10);
        while link.stream().is_none() {
            assert!(Instant::now() < deadline, "the background connect never finished");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Bytes both ways are held back, not lost, when the other side is slower.
    #[test]
    fn a_fast_peer_is_held_back_and_a_slow_one_gets_everything() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut link = UsbSerialLink::new(Some(listener.local_addr().unwrap()));
        let mut port = open_port();
        let deadline = Instant::now() + Duration::from_secs(10);
        while link.stream().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let (mut peer, _) = listener.accept().unwrap();
        // peer to guest: 200 KiB, three times what the port holds; the guest reads it all
        let sent: Vec<u8> = (0..200 * 1024).map(|i| (i % 251) as u8).collect();
        let writer = {
            let mut peer = peer.try_clone().unwrap();
            let sent = sent.clone();
            std::thread::spawn(move || peer.write_all(&sent).unwrap())
        };
        let mut got = Vec::new();
        while got.len() < sent.len() {
            assert!(Instant::now() < deadline, "got {} of {} bytes", got.len(), sent.len());
            link.poll(&mut port);
            while let Some(b) = port.data_in(1, 512) {
                got.extend(b);
            }
        }
        writer.join().unwrap();
        assert!(got == sent, "the guest read every byte, in order");
        // guest to peer: the guest writes until the socket is full and the link keeps a remainder;
        // the peer, reading only then, gets every byte
        let mut out = Vec::new();
        while link.unsent.is_empty() {
            assert!(out.len() < 64 << 20, "the socket never filled");
            let chunk: Vec<u8> = (out.len()..out.len() + 32 * 1024).map(|i| (i % 241) as u8).collect();
            for packet in chunk.chunks(512) {
                port.data_out(2, packet);
            }
            out.extend(chunk);
            link.poll(&mut port);
        }
        let mut received = Vec::new();
        peer.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
        while received.len() < out.len() {
            assert!(Instant::now() < deadline, "the peer got {} of {} bytes", received.len(), out.len());
            let mut b = [0; 65536];
            if let Ok(n) = peer.read(&mut b) {
                received.extend_from_slice(&b[..n]);
            }
            link.poll(&mut port);
        }
        assert!(received == out, "the peer got every byte, in order");
    }
}
