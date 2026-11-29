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

    fn report(&self, tag: &str) {
        eprintln!(
            "[{tag}] pc={:#x} el={} insns={} virtual={:.3}s irqs={}",
            self.cpus[self.current_core()].pc,
            self.cpus[self.current_core()].el,
            self.instret(),
            self.now() as f64 / 1e9,
            self.interrupts,
        );
        if self.gpu_submissions() > 0 {
            eprintln!(
                "[{tag}] GPU: {} completed GPFIFO entries",
                self.gpu_submissions()
            );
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
    // (--camera takes no value)
    let valued: Vec<String> = args.iter().filter(|a| *a != "--camera").cloned().collect();
    serial_board::validate_options(
        &valued,
        &[
            "--usb-drive",
            "--camera-source",
            "--net",
            "--hostfwd",
            "--usb-serial",
            "--smp",
            "--rover-uart",
            "--uart-driver",
            "--bpmp",
            "--gpu",
            "--vnc",
            "--screenshot",
            "--threads",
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
    let gpu = match crate::arg(args, "--gpu") {
        None | Some("off") => false,
        Some("on") => true,
        Some(_) => return Err("--gpu expects on or off".into()),
    };
    let bpmp = match crate::arg(args, "--bpmp") {
        None => gpu,
        Some("off") if gpu => return Err("--gpu on requires BPMP".into()),
        Some("off") => false,
        Some("on") => true,
        Some(_) => return Err("--bpmp expects on or off".into()),
    };
    // --net nat|local plugs in a USB Ethernet adapter (none by default: the board's own Ethernet
    // is not modelled); --hostfwd tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT, repeatable, needs nat
    let net = match crate::arg(args, "--net") {
        None | Some("none") => None,
        Some("nat") => Some(true),
        Some("local") => Some(false),
        Some(_) => return Err("--net expects nat, local or none".into()),
    };
    let forwards = args
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "--hostfwd")
        .map(|(i, _)| {
            let spec = args.get(i + 1).map_or("", String::as_str);
            parse_hostfwd(spec).ok_or(format!("--hostfwd {spec}: expected tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !forwards.is_empty() && net != Some(true) {
        return Err("--hostfwd needs --net nat".into());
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
            parse_hostfwd(spec).ok_or(format!("--usb-device-fwd {spec}: expected tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT"))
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
    serial_board::run_with_io(
        config,
        || {
            let mut machine = Machine::with_uart_mode(ram, cores, high_speed_uart)?;
            if display {
                machine.enable_display();
            }
            if gpu {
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
                machine.connect_usb_network(nat, std::env::var_os("SBC_NET_LOG").is_some());
            }
            for &(host, guest) in &forwards {
                match machine.forward_tcp(host, guest) {
                    Ok(()) if !announced.get() => eprintln!("[{TAG}] forwarding {host} -> guest port {guest}"),
                    Ok(()) => {}
                    // after a reboot the old machine still holds the port while the new one starts
                    Err(e) if announced.get() => eprintln!("[{TAG}] --hostfwd after the reboot: {e}"),
                    Err(e) => return Err(format!("--hostfwd: {e}")),
                }
            }
            // --usb-serial HOST:PORT: a USB serial port (/dev/ttyACM0) whose bytes a TCP peer sends and reads
            if usb_serial.is_some() {
                machine.attach_usb_serial(emu_core::usb::Serial::new("Virtual USB Serial"));
            }
            if usb_device {
                machine.attach_usb_device_pc(std::env::var_os("SBC_NET_LOG").is_some());
                for &(host, guest) in &device_forwards {
                    match machine.forward_usb_device_tcp(host, guest) {
                        Ok(()) if !announced.get() => eprintln!("[{TAG}] forwarding {host} -> 192.168.55.1:{guest} over the USB device port"),
                        Ok(()) => {}
                        Err(e) if announced.get() => eprintln!("[{TAG}] --usb-device-fwd after the reboot: {e}"),
                        Err(e) => return Err(format!("--usb-device-fwd: {e}")),
                    }
                }
            }
            machine.multi = multi;
            let jit = machine.set_jit(!no_jit);
            if !announced.replace(true) {
                eprintln!(
                "[{TAG}] experimental Tegra234: {cores} Cortex-A78AE cores ({}, {}), GICv3, ARM timer and SBSA UART",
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

/// The TCP peer of `--usb-serial`: connected (and reconnected) in the background while it is
/// not listening, so the board does not wait for it; a peer that goes away only leaves the port idle.
struct UsbSerialLink {
    addr: Option<std::net::SocketAddr>,
    stream: Option<std::net::TcpStream>,
    next_try: std::time::Instant,
    said: bool,
}

impl UsbSerialLink {
    fn new(addr: Option<std::net::SocketAddr>) -> Self {
        Self { addr, stream: None, next_try: std::time::Instant::now(), said: false }
    }

    fn poll(&mut self, machine: &mut Machine) {
        use std::io::{Read, Write};
        let Some(addr) = self.addr else { return };
        let output = machine.take_usb_serial_output();
        if self.stream.is_none() {
            if std::time::Instant::now() < self.next_try {
                return;
            }
            self.next_try = std::time::Instant::now() + std::time::Duration::from_secs(1);
            match std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(200)) {
                Ok(s) if s.set_nonblocking(true).is_ok() => {
                    let _ = s.set_nodelay(true);
                    eprintln!("[{TAG}] USB serial connected to {addr}");
                    self.stream = Some(s);
                    self.said = false;
                }
                _ => {
                    if !self.said {
                        eprintln!("[{TAG}] USB serial: waiting for {addr}");
                        self.said = true;
                    }
                    return;
                }
            }
        }
        let Some(stream) = self.stream.as_mut() else { return };
        let busy = |e: &std::io::Error| matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted);
        let mut closed = false;
        // what the guest wrote; what a peer too slow to take it leaves is lost, as on a real line
        if !output.is_empty() {
            match stream.write(&output) {
                Ok(0) => closed = true,
                Ok(_) => {}
                Err(e) => closed = !busy(&e),
            }
        }
        // everything the peer has sent (up to 64 KiB a poll): polls are far apart while the guest is busy
        let mut buffer = [0; 4096];
        for _ in 0..16 {
            match stream.read(&mut buffer) {
                Ok(0) => closed = true,
                Ok(n) => {
                    machine.usb_serial_input(&buffer[..n]);
                    if n == buffer.len() {
                        continue;
                    }
                }
                Err(e) => closed |= !busy(&e),
            }
            break;
        }
        if closed {
            eprintln!("[{TAG}] USB serial: {addr} went away");
            self.stream = None;
        }
    }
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

/// QEMU's `--hostfwd` syntax, `tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT` (the host address
/// defaults to 127.0.0.1; the guest address is ignored: there is one guest).
fn parse_hostfwd(spec: &str) -> Option<(std::net::SocketAddr, u16)> {
    let (h, g) = spec.strip_prefix("tcp:")?.split_once('-')?;
    let (ha, hp) = h.rsplit_once(':')?;
    let gp = g.rsplit_once(':').map_or(g, |(_, p)| p).parse::<u16>().ok()?;
    let host = format!("{}:{hp}", if ha.is_empty() { "127.0.0.1" } else { ha }).parse().ok()?;
    Some((host, gp))
}

#[cfg(test)]
mod hostfwd_tests {
    #[test]
    fn hostfwd_specs() {
        let local: std::net::SocketAddr = "127.0.0.1:5000".parse().unwrap();
        assert_eq!(super::parse_hostfwd("tcp::5000-:5000"), Some((local, 5000)));
        assert_eq!(super::parse_hostfwd("tcp:127.0.0.1:5000-:80"), Some((local, 80)));
        assert_eq!(super::parse_hostfwd("udp::5000-:5000"), None);
        assert_eq!(super::parse_hostfwd("tcp::x-:5000"), None);
    }
}
