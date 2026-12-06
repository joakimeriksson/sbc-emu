//! The Raspberry Pi 5 (BCM2712): Linux from `--kernel` (and `--initrd`) on the debug UART
//! (`uart10`, ttyAMA10), with the RP1 behind `pcie2`: Ethernet on sbc-net's virtual network
//! (`--net nat|local|none`, `--hostfwd`), the two USB hosts (a keyboard and a tablet plugged
//! in), the GPIO lines (the `gpio` script command). The SD card is not modelled yet.
use crate::{arg, serial_board::{self, RunConfig, SerialBoard}};
use bcm2712::{boot, CoreState, Machine};
use sbc_machine::Machine as HostMachine;
use std::process::ExitCode;

const TAG: &str = "pi5";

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
    fn report(&self, tag: &str) {
        let pcs: Vec<String> = self.cpus.iter().zip(&self.state).map(|(c, s)| format!("{:#x}{}", c.pc, if *s == CoreState::Off { "(off)" } else { "" })).collect();
        eprintln!("[{tag}] pc={} insns={} virtual={:.3}s irqs={} exceptions={}", pcs.join(","), self.instret(), self.now() as f64 / 1e9, self.irqs, self.exceptions);
        if !self.soc.unknown.is_empty() { eprintln!("[{tag}] unmodelled peripheral pages accessed: {:x?}", self.soc.unknown); }
        let rp1 = &self.soc.pcie.rp1;
        if !rp1.unknown.is_empty() { eprintln!("[{tag}] unmodelled RP1 pages accessed (BAR1 offsets): {:x?}", rp1.unknown); }
        eprintln!("[{tag}] ethernet: {} frames sent, {} received", rp1.gem.tx_frames, rp1.gem.rx_frames);
        let mut sys: Vec<u32> = self.cpus.iter().flat_map(|c| c.sys.unknown.iter().copied()).collect();
        sys.sort_unstable();
        sys.dedup();
        if !sys.is_empty() { eprintln!("[{tag}] unmodelled system registers: {sys:x?}"); }
    }
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    match execute(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => { eprintln!("[{TAG}] {e}"); ExitCode::FAILURE }
    }
}

fn execute(args: &[String]) -> Result<(), String> {
    serial_board::validate_options(args, &["--smp", "--dump-dtb", "--restore", "--snapshot", "--net", "--hostfwd"])?;
    let net = arg(args, "--net").unwrap_or("nat");
    if !matches!(net, "nat" | "local" | "none") { return Err(format!("--net {net}: nat, local or none")); }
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
    let restore = arg(args, "--restore").is_some();
    let kernel = arg(args, "--kernel").map(std::fs::read).transpose().map_err(|e| e.to_string())?;
    if kernel.is_none() && !restore { return Err("provide --kernel Image (gunzip kernel_2712.img; the SD card is not modelled yet)".into()); }
    if kernel.is_none() && arg(args, "--initrd").is_some() { return Err("--initrd requires --kernel".into()); }
    let initrd = arg(args, "--initrd").map(std::fs::read).transpose().map_err(|e| e.to_string())?;
    let cmdline = arg(args, "--append").unwrap_or(boot::DEFAULT_CMDLINE);
    let ram = serial_board::ram_bytes(args, 2048)?;
    let config = RunConfig::from_args(TAG, args)?;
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
        if !args.iter().any(|a| a == "--no-jit") { m.enable_jit(); }
        if net != "none" { m.connect_network(net == "nat", trace_net); }
        for &(host, guest_port) in &forwards { m.forward_tcp(host, guest_port)?; }
        Ok(m)
    };
    if let Some(path) = arg(args, "--dump-dtb") {
        if restore { return Err("--dump-dtb: a restored machine is not booted from a device tree".into()); }
        std::fs::write(path, &make_machine()?.dtb).map_err(|e| format!("{path}: {e}"))?;
    }
    eprintln!("[{TAG}] experimental Raspberry Pi 5 (BCM2712): {smp} Cortex-A76 core(s), GIC-400, debug UART (uart10), RP1 (Ethernet: --net {net}, USB, GPIO); {} MiB; no SD card; emulated firmware, reduced DT", ram >> 20);
    for &(host, guest_port) in &forwards { eprintln!("[{TAG}] forwarding {host} -> guest port {guest_port}"); }
    serial_board::run(config, make_machine)
}
