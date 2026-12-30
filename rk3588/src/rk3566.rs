//! The RK3566 on the RK3588 machine: the Radxa Zero 3W (`BoardModel::RadxaZero3`), the computer
//! of Pollen Robotics' Microduck.
//!
//! The RK3566 is the RK3588's generation: Cortex-A55 cores (the RK3588's little cluster), the same
//! GIC-600 (GICv3), DesignWare APB UARTs and DW MSHC SD host. So it is this machine with four A55
//! cores and those blocks at the RK3566's addresses (mainline `rk356x-base.dtsi`). Nothing of the
//! RK3588's own (its GPU, PCIe, USB 3, display, audio, GMAC, GRFs) is mapped: an access there is
//! unmapped, as it would be on the chip.
//!
//! UART2 is the SoC's debug UART, and on the Microduck it is also the Dynamixel bus: the 15 servos
//! and the IMU board on one 1 Mbaud half-duplex line (`/dev/ttyS2`, Armbian's `uart2-m0`
//! overlay). With a bus attached (`Machine::attach_uart2`) UART2's bytes go to and come from that
//! bus, and the console moves to UART3: Pollen's `setup-board.sh` takes the console off UART2 the
//! same way (to HDMI, there; UART3 is the emulator's stand-in, a USB-serial on the header).
use std::collections::VecDeque;

use crate::{gic, uart::Uart, Soc};
use emu_core::Fault;

/// Distributor and redistributors (four cores, one 128 KiB frame pair each).
pub const GICD: u64 = 0xfd40_0000;
pub const GICR: u64 = 0xfd46_0000;
pub const GICR_SIZE: u64 = 0x8_0000;
/// UART2 (debug UART; the Microduck's Dynamixel bus) and UART3, with their interrupts.
pub const UART2: u64 = 0xfe66_0000;
pub const UART2_IRQ: usize = 32 + 118;
pub const UART3: u64 = 0xfe67_0000;
pub const UART3_IRQ: usize = 32 + 119;
/// UART4 (`ttyS4`): with `Machine::attach_uart4`, a second line out of the board, raw bytes to a
/// TCP server. duck-sim uses it as its remote-control line into the guest (the page's keys to
/// robotd's socket, through `duck-remote` on the card); the Microduck itself has nothing there.
/// SDMMC1, the SDIO slot: the Microduck's Wi-Fi (the WQ9201S)
pub const SDMMC1: u64 = 0xfe2c_0000;
pub const SDMMC1_IRQ: usize = 32 + 99;
/// The emulated WQ9201S's Wi-Fi address (locally administered)
pub const WIFI_ADDRESS: [u8; 6] = [0x02, 0x9d, 0x0c, 0x00, 0x00, 0x02];
/// UART1: the Microduck's Bluetooth (the WQ9201S's HCI, `/dev/ttyS1`)
pub const UART1: u64 = 0xfe65_0000;
pub const UART1_IRQ: usize = 32 + 117;
/// The emulated WQ9201S's Bluetooth address (locally administered)
pub const BT_ADDRESS: [u8; 6] = [0x02, 0x9d, 0x0c, 0x00, 0x00, 0x01];
pub const UART4: u64 = 0xfe68_0000;
pub const UART4_IRQ: usize = 32 + 120;
/// SDMMC0, the microSD slot (DW MSHC).
pub const SDMMC0: u64 = 0xfe2b_0000;
pub const SDMMC0_IRQ: usize = 32 + 98;
/// Four Cortex-A55.
/// The RK3566's register blocks kept as plain stores, `(base, size, hiword-masked)`: the GRFs
/// (the Rockchip BSP reads the chip revision from PMU_GRF SOC_CON0, and its drivers set pin
/// muxes and IO voltages there) and the clock units (CRU, PMUCRU). Nothing in them acts.
/// The GPIO banks, (base, GIC interrupt), as `rk356x.dtsi` places them: the RK3588's v2 banks
/// (`crate::gpio`), at the RK3566's addresses.
pub const GPIO_BANKS: [(u64, usize); 5] = [
    (0xfdd6_0000, 32 + 33),
    (0xfe74_0000, 32 + 34),
    (0xfe75_0000, 32 + 35),
    (0xfe76_0000, 32 + 36),
    (0xfe77_0000, 32 + 37),
];
/// The face board's button, GPIO4_D0 (pulled up; pressed is low).
pub const FACE_BUTTON: (usize, u32) = (4, 24);

fn gpio_at(addr: u64) -> Option<(usize, u64)> {
    GPIO_BANKS.iter().position(|&(b, _)| (b..b + crate::gpio::SIZE).contains(&addr)).map(|k| (k, (addr - GPIO_BANKS[k].0) & !3))
}

pub const REG_BLOCKS: &[(u64, u64, bool)] = &[
    (0xfdc2_0000, 0x1_0000, true),   // PMU_GRF
    (0xfdc5_0000, 0x1_0000, true),   // PIPE_GRF
    (0xfdc6_0000, 0x1_0000, true),   // SYS_GRF
    (0xfdc7_0000, 0x1_0000, true),   // PIPE_PHY_GRF0..2, USB2PHY_GRF, EDP_PHY_GRF
    (0xfdca_0000, 0x1_0000, true),   // USB_GRF
    (0xfdd0_0000, 0x1_0000, false),  // PMUCRU
    (0xfdd2_0000, 0x1_0000, false),  // CRU
];
/// A register's value out of reset: PMU_GRF SOC_CON0 says chip revision 1 (bit 15), the RK3566s
/// that ship; the PLLs say locked (`PLL_CON1` bit 10), so a clock driver waiting on one goes on.
fn reg_reset(base: u64, a: u64) -> u32 {
    match (base, a - base) {
        (0xfdc2_0000, 0x100) => 0x8000,
        (0xfdd0_0000 | 0xfdd2_0000, off) if off < 0x200 && off % 0x20 == 4 => 1 << 10,
        _ => 0,
    }
}

/// The USB OTG controller (DWC3, `usbdrd30`) and its interrupt (SPI 169)
pub const USB_OTG: u64 = 0xfcc0_0000;
pub const USB_OTG_IRQ: usize = 32 + 169;
/// The board's address on its USB-C gadget link (Pollen's `microduck-usb-dhcp`)
pub const USB_BOARD_IP: [u8; 4] = [192, 168, 42, 1];

pub const MAX_CPUS: usize = 4;

/// The other end of UART2: something that takes the bytes Linux sends and gives back the bytes it
/// receives (the Microduck's servo bus, `TcpPort` to duck-sim).
pub trait Port: Send {
    /// Move bytes both ways: what the UART sent since the last call out, what came in into its
    /// receive FIFO while it has room.
    fn pump(&mut self, uart: &mut Uart, now: u64);
    /// A one-line account of the traffic, for the run's report.
    fn report(&self) -> String;
    /// The port as a lock-step kernel's line, when it is one (`LockstepPort`).
    fn lockstep(&mut self) -> Option<&mut LockstepPort> {
        None
    }
    /// Whether `lockstep` gives one.
    fn is_lockstep(&self) -> bool {
        false
    }
}

/// A board built outside this crate on the RK3566: the devices its own device tree has besides the
/// cores, the GIC, the GPIO banks, the console UART and the microSD host, which stay the machine's.
/// Its registers come before the machine's own (`REG_BLOCKS` too), so it can bring its own clock
/// unit. Attach one with `Machine::attach_extension` and boot with `boot::boot_linux_with_tree`.
/// Snapshots don't hold it.
pub trait Extension: Send {
    /// What the board is called (a VNC window's title).
    fn name(&self) -> &'static str;
    fn contains(&self, addr: u64) -> bool;
    /// An access of `size` bytes (1, 2 or 4) at virtual time `now` (ns).
    fn read(&mut self, addr: u64, size: usize, now: u64, gpio: &mut [crate::gpio::GpioBank; 5]) -> u32;
    fn write(&mut self, addr: u64, size: usize, value: u32, now: u64, gpio: &mut [crate::gpio::GpioBank; 5], ram: &mut [u8]);
    /// Tell the GIC each interrupt line's level: (GIC interrupt, level).
    fn lines(&self, set: &mut dyn FnMut(usize, bool));
    /// Device work up to virtual time `now` (ns).
    fn service(&mut self, now: u64, gpio: &mut [crate::gpio::GpioBank; 5], ram: &mut [u8]);
    /// When it next needs `service` (virtual ns).
    fn next_event(&self) -> Option<u64> { None }
    /// The board has cut its own power (its PMIC, not PSCI).
    fn power_off(&mut self) -> bool { false }
    fn screen_size(&self) -> Option<(u32, u32)> { None }
    /// The picture, as `Soc::render` gives it.
    fn render(&self, _out: &mut Vec<u8>) -> Option<(u32, u32)> { None }
    /// A key (HID usage) from the viewer; the pointer at 0..32767 in both directions.
    fn key(&mut self, _usage: u8, _down: bool) {}
    fn pointer(&mut self, _buttons: u8, _x: u16, _y: u16, _wheel: i8) {}
    /// A control by name (the `gpio NAME 0|1` script command); None: the board has none so called.
    fn control(&mut self, _name: &str, _level: Option<bool>) -> Option<()> { None }
    /// Start keeping what the board plays; then the samples since the last call (Hz, 16-bit stereo).
    fn capture_audio(&mut self) {}
    fn take_audio(&mut self) -> (u32, Vec<i16>) { (0, Vec::new()) }
    /// Lines for the run's report.
    fn report(&self) -> Vec<String> { Vec::new() }
}

/// UART2 (UART3 on the Microduck's own board) given to a lock-step kernel (`--dynamixel
/// lockstep`: the board's `dynamixel` port, kind serial). What Linux sends goes out stamped with
/// the virtual time this port took it from the UART; what the kernel delivers enters the receive
/// FIFO byte by byte, each at the time the wire finished carrying it. The kernel paces both
/// directions at the wire's baud, so this port keeps only the times, and a run repeats: nothing
/// here looks at the host.
pub struct LockstepPort {
    /// bytes from the kernel not yet due: (virtual time the byte has arrived, byte), in time order
    inbox: VecDeque<(u64, u8)>,
    /// due bytes the receive FIFO had no room for yet; past `QUEUE_MAX` the newest are dropped
    /// (`overrun`), as a FIFO overruns when Linux doesn't read
    pending: VecDeque<u8>,
    /// what Linux sent, for the run loop to hand the kernel: (virtual time, bytes)
    outq: Vec<(u64, Vec<u8>)>,
    pub overrun: u64,
    pub sent: u64,
    pub received: u64,
}

impl Default for LockstepPort {
    fn default() -> Self {
        Self::new()
    }
}

impl LockstepPort {
    /// The most bytes held either way: a second of a 1 Mbaud line is 100 KB, a 20 ms control tick
    /// about 2 KB.
    pub const QUEUE_MAX: usize = 65_536;
    /// A byte's time on an unpaced wire (no `t_end`): 10 bits at 1 Mbaud, the servo bus's rate.
    pub const BYTE_NS: u64 = 10_000;
    pub fn new() -> Self {
        Self { inbox: VecDeque::new(), pending: VecDeque::new(), outq: Vec::new(), overrun: 0, sent: 0, received: 0 }
    }
    /// Bytes from the kernel: the first complete at `t`, the last at `t_end` (the wire's pace; the
    /// ones between evenly spread), or each `BYTE_NS` after the one before when there is no
    /// `t_end`. False when some were dropped (the queue was full).
    pub fn give(&mut self, t: u64, t_end: Option<u64>, bytes: &[u8]) -> bool {
        let n = bytes.len() as u64;
        let take = bytes.len().min(Self::QUEUE_MAX.saturating_sub(self.inbox.len()));
        self.overrun += (bytes.len() - take) as u64;
        for (i, &b) in bytes[..take].iter().enumerate() {
            let i = i as u64;
            let at = match t_end {
                Some(e) if n > 1 => t + e.saturating_sub(t) * i / (n - 1),
                Some(_) => t,
                None => t + Self::BYTE_NS * i,
            };
            // never before a byte given earlier: one line, in order
            let at = self.inbox.back().map_or(at, |&(last, _)| at.max(last));
            self.inbox.push_back((at, b));
        }
        take == bytes.len()
    }
    /// What Linux sent since the last call: (virtual time, bytes).
    pub fn take(&mut self) -> Vec<(u64, Vec<u8>)> {
        std::mem::take(&mut self.outq)
    }
}

impl Port for LockstepPort {
    fn pump(&mut self, uart: &mut Uart, now: u64) {
        while self.inbox.front().is_some_and(|&(t, _)| t <= now) {
            let (_, b) = self.inbox.pop_front().unwrap();
            if self.pending.len() < Self::QUEUE_MAX { self.pending.push_back(b); } else { self.overrun += 1; }
        }
        while uart.rx_room() {
            let Some(b) = self.pending.pop_front() else { break };
            uart.input(b);
            self.received += 1;
        }
        let fresh = std::mem::take(&mut uart.out);
        if !fresh.is_empty() {
            self.sent += fresh.len() as u64;
            self.outq.push((now, fresh));
        }
    }
    fn report(&self) -> String {
        let overrun = if self.overrun > 0 { format!(" ({} dropped: Linux wasn't reading)", self.overrun) } else { String::new() };
        format!("UART2 (Dynamixel bus) <-> lock-step kernel: {} bytes sent, {} received{overrun}", self.sent, self.received)
    }
    fn lockstep(&mut self) -> Option<&mut LockstepPort> {
        Some(self)
    }
    fn is_lockstep(&self) -> bool {
        true
    }
}

/// UART2 bridged to a TCP server (duck-sim's `--tcp HOST:PORT`). It reconnects when the server
/// goes away, and drops what Linux sends while it is disconnected, as a bus with no devices on
/// it would.
#[cfg(not(target_arch = "wasm32"))]
pub struct TcpPort {
    addr: String,
    /// what the line is, for the report
    label: &'static str,
    stream: Option<std::net::TcpStream>,
    /// bytes received that the UART had no room for yet; past `QUEUE_MAX` the socket isn't read,
    /// so TCP holds the server back
    pending: VecDeque<u8>,
    /// bytes Linux sent that the socket hasn't taken yet; past `QUEUE_MAX` the oldest are dropped
    /// (a UART's overrun), so a server that stops reading never stalls the machine
    outq: VecDeque<u8>,
    retry_at: std::time::Instant,
    pub sent: u64,
    pub received: u64,
    /// bytes dropped from `outq`
    pub dropped: u64,
    pub connects: u32,
}
#[cfg(not(target_arch = "wasm32"))]
impl TcpPort {
    /// Connect now, so a wrong address fails at start rather than silently.
    pub fn connect(addr: &str) -> Result<Self, String> { Self::connect_as(addr, "UART2 (Dynamixel bus)") }
    /// The same for another line, named `label` in errors and the report.
    pub fn connect_as(addr: &str, label: &'static str) -> Result<Self, String> {
        let mut p = Self { addr: addr.to_owned(), label, stream: None, pending: VecDeque::new(), outq: VecDeque::new(), retry_at: std::time::Instant::now(), sent: 0, received: 0, dropped: 0, connects: 0 };
        p.try_connect().map_err(|e| format!("{label} at {addr}: {e}"))?;
        Ok(p)
    }
    /// The most either queue holds: a second of a 1 Mbaud line and then some.
    pub const QUEUE_MAX: usize = 1 << 17;
    fn try_connect(&mut self) -> std::io::Result<()> {
        let s = std::net::TcpStream::connect(&self.addr)?;
        s.set_nodelay(true)?;
        s.set_nonblocking(true)?;
        self.stream = Some(s);
        self.connects += 1;
        Ok(())
    }
}
#[cfg(not(target_arch = "wasm32"))]
impl Port for TcpPort {
    fn pump(&mut self, uart: &mut Uart, _now: u64) {
        use std::io::{ErrorKind, Read, Write};
        if self.stream.is_none() && std::time::Instant::now() >= self.retry_at {
            if self.try_connect().is_err() { self.retry_at = std::time::Instant::now() + std::time::Duration::from_secs(1); }
        }
        let out = std::mem::take(&mut uart.out);
        let mut lost = false;
        if let Some(s) = self.stream.as_mut() {
            // never a blocking write: what the socket doesn't take now waits in `outq`
            self.outq.extend(out);
            if self.outq.len() > Self::QUEUE_MAX {
                let n = self.outq.len() - Self::QUEUE_MAX;
                self.outq.drain(..n);
                self.dropped += n as u64;
            }
            while !self.outq.is_empty() {
                match s.write(self.outq.as_slices().0) {
                    Ok(0) => { lost = true; break; }
                    Ok(n) => { self.outq.drain(..n); self.sent += n as u64; }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => { lost = true; break; }
                }
            }
            let mut buf = [0u8; 1024];
            while self.pending.len() < Self::QUEUE_MAX {
                match s.read(&mut buf) {
                    Ok(0) => { lost = true; break; }
                    Ok(n) => { self.received += n as u64; self.pending.extend(&buf[..n]); }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => { lost = true; break; }
                }
            }
        }
        if lost { self.stream = None; self.outq.clear(); self.retry_at = std::time::Instant::now() + std::time::Duration::from_secs(1); }
        while uart.rx_room() {
            let Some(b) = self.pending.pop_front() else { break };
            uart.input(b);
        }
    }
    fn report(&self) -> String {
        let dropped = if self.dropped > 0 { format!(" ({} dropped: the server wasn't reading)", self.dropped) } else { String::new() };
        format!("{} <-> tcp:{}: {} bytes sent{dropped}, {} received, {}", self.label, self.addr, self.sent, self.received,
            if self.stream.is_some() { format!("connected ({} connection(s))", self.connects) } else { "disconnected".into() })
    }
}

/// UART2 on duck-sim's clocked link (`duck-sim --sbc HOST:PORT`): the world runs on this machine's
/// clock. Each burst Linux sends goes out stamped with the virtual time it left at, and the machine
/// stands still (this call blocks) until duck-sim, having stepped its physics to that time,
/// answers; the answer's bytes enter the receive FIFO at the virtual time the wire would have
/// finished carrying them. A Dynamixel bus speaks only when spoken to, so that one exchange is all
/// the synchronisation there is, and it makes the emulator's speed irrelevant to the robot: a
/// slow stretch of emulation is a slow stretch of the world too, never a late control tick.
///
/// ```text
/// board -> sim   u64 t_ns  u32 len  bytes      len 0: the time alone, every TIME_TICK of quiet
/// sim -> board   u32 busy_ns  u32 len  bytes   one answer per burst, little-endian
/// ```
#[cfg(not(target_arch = "wasm32"))]
pub struct ClockedPort {
    addr: String,
    stream: Option<std::net::TcpStream>,
    /// answers not yet due: (virtual time they have all arrived, bytes)
    inbox: VecDeque<(u64, Vec<u8>)>,
    /// due bytes the receive FIFO had no room for yet; past `ANSWER_MAX` the newest are dropped
    /// (`overrun`), as a FIFO overruns when Linux doesn't read
    pending: VecDeque<u8>,
    pub overrun: u64,
    /// the burst Linux is still writing, and the virtual time of its latest byte: the 8250
    /// driver fills the FIFO a few bytes per interrupt, and one exchange per piece would cost a
    /// host round trip each (about 76 per 50 Hz tick, measured)
    outbuf: Vec<u8>,
    out_at: u64,
    last_sent: u64,
    retry_at: std::time::Instant,
    pub sent: u64,
    pub received: u64,
    pub exchanges: u64,
    pub connects: u32,
}
#[cfg(not(target_arch = "wasm32"))]
impl ClockedPort {
    /// The world hears the time at least this often (ns) while the bus is quiet, so a duck nobody
    /// is driving still falls, and the viewer still moves.
    pub const TIME_TICK: u64 = 10_000_000;
    /// The longest answer taken from the peer (bytes): a 1 Mbaud bus carries about 2 KiB in one
    /// 20 ms control tick, and the browser's bus allows 64 KiB too.
    pub const ANSWER_MAX: usize = 65_536;
    /// Connect now, so a wrong address fails at start rather than silently.
    pub fn connect(addr: &str) -> Result<Self, String> {
        let mut p = Self { addr: addr.to_owned(), stream: None, inbox: VecDeque::new(), pending: VecDeque::new(), overrun: 0, outbuf: Vec::new(), out_at: 0, last_sent: 0,
            retry_at: std::time::Instant::now(), sent: 0, received: 0, exchanges: 0, connects: 0 };
        p.try_connect().map_err(|e| format!("UART2 clocked bus at {addr}: {e}"))?;
        Ok(p)
    }
    fn try_connect(&mut self) -> std::io::Result<()> {
        let s = std::net::TcpStream::connect(&self.addr)?;
        s.set_nodelay(true)?;
        // a stuck simulator must not hang the machine for good
        s.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
        self.stream = Some(s);
        self.connects += 1;
        Ok(())
    }
    /// One exchange: the burst at `now` out, its answer back.
    fn exchange(&mut self, now: u64, out: &[u8]) -> std::io::Result<(u64, Vec<u8>)> {
        use std::io::{Read, Write};
        let s = self.stream.as_mut().ok_or(std::io::ErrorKind::NotConnected)?;
        let mut frame = Vec::with_capacity(12 + out.len());
        frame.extend_from_slice(&now.to_le_bytes());
        frame.extend_from_slice(&(out.len() as u32).to_le_bytes());
        frame.extend_from_slice(out);
        s.write_all(&frame)?;
        let mut head = [0u8; 8];
        s.read_exact(&mut head)?;
        let busy = u32::from_le_bytes(head[..4].try_into().unwrap()) as u64;
        // the peer's length, bounded as the browser's bus bounds it: a stray peer can't make the
        // emulator allocate gigabytes (the error drops the link, which reconnects)
        let len = u32::from_le_bytes(head[4..].try_into().unwrap()) as usize;
        if len > Self::ANSWER_MAX {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("a {len}-byte answer (at most {})", Self::ANSWER_MAX)));
        }
        let mut answer = vec![0u8; len];
        s.read_exact(&mut answer)?;
        Ok((busy, answer))
    }
}
#[cfg(not(target_arch = "wasm32"))]
impl Port for ClockedPort {
    fn pump(&mut self, uart: &mut Uart, now: u64) {
        while self.inbox.front().is_some_and(|(t, _)| *t <= now) {
            let (_, bytes) = self.inbox.pop_front().unwrap();
            let room = Self::ANSWER_MAX.saturating_sub(self.pending.len());
            self.overrun += bytes.len().saturating_sub(room) as u64;
            self.pending.extend(&bytes[..bytes.len().min(room)]);
        }
        while uart.rx_room() {
            let Some(b) = self.pending.pop_front() else { break };
            uart.input(b);
        }
        if self.stream.is_none() && std::time::Instant::now() >= self.retry_at {
            if self.try_connect().is_err() { self.retry_at = std::time::Instant::now() + std::time::Duration::from_secs(1); }
        }
        let fresh = std::mem::take(&mut uart.out);
        if self.stream.is_none() { return; }
        if !fresh.is_empty() {
            self.outbuf.extend(fresh);
            self.out_at = now;
            if self.outbuf.len() < 4096 { return; }
        }
        // a burst goes once the line has gone quiet (this pump found nothing new), stamped with
        // the time its last byte left; a quiet bus sends the time alone every TIME_TICK
        let (t, out) = if !self.outbuf.is_empty() { (self.out_at, std::mem::take(&mut self.outbuf)) }
            else if now >= self.last_sent.saturating_add(Self::TIME_TICK) { (now, Vec::new()) }
            else { return };
        match self.exchange(t, &out) {
            Ok((busy, answer)) => {
                self.last_sent = now;
                self.sent += out.len() as u64;
                self.received += answer.len() as u64;
                self.exchanges += 1;
                if !answer.is_empty() { self.inbox.push_back((t + busy, answer)); }
            }
            Err(_) => { self.stream = None; self.retry_at = std::time::Instant::now() + std::time::Duration::from_secs(1); }
        }
    }
    fn report(&self) -> String {
        let overrun = if self.overrun > 0 { format!(" ({} dropped: Linux wasn't reading)", self.overrun) } else { String::new() };
        format!("UART2 (Dynamixel bus) <-> clocked:{}: {} exchanges, {} bytes sent, {} received{overrun}, {}", self.addr, self.exchanges, self.sent, self.received,
            if self.stream.is_some() { format!("connected ({} connection(s))", self.connects) } else { "disconnected".into() })
    }
}

/// How often an idle machine looks at UART2's socket (ns). A sleeping guest has no timer due when
/// it waits on a bus reply, and the host's idle wait must not sleep through the reply: 100 µs is
/// ten bytes at the bus's 1 Mbps.
pub const BUS_POLL_NS: u64 = 100_000;

impl Soc {
    /// The next time UART2's socket must be pumped, when a bus is attached.
    pub fn bus_poll(&self, t: u64) -> Option<u64> {
        let bus = (self.bus.is_some() || self.remote.is_some()).then_some(t + BUS_POLL_NS);
        let usb = self.usb_otg.as_ref().and_then(|u| u.next_event()).map(|at| at.max(t));
        let audio = self.duck_audio.as_ref().and_then(|a| a.next_event()).map(|at| at.max(t));
        let camera = self.duck_camera.as_ref().and_then(|c| c.next_event()).map(|at| at.max(t));
        let wifi = self.wifi_chip_ref().and_then(|w| w.next_event()).map(|at| at.max(t));
        let ext = self.ext.as_ref().and_then(|e| e.next_event()).map(|at| at.max(t));
        bus.into_iter().chain(ext).chain(usb).chain(audio).chain(camera).chain(wifi).min()
    }

    /// The Microduck's WQ9201S, behind SDMMC1.
    pub fn wifi_chip(&mut self) -> Option<&mut peripherals::wq9201s::Wq9201s> {
        self.sdmmc1.as_mut()?.sdio_mut()?.device_mut::<peripherals::wq9201s::Wq9201s>()
    }
    pub fn wifi_chip_ref(&self) -> Option<&peripherals::wq9201s::Wq9201s> {
        let rockchip_rk3288::dwmmc::Card::Sdio(card) = &self.sdmmc1.as_ref()?.card else { return None };
        card.device()
    }

    /// The console UART: UART2, or UART3 when UART2 is the bus (the Zero 3W).
    fn rk3566_console(&self) -> (u64, usize) {
        if !self.bus_uart3 && self.bus.is_some() { (UART3, UART3_IRQ) } else { (UART2, UART2_IRQ) }
    }
    /// The servo bus's UART, when there is one: UART2 on the Zero 3W with a bus attached; UART3
    /// on the Microduck's own board, always (with nothing attached its bytes go nowhere).
    fn rk3566_bus(&self) -> Option<(u64, usize)> {
        if self.bus_uart3 { Some((UART3, UART3_IRQ)) } else if self.bus.is_some() { Some((UART2, UART2_IRQ)) } else { None }
    }
    pub(crate) fn rk3566_read(&mut self, addr: u64, size: usize) -> Result<u64, Fault> {
        self.dirty = true;
        if let Some(e) = self.ext.as_mut().filter(|e| e.contains(addr)) {
            return Ok(u64::from(e.read(addr, size, self.now, &mut self.gpio)) & ((1u64 << (size * 8)) - 1));
        }
        if let Some(&(base, _, _)) = REG_BLOCKS.iter().find(|b| (b.0..b.0 + b.1).contains(&addr)) {
            let word = self.rk_regs.get(&(addr & !3)).copied().unwrap_or_else(|| reg_reset(base, addr & !3));
            return Ok(((word >> ((addr & 3) * 8)) as u64) & ((1u64 << (size * 8)) - 1));
        }
        let (console, _) = self.rk3566_console();
        let busu = self.rk3566_bus().map_or(u64::MAX - 0x100, |b| b.0);
        let word = if let Some(u) = self.usb_otg.as_mut().filter(|_| (USB_OTG..USB_OTG + peripherals::dwc3::SIZE).contains(&addr)) { u.read(addr - USB_OTG) }
            else if let Some(a) = self.duck_audio.as_mut().filter(|_| crate::duck_audio::DuckAudio::contains(addr)) { a.read(addr & !3) }
            else if let Some(b) = self.duck_board.as_mut().filter(|_| crate::duck_board::DuckBoard::contains(addr)) { b.now = self.now; b.read(addr & !3) }
            else if let Some(c) = self.duck_camera.as_mut().filter(|_| crate::duck_camera::DuckCamera::contains(addr)) { c.now = c.now.max(self.now); c.read(addr & !3) }
            else if let Some(s) = self.duck_spi.as_mut().filter(|_| crate::duck_spi::DuckSpi::contains(addr)) { s.now = self.now; s.read(addr & !3) }
            else if let Some(f) = self.duck_face.as_mut().filter(|_| crate::duck_face::DuckFace::contains(addr)) { f.now = self.now; f.read(addr & !3) }
            else if let Some((k, off)) = gpio_at(addr) { self.gpio[k].read(off) }
            else if let Some(m) = self.sdmmc1.as_mut().filter(|m| m.contains(addr)) { m.read((addr - SDMMC1) & !3) }
            else if (SDMMC0..SDMMC0 + 0x4000).contains(&addr) { self.mmc.read((addr - SDMMC0) & !3) }
            else if (console..console + 0x100).contains(&addr) { self.uart.read((addr - console) & !3) }
            else if (busu..busu + 0x100).contains(&addr) { self.uart_bus.read((addr - busu) & !3) }
            else if self.remote.is_some() && (UART4..UART4 + 0x100).contains(&addr) { self.uart_remote.read((addr - UART4) & !3) }
            else if self.bt.is_some() && (UART1..UART1 + 0x100).contains(&addr) { self.uart_bt.read((addr - UART1) & !3) }
            else if (GICD..GICD + 0x10000).contains(&addr) { self.gic.dist_read((addr - GICD) & !3) }
            else if (GICR..GICR + GICR_SIZE).contains(&addr) { self.gic.redist_read((addr - GICR) & !3) }
            else { if !self.unknown.contains(&addr) { self.unknown.push(addr); } return Err(Fault::Unmapped); };
        Ok(((word >> ((addr & 3) * 8)) as u64) & ((1u64 << (size * 8)) - 1))
    }
    pub(crate) fn rk3566_write(&mut self, addr: u64, size: usize, value: u64) -> Result<(), Fault> {
        self.dirty = true;
        if let Some(e) = self.ext.as_mut().filter(|e| e.contains(addr)) {
            e.write(addr, size, value as u32, self.now, &mut self.gpio, &mut self.ram);
            return Ok(());
        }
        if let Some(&(base, _, hiword)) = REG_BLOCKS.iter().find(|b| (b.0..b.0 + b.1).contains(&addr)) {
            let a = addr & !3;
            let old = self.rk_regs.get(&a).copied().unwrap_or_else(|| reg_reset(base, a));
            let v = value as u32;
            // a GRF register's upper half says which bits of its lower half the write changes
            let new = if hiword && size == 4 { (old & !(v >> 16)) | (v & (v >> 16)) & 0xffff }
                else if size == 4 { v }
                else { let sh = (addr & 3) * 8; let m = ((1u32 << (size * 8)) - 1) << sh; (old & !m) | ((v << sh) & m) };
            self.rk_regs.insert(a, new);
            return Ok(());
        }
        let in_d = (GICD..GICD + 0x10000).contains(&addr);
        let in_r = (GICR..GICR + GICR_SIZE).contains(&addr);
        // Linux writes GIC priorities a byte at a time: keep the neighbouring ones (the enable,
        // pending and active sets are write-one registers, where a zero byte changes nothing)
        let v = if size < 4 {
            let shift = (addr & 3) * 8;
            let mask = ((1u32 << (size * 8)) - 1) << shift;
            let off = if in_d { addr - GICD } else { (addr.wrapping_sub(GICR) % gic::FRAME).wrapping_sub(0x10000) };
            let old = if (in_d || in_r) && (0x100..0x400).contains(&off) { 0 }
                else if in_d { self.gic.dist_read((addr - GICD) & !3) }
                else if in_r { self.gic.redist_read((addr - GICR) & !3) } else { 0 };
            (old & !mask) | ((value as u32) << shift)
        } else { value as u32 };
        let (console, _) = self.rk3566_console();
        let busu = self.rk3566_bus().map_or(u64::MAX - 0x100, |b| b.0);
        if let Some(u) = self.usb_otg.as_mut().filter(|_| (USB_OTG..USB_OTG + peripherals::dwc3::SIZE).contains(&addr)) {
            let mut dma = peripherals::dma::Dma { ram: &mut self.ram, base: 0 };
            u.write(addr - USB_OTG, v, &mut dma);
        }
        else if let Some(a) = self.duck_audio.as_mut().filter(|_| crate::duck_audio::DuckAudio::contains(addr)) { a.write(addr & !3, v, &mut self.ram); }
        else if let Some(b) = self.duck_board.as_mut().filter(|_| crate::duck_board::DuckBoard::contains(addr)) { b.now = self.now; b.write(addr & !3, v); }
        else if let Some(c) = self.duck_camera.as_mut().filter(|_| crate::duck_camera::DuckCamera::contains(addr)) { c.now = c.now.max(self.now); c.write(addr & !3, v); }
        else if let Some(s) = self.duck_spi.as_mut().filter(|_| crate::duck_spi::DuckSpi::contains(addr)) { s.now = self.now; s.write(addr & !3, v); }
        else if let Some(f) = self.duck_face.as_mut().filter(|_| crate::duck_face::DuckFace::contains(addr)) { f.now = self.now; f.write(addr & !3, v); }
        else if let Some((k, off)) = gpio_at(addr) { self.gpio[k].write(off, v); }
        else if let Some(m) = self.sdmmc1.as_mut().filter(|m| m.contains(addr)) {
            // the host's IDMAC moves the data: RAM from 0, as the DMA sees it
            let mut ram = emu_core::FlatRam { base: 0, mem: std::mem::take(&mut self.ram) };
            m.write((addr - SDMMC1) & !3, v, &mut ram);
            self.ram = ram.mem;
            m.dma_written.clear();
        }
        else if (SDMMC0..SDMMC0 + 0x4000).contains(&addr) { self.mmc.write((addr - SDMMC0) & !3, v); }
        else if (console..console + 0x100).contains(&addr) { self.uart.write((addr - console) & !3, v); }
        else if (busu..busu + 0x100).contains(&addr) { self.uart_bus.write((addr - busu) & !3, v); }
        else if self.remote.is_some() && (UART4..UART4 + 0x100).contains(&addr) { self.uart_remote.write((addr - UART4) & !3, v); }
        else if self.bt.is_some() && (UART1..UART1 + 0x100).contains(&addr) { self.uart_bt.write((addr - UART1) & !3, v); }
        else if in_d { self.gic.dist_write((addr - GICD) & !3, v); }
        else if in_r { self.gic.redist_write((addr - GICR) & !3, v); }
        else { if !self.unknown.contains(&addr) { self.unknown.push(addr); } return Err(Fault::Unmapped); }
        Ok(())
    }
    pub(crate) fn rk3566_lines(&mut self) {
        let (_, irq) = self.rk3566_console();
        self.gic.set_line(irq, self.uart.irq());
        if let Some((_, irq)) = self.rk3566_bus() { self.gic.set_line(irq, self.uart_bus.irq()); }
        if self.remote.is_some() { self.gic.set_line(UART4_IRQ, self.uart_remote.irq()); }
        if self.bt.is_some() { self.gic.set_line(UART1_IRQ, self.uart_bt.irq()); }
        if let Some(m) = self.sdmmc1.as_ref() { self.gic.set_line(SDMMC1_IRQ, m.irq_level()); }
        self.gic.set_line(SDMMC0_IRQ, self.mmc.irq());
        if let Some(u) = self.usb_otg.as_ref() { self.gic.set_line(USB_OTG_IRQ, u.irq()); }
        if let Some(a) = self.duck_audio.as_ref() { for (irq, level) in a.lines() { self.gic.set_line(irq, level); } }
        if let Some(b) = self.duck_board.as_ref() { for (irq, level) in b.lines() { self.gic.set_line(irq, level); } }
        if let Some(c) = self.duck_camera.as_ref() { for (irq, level) in c.lines() { self.gic.set_line(irq, level); } }
        if let Some(s) = self.duck_spi.as_ref() { for (irq, level) in s.lines() { self.gic.set_line(irq, level); } }
        if let Some(f) = self.duck_face.as_ref() { for (irq, level) in f.lines() { self.gic.set_line(irq, level); } }
        if let Some(e) = self.ext.as_ref() { let gic = &mut self.gic; e.lines(&mut |irq, level| gic.set_line(irq, level)); }
        for (k, &(_, irq)) in GPIO_BANKS.iter().enumerate() { self.gic.set_line(irq, self.gpio[k].irq()); }
    }
    /// The Microduck's RK809 has powered the board off (`peripherals::rk808`: Linux set its
    /// sleep pin's power-down function, or DEV_OFF).
    pub fn pmic_off(&mut self) -> bool {
        self.duck_audio.as_mut().is_some_and(|a| a.pmic().power_off) || self.ext.as_mut().is_some_and(|e| e.power_off())
    }
    pub(crate) fn rk3566_service(&mut self, now: u64) {
        if let Some(bus) = self.bus.as_mut() { bus.pump(&mut self.uart_bus, now); } else { self.uart_bus.out.clear(); }
        if let Some(remote) = self.remote.as_mut() { remote.pump(&mut self.uart_remote, now); }
        if let Some(bt) = self.bt.as_mut() {
            let out = std::mem::take(&mut self.uart_bt.out);
            if !out.is_empty() { bt.feed(&out); }
            while self.uart_bt.rx_room() { match bt.out.pop_front() { Some(b) => { self.uart_bt.input(b); } None => break } }
        }
        if let Some(u) = self.usb_otg.as_mut() {
            let mut dma = peripherals::dma::Dma { ram: &mut self.ram, base: 0 };
            u.tick(now, &mut dma);
        }
        if let Some(a) = self.duck_audio.as_mut() { a.service(now, &mut self.ram); }
        if let Some(c) = self.duck_camera.as_mut() { c.service(now, &mut self.ram); }
        if let Some(w) = self.wifi_chip() { w.tick(now); }
        if let Some(e) = self.ext.as_mut() { e.service(now, &mut self.gpio, &mut self.ram); }
        if let (Some(f), Some(feeds)) = (self.duck_face.as_mut(), self.world_feeds.as_ref()) {
            f.publish(now, &feeds.leds);
            let head = *feeds.head.lock().unwrap();
            f.feed(now, head);
            // the face button, as the world holds it
            let (bank, pin) = FACE_BUTTON;
            let pressed = feeds.button.load(std::sync::atomic::Ordering::Relaxed);
            if (self.gpio[bank].levels() >> pin) & 1 == pressed as u32 { self.gpio[bank].set_input(pin, Some(!pressed)); }
        }
        self.now = self.now.max(now);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    /// An outside board's registers come before the machine's own, its interrupt reaches the GIC,
    /// its power cut shows, and a snapshot is refused rather than losing its state.
    #[test]
    fn an_extension_board_is_served() {
        struct Latch(u32);
        impl Extension for Latch {
            fn name(&self) -> &'static str { "latch" }
            fn contains(&self, a: u64) -> bool { a & !3 == 0xfdd2_0000 }
            fn read(&mut self, _: u64, _: usize, _: u64, _: &mut [crate::gpio::GpioBank; 5]) -> u32 { self.0 }
            fn write(&mut self, _: u64, _: usize, v: u32, _: u64, _: &mut [crate::gpio::GpioBank; 5], _: &mut [u8]) { self.0 = v; }
            fn lines(&self, set: &mut dyn FnMut(usize, bool)) { set(32 + 200, self.0 & 1 != 0); }
            fn service(&mut self, _: u64, _: &mut [crate::gpio::GpioBank; 5], _: &mut [u8]) {}
            fn power_off(&mut self) -> bool { self.0 == 7 }
        }
        let mut m = crate::Machine::with_cpus(128 << 20, 1).unwrap();
        m.set_board(crate::BoardModel::RadxaZero3).unwrap();
        m.attach_extension(Box::new(Latch(0)));
        m.soc.rk3566_write(0xfdd2_0000, 4, 7).unwrap();
        assert_eq!(m.soc.rk3566_read(0xfdd2_0000, 1).unwrap(), 7);
        m.soc.rk3566_lines();
        let pending = m.soc.gic.dist_read(0x200 + 4 * (232 / 32));
        assert_eq!(pending >> (232 % 32) & 1, 1, "the interrupt is pending");
        assert!(m.soc.pmic_off());
        assert!(m.save().is_err());
    }

    /// A server that takes the connection and never reads: the port keeps pumping (no blocking
    /// write), holds at most `QUEUE_MAX` bytes, and counts what it dropped.
    #[test]
    fn a_server_that_stops_reading_never_stalls_the_board() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut port = TcpPort::connect(&server.local_addr().unwrap().to_string()).unwrap();
        let (_held, _) = server.accept().unwrap();
        let mut uart = Uart::default();
        let t0 = std::time::Instant::now();
        for _ in 0..200 {
            uart.out = vec![0x55; 64 << 10];
            port.pump(&mut uart, 0);
        }
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "pumping took {:?}", t0.elapsed());
        assert!(port.outq.len() <= TcpPort::QUEUE_MAX);
        assert!(port.dropped > 0, "12.5 MiB against a server that reads nothing: some dropped");
        assert!(port.stream.is_some(), "still connected");
    }

    /// The lock-step kernel's bytes reach the receive FIFO at their own times (spread from the
    /// first to `t_end`, or a byte time apart with none, never before an earlier byte), and what
    /// Linux sends is handed back stamped with the time the run loop collected it.
    #[test]
    fn lockstep_bytes_arrive_at_their_time_and_sent_ones_are_stamped() {
        let mut port = LockstepPort::new();
        let mut uart = Uart::default();
        let mut got = |port: &mut LockstepPort, uart: &mut Uart, now| {
            port.pump(uart, now);
            std::iter::from_fn(|| Some(uart.read(0) as u8).filter(|&b| b != 0)).collect::<Vec<u8>>()
        };
        assert!(port.give(1_000, Some(21_000), &[1, 2, 3]));
        assert_eq!(got(&mut port, &mut uart, 999), Vec::<u8>::new());
        assert_eq!(got(&mut port, &mut uart, 11_000), vec![1, 2]);
        assert_eq!(got(&mut port, &mut uart, 21_000), vec![3]);
        // no t_end: a byte time apart; given "before" the last byte, they still come after it
        assert!(port.give(15_000, None, &[4, 5]));
        assert_eq!(got(&mut port, &mut uart, 21_000), vec![4]);
        assert_eq!(got(&mut port, &mut uart, 25_000 - 1), Vec::<u8>::new());
        assert_eq!(got(&mut port, &mut uart, 25_000), vec![5]);
        uart.out = vec![9, 8];
        port.pump(&mut uart, 30_000);
        assert_eq!(port.take(), vec![(30_000, vec![9, 8])]);
        assert!(port.take().is_empty());
        assert_eq!((port.sent, port.received, port.overrun), (2, 5, 0));
    }

    /// More than `QUEUE_MAX` bytes waiting: the newest are dropped and counted, and `give` says so.
    #[test]
    fn a_full_lockstep_queue_drops_the_newest() {
        let mut port = LockstepPort::new();
        assert!(!port.give(0, None, &vec![7; LockstepPort::QUEUE_MAX + 10]));
        assert_eq!(port.overrun, 10);
        assert!(port.report().contains("10 dropped"), "{}", port.report());
    }

    /// A peer that answers with a length no bus carries is refused (the link drops and
    /// reconnects), not allocated.
    #[test]
    fn a_clocked_answer_past_its_cap_is_refused() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap().to_string();
        let peer = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut s, _) = server.accept().unwrap();
            let mut head = [0u8; 12];
            s.read_exact(&mut head).unwrap();
            let mut answer = 0u32.to_le_bytes().to_vec();
            answer.extend_from_slice(&(3u32 << 30).to_le_bytes());
            s.write_all(&answer).unwrap();
        });
        let mut port = ClockedPort::connect(&addr).unwrap();
        let err = port.exchange(1_000, &[]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");
        peer.join().unwrap();
    }
}
