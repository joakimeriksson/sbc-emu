//! `sbc-emu` command line (`main.rs` calls `main`), and its runner for a board made elsewhere
//! (`run_rk3566_extension`).
//!
//!   sbc-emu boards list
//!   sbc-emu mkinitramfs --busybox PATH -o OUT.cpio
//!   sbc-emu run [--board pi4b] --kernel Image [--initrd X.cpio] [--append ARGS] [--max-insns N]
//!   sbc-emu --version
mod camera;
mod cosim;
mod cpio;
mod disk;
#[cfg(not(target_arch = "wasm32"))]
mod esp32s31;
mod gdb;
mod monitor;
mod pacing;
mod vnc;
mod vnc_des;
mod wav;
mod pi4;
mod pi3;
mod pi5;
mod terminal;
mod orangepi;
mod a32_jit;
mod orangepi_one;
mod tinkerboard;
mod orangepi_rv;
mod jetson_nano;
mod jetson_orin_nano;
mod events;
mod json;
mod lockstep;
mod lockstep_fast;
mod serial_board;
mod script;

use sbc_machine::Board;
use std::io::Write;
use std::process::ExitCode;

fn arg<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

/// QEMU's `hostfwd` syntax, `tcp:[HOSTADDR]:HOSTPORT-[GUESTADDR]:GUESTPORT`: the host address to
/// listen on (127.0.0.1 unless one is given) and the guest port. The guest address is ignored:
/// there is one guest. Used by `--hostfwd` (Pi 4, Jetson Orin Nano), the Orin's
/// `--usb-device-fwd` and the monitor's `hostfwd_add`.
fn parse_hostfwd(spec: &str) -> Option<(std::net::SocketAddr, u16)> {
    let (h, g) = spec.strip_prefix("tcp:")?.split_once('-')?;
    let (ha, hp) = h.rsplit_once(':')?;
    let gp = g.rsplit_once(':').map_or(g, |(_, p)| p).parse::<u16>().ok()?;
    let host = format!("{}:{hp}", if ha.is_empty() { "127.0.0.1" } else { ha }).parse().ok()?;
    Some((host, gp))
}

/// Host TCP ports forwarded into the guest (the Orin's `--hostfwd` and `--usb-device-fwd`), bound
/// once for the whole run. A guest reboot builds the new machine while the old one still holds
/// its ports, so a bind per machine fails with "address in use": each machine takes clones of
/// these listeners instead (`for_machine`).
struct BoundForwards {
    flag: &'static str,
    ports: Vec<(std::net::SocketAddr, std::net::TcpListener, u16)>,
}

impl BoundForwards {
    /// Bind each `(host, guest port)` of option `flag` (named in the errors).
    fn bind(flag: &'static str, specs: Vec<(std::net::SocketAddr, u16)>) -> Result<Self, String> {
        let ports = specs
            .into_iter()
            .map(|(host, guest)| Ok((host, std::net::TcpListener::bind(host).map_err(|e| format!("{flag} {host}: {e}"))?, guest)))
            .collect::<Result<_, String>>()?;
        Ok(BoundForwards { flag, ports })
    }

    /// The host addresses (as given) and guest ports.
    fn specs(&self) -> impl Iterator<Item = (std::net::SocketAddr, u16)> + '_ {
        self.ports.iter().map(|&(host, _, guest)| (host, guest))
    }

    /// A machine's own listeners: clones of the bound ones (the same sockets).
    fn for_machine(&self) -> Result<Vec<(std::net::TcpListener, u16)>, String> {
        self.ports.iter().map(|(_, l, guest)| Ok((l.try_clone().map_err(|e| format!("{}: {e}", self.flag))?, *guest))).collect()
    }
}

#[cfg(test)]
mod hostfwd_tests {
    /// Regression: `--usb-device-fwd` bound its port for each machine, so after a guest reboot
    /// (the new machine built while the old one still exists) the forward was gone. Every
    /// machine's listeners are the sockets bound at the start.
    #[test]
    fn forwards_are_bound_once_for_every_machine() {
        let forwards = super::BoundForwards::bind("--hostfwd", vec![("127.0.0.1:0".parse().unwrap(), 22)]).unwrap();
        let bound = forwards.ports[0].1.local_addr().unwrap();
        // the old machine still holds its ports when the new one takes them
        let old = forwards.for_machine().unwrap();
        let new = forwards.for_machine().unwrap();
        for (listener, guest) in old.iter().chain(&new) {
            assert_eq!((listener.local_addr().unwrap(), *guest), (bound, 22), "a port bound again");
        }
        drop(old);
        drop(forwards);
        assert!(std::net::TcpStream::connect(bound).is_ok(), "the new machine's port listens");
        drop(new);
        assert!(std::net::TcpStream::connect(bound).is_err(), "the new machine held it");
        // a port taken by someone else fails at the start, naming the option
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = taken.local_addr().unwrap();
        let err = super::BoundForwards::bind("--usb-device-fwd", vec![(addr, 22)]).err().unwrap();
        assert!(err.starts_with(&format!("--usb-device-fwd {addr}: ")), "{err}");
    }

    #[test]
    fn hostfwd_specs() {
        let local: std::net::SocketAddr = "127.0.0.1:5000".parse().unwrap();
        assert_eq!(super::parse_hostfwd("tcp::5000-:5000"), Some((local, 5000)));
        assert_eq!(super::parse_hostfwd("tcp:127.0.0.1:5000-:80"), Some((local, 80)));
        assert_eq!(super::parse_hostfwd("tcp:0.0.0.0:22-192.168.0.5:2222"), Some(("0.0.0.0:22".parse().unwrap(), 2222)));
        assert_eq!(super::parse_hostfwd("udp::5000-:5000"), None);
        assert_eq!(super::parse_hostfwd("tcp::x-:5000"), None);
        assert_eq!(super::parse_hostfwd("tcp::5000"), None);
    }
}

/// `sbc-emu 0.1.0`, with the git commit when built from a checkout (`sbc-emu 0.1.0 (1a2b3c4d5e)`)
fn version() -> String {
    let v = env!("CARGO_PKG_VERSION");
    match option_env!("SBC_EMU_COMMIT") {
        Some(commit) => format!("sbc-emu {v} ({commit})"),
        None => format!("sbc-emu {v}"),
    }
}

/// How a board's guest CPUs run, for its banner: the JIT names the host code it emits.
pub(crate) fn cpu_backend(jit: bool) -> &'static str {
    if !jit {
        "interpreter"
    } else if cfg!(target_arch = "x86_64") {
        "JIT to x86-64"
    } else if cfg!(target_arch = "wasm32") {
        "JIT to WebAssembly"
    } else {
        "JIT to AArch64"
    }
}

pub use orangepi::run_rk3566_extension;

pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V" | "version") => {
            println!("{}", version());
            ExitCode::SUCCESS
        }
        Some("boards") => {
            for board in Board::ALL.into_iter().filter(|b| b.require_implemented().is_ok()) {
                println!("{:<13} {}", board.id(), board.description());
            }
            ExitCode::SUCCESS
        }
        Some("mkinitramfs") => {
            let (Some(bb), Some(out)) = (arg(&args, "--busybox"), arg(&args, "-o")) else { return usage() };
            let board = match Board::from_args(&args) { Ok(b) => b, Err(e) => {eprintln!("{e}");return ExitCode::from(2);} };
            if let Err(e) = board.require_implemented() { eprintln!("{e}"); return ExitCode::from(2); }
            let busybox = match std::fs::read(bb) { Ok(b) => b, Err(e) => { eprintln!("{bb}: {e}"); return ExitCode::FAILURE } };
            let image = match board { Board::OrangePi5 => cpio::orangepi_initramfs(&busybox), Board::Pi3 => cpio::pi3_initramfs(&busybox), Board::Pi5 | Board::AsimovHead => cpio::pi5_initramfs(&busybox), _ => cpio::busybox_initramfs(&busybox) };
            std::fs::write(out, image).unwrap();
            ExitCode::SUCCESS
        }
        Some("run") => run(&args),
        Some("sd") => sd(&args),
        _ => usage(),
    }
}

fn sd(args: &[String]) -> ExitCode {
    let (Some(cmd), Some(img)) = (args.get(1), args.get(2)) else { return usage() };
    let mut d = match disk::CowFile::open(img) { Ok(d) => d, Err(e) => { eprintln!("{img}: {e}"); return ExitCode::FAILURE } };
    let parts = bcm2711::fat::mbr_partitions(&mut d);
    let Some(&(_, lba, _)) = parts.iter().find(|p| matches!(p.0, 0x0b | 0x0c | 0x0e | 0x06 | 0x04)) else { eprintln!("no FAT partition"); return ExitCode::FAILURE };
    let mut fat = bcm2711::fat::Fat::open(&mut d, lba).expect("FAT");
    match cmd.as_str() {
        "ls" => {
            let path = args.get(3).map(String::as_str).unwrap_or("/");
            let cl = if path == "/" { 0 } else { match fat.find(path) { Some(e) => e.cluster, None => { eprintln!("{path}: not found"); return ExitCode::FAILURE } } };
            for e in fat.list_dir(cl) { println!("{:>10} {}{}", e.size, e.name, if e.dir { "/" } else { "" }); }
        }
        "cat" => {
            let Some(path) = args.get(3) else { return usage() };
            match fat.read_file(path) { Some(b) => { let _ = std::io::stdout().write_all(&b); } None => { eprintln!("{path}: not found"); return ExitCode::FAILURE } }
        }
        _ => return usage(),
    }
    ExitCode::SUCCESS
}

fn usage() -> ExitCode {
    eprintln!("{}\nusage:\n  sbc-emu boards list\n  sbc-emu sd ls|cat IMAGE [PATH]\n  sbc-emu mkinitramfs [--board pi4b|pi3b|pi5|orangepi5] --busybox PATH -o OUT.cpio\n  sbc-emu run [--board pi4b] --kernel Image [--initrd FILE] [--append ARGS] [--max-insns N] [--timeout SECS] [--screenshot OUT.png] [--shell serial|fb] [--input serial|usb] [--script FILE] [--restore SNAPSHOT] [--net nat|local|none] [--no-jit] [--gpio-log] [--ram-mb N] [--no-display] [--smp N] [--gdb PORT [--gdb-wait]] [--serial1 FILE] [--hostfwd tcp::HOSTPORT-:GUESTPORT] [--cpu-crypto] [--vnc :N[,password=PW]] [--threads single|multi] [--seed N] [--usb-drive IMAGE] [--otg-keyboard] [--audio-out FILE.wav] [--camera] [--camera-source avfoundation:N|v4l2:DEV|VIDEO] [--no-bluetooth] [--display kms|fb] [--hdmi-mode WxH] [--no-gpu] [--sd-persist] [--fast-time] [--events FILE (not on pi4b)] [--lockstep tcp:HOST:PORT|unix:PATH [--lockstep-record FILE] | --lockstep-replay FILE[#NODE]] (not on pi4b; docs/lockstep.md; --net lockstep: the Ethernet port as its eth0 on the CM5, the MCB, the Orange Pi 5, the Pi 5 and the head)\n  sbc-emu run [--board pi4b] --sd IMAGE.img [same options]   (boots like the firmware: config.txt, cmdline.txt, kernel8.img)\n  sbc-emu run --board pi3b [--model 3b+|3b|3a+|zero2w] --sd IMAGE.img | --kernel Image [--initrd FILE]  [--smp N] [--threads single|multi] [--net nat|local|none] [--hostfwd tcp::HOSTPORT-:GUESTPORT] ...\n  sbc-emu run --board pi5 --sd IMAGE.img | --kernel Image --dtb bcm2712-rpi-5-b.dtb [--initrd FILE]  [--ram-mb 2048|4096|8192] [--smp N] [--threads single|multi] [--sd-persist] [--usb-drive IMAGE] [--net nat|local|none|lockstep] ...\n  sbc-emu run --board asimov-head (the pi5 options)  [--audio-in FILE.wav] [--audio-out FILE.wav] [--camera | --camera-source SPEC] ...\n  sbc-emu run --board orangepi5 --kernel FILE [--initrd FILE] | --sd IMAGE  [--gdb PORT [--gdb-wait]] ...\n  sbc-emu run --board radxa-cm5 --kernel FILE [--initrd FILE] [--sd IMAGE]  [--net nat|local|none|lockstep] [--smp N] [--threads single|multi] [--spi-loopback spi0.0,spi4.1] ...\n  sbc-emu run --board radxa-zero3 --sd IMAGE | --kernel FILE [--initrd FILE]  [--dynamixel [clocked:]HOST:PORT (UART2: the Microduck's servo bus, raw TCP or duck-sim's clocked link --sbc; the console moves to UART3)] [--uart4 HOST:PORT (ttyS4, raw TCP)] [--no-catch-up] [--smp N (1..4)] [--threads single|multi] ...\n  sbc-emu run --board microduck --emmc IMAGE.wic (microduck_yocto, face-board-v1) [--slot a|b]  [--dynamixel [clocked:]HOST:PORT (UART3, /dev/ttyS2)] [--uart4 HOST:PORT] [--usb-device on|off (a PC on the USB-C gadget port)] [--usb-device-fwd tcp:|udp:[HOSTADDR]:HOSTPORT-:GUESTPORT (to 192.168.42.1)] [--wifi ssid=NAME[,psk=PASS][,chan=N] (an access point for the WQ9201S; the duck gets 192.168.4.15)] [--wifi-fwd tcp:[HOSTADDR]:HOSTPORT-:GUESTPORT] [--wifi-nat on|off (out to the host's network; off by default)] [--identity FILE (the OTP chip id and ID EEPROM; made at random if FILE is missing)] [--camera-feed tcp:HOST:PORT (the GC2093's picture: duck-sim's head-camera render)] [--lockstep-live (with --lockstep: allow the Wi-Fi forwards and the camera feed; the run does not repeat)] (the radxa-zero3 options) ...\n  sbc-emu run --board asimov-mcb --kernel FILE [--initrd FILE]  [--can-log] [--lockstep ADDR (six CAN ports, the imu signal)] [--cosim HOST:PORT [--can-record FILE] | --can-replay FILE (the older protocol)] (the radxa-cm5 options but --spi-loopback) ...\n  sbc-emu run --board orangepi-one|tinkerboard --kernel FILE --dtb FILE [--initrd FILE] | --sd IMAGE  (tinkerboard: or --emmc IMAGE)  ...\n  sbc-emu run --board orangepi-rv|visionfive2 --firmware FILE --kernel FILE --dtb FILE [--initrd FILE] | --sd IMAGE | --spi-flash FILE [--sd IMAGE]  ...\n  sbc-emu run --board jetson-nano --kernel FILE --dtb FILE [--initrd FILE] [--sd IMAGE] [--camera | --camera-source SPEC]  ...\n  sbc-emu run --board esp32s31 --rom ROM.elf --flash FLASH.bin [--gdb PORT [--gdb-wait]] ...\n  sbc-emu --version   (or -V, version)\n\n\
exit status of run: 0 when it ends by a quit (the --script's 'quit', Ctrl-A x, the monitor's quit, a debugger's kill); 0 when the guest \
powers off or --timeout / --max-insns runs out, but 1 if a --script has not completed by then; 1 on an error (a bad option for the board included); 2 on an unknown command or board.\n\n\
scripts/quickstart.sh BOARD boots any board in one command; docs/getting-started.md has the details.", version());
    ExitCode::from(2)
}


fn run(args: &[String]) -> ExitCode {
    let board = match Board::from_args(args) {
        Ok(board) => board,
        Err(e) => { eprintln!("{e}"); return ExitCode::from(2); }
    };
    if let Err(e) = board.require_implemented() {
        eprintln!("{e}");
        return ExitCode::from(2);
    }
    match board {
        // the Pi 4 has its own run loop, without --events (serial_board.rs has it)
        Board::Pi4 if args.iter().any(|a| a == "--events" || a.starts_with("--events=")) => {
            eprintln!("[pi4] --events is not supported on the Raspberry Pi 4 (every other board has it)");
            ExitCode::FAILURE
        }
        Board::Pi4 => pi4::run(args),
        Board::OrangePi5 => orangepi::run(args),
        Board::RadxaCm5 => orangepi::run_cm5(args),
        Board::RadxaZero3 => orangepi::run_zero3(args),
        Board::Microduck => orangepi::run_microduck(args),
        Board::AsimovMcb => orangepi::run_asimov_mcb(args),
        Board::OrangePiOne => orangepi_one::run(args),
        Board::TinkerBoard => tinkerboard::run(args),
        Board::OrangePiRv => orangepi_rv::run(args, starfive_jh7110::Board::OrangePiRv),
        Board::VisionFive2 => orangepi_rv::run(args, starfive_jh7110::Board::VisionFive2),
        Board::Esp32S31 => esp32s31::run(args),
        Board::JetsonNano => jetson_nano::run(args),
        Board::JetsonOrinNano => jetson_orin_nano::run(args),
        Board::Pi3 => pi3::run(args),
        Board::Pi5 => pi5::run(args),
        Board::AsimovHead => pi5::run_asimov_head(args),
    }
}
