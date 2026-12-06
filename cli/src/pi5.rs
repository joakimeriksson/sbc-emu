//! Raspberry Pi 5 (BCM2712) adapter: the console on the debug UART (ttyAMA10), boot like the
//! firmware from an SD card image (`config.txt` with its `[pi5]` sections, `cmdline.txt`,
//! `kernel_2712.img`, `initramfs_2712`, `bcm2712-rpi-5-b.dtb`) or a kernel and the board's
//! device tree given directly (`--kernel Image --dtb bcm2712-rpi-5-b.dtb [--initrd FILE]`).
//! The RP1 behind `pcie2`: its Ethernet on sbc-net's virtual network (`--net nat|local|none`,
//! `--hostfwd`), its USB hosts with the emulated keyboard and tablet, its GPIO lines (the
//! script's `gpio GPIOn 1|0|float`).
use crate::{arg, serial_board::{self, RunConfig, SerialBoard}};
use bcm2712::{boot, Machine};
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
    fn save(&self) -> Result<Vec<u8>, String> { Machine::save(self) }
    fn restore(&mut self, file: &[u8]) -> Result<(), String> { Machine::restore(self, file) }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    match execute(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[pi5] {e}");
            ExitCode::FAILURE
        }
    }
}

fn execute(args: &[String]) -> Result<(), String> {
    serial_board::validate_options(args, &["--sd", "--dtb", "--threads", "--seed", "--restore", "--snapshot", "--net", "--hostfwd"])?;
    // the RP1's Ethernet on the virtual network: nat (default), local (gateway, DHCP and DNS
    // only) or none; --hostfwd relays host TCP ports into the guest (with nat)
    let net = arg(args, "--net").unwrap_or("nat");
    if !["nat", "local", "none"].contains(&net) { return Err(format!("--net {net}: nat, local or none")); }
    let mut specs = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if a != "--hostfwd" { continue; }
        let spec = args.get(i + 1).map(String::as_str).unwrap_or("");
        specs.push(crate::parse_hostfwd(spec).ok_or(format!("--hostfwd {spec}: expected tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT"))?);
    }
    if !specs.is_empty() && net != "nat" { return Err("--hostfwd needs --net nat".into()); }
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
    let config = RunConfig::from_args("pi5", args)?;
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
        let (k, d, i, c) = match (&kernel, disk.clone()) {
            (Some(k), _) => (k.clone(), dtb.clone().unwrap_or_default(), initrd.clone(), append.clone().unwrap_or_else(|| boot::DEFAULT_CMDLINE.to_string())),
            (None, Some(mut d)) => {
                let (b, stock) = boot::read_sd_boot(&mut d)?;
                if !announced.get() { for n in &b.notes { eprintln!("[pi5] firmware: {n}"); } }
                // --dtb overrides the partition's tree (a newer one, a modified one)
                (b.kernel, dtb.clone().unwrap_or(stock), b.initramfs, append.clone().unwrap_or(b.cmdline))
            }
            (None, None) => return Err("nothing to boot".into()),
        };
        if let Some(d) = disk.clone() { m.attach_sd(Box::new(d)); }
        if net != "none" { m.connect_network(net == "nat", trace_net); }
        for (listener, guest) in forwards.for_machine()? { m.forward_tcp(listener, guest)?; }
        if !announced.get() {
            eprintln!(
                "[pi5] {} (BCM2712, revision {:x}): {smp} Cortex-A76 core(s) ({}, {}), {} MiB RAM, GIC-400, generic timer at 54 MHz, \
                 debug UART (PL011, ttyAMA10), mailbox, SD card on the SDHCI{}, RNG200, thermal sensor, watchdog; \
                 PCIe to the RP1: Ethernet ({}), USB (keyboard, tablet), GPIO; no RP1 I2C/SPI/UARTs, Wi-Fi, Bluetooth or display yet",
                bcm2712::MODEL, m.revision, crate::cpu_backend(jit), if multi { "a host thread each" } else { "one host thread" }, ram >> 20,
                if disk.is_some() { "" } else { " (no card)" }, if net == "none" { "no network".to_string() } else { format!("--net {net}") },
            );
            for (host, guest) in forwards.specs() { eprintln!("[pi5] forwarding {host} -> guest port {guest}"); }
        }
        let missing = boot::boot_linux(&mut m, &k, &d, i.as_deref(), &c)?;
        if !announced.replace(true) && !missing.is_empty() {
            eprintln!("[pi5] this device tree lacks nodes the stock one has (left as they are): {}", missing.join(" "));
        }
        Ok(m)
    };
    serial_board::run(config, make_machine)
}
