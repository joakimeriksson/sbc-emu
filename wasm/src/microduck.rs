//! Pollen Robotics' Microduck in the browser (`sbc_boot_microduck`): Seeed's RK3566 board with
//! the V1.0 face board, booting Pollen's own `microduck_yocto` eMMC image, which the page serves
//! and `web/worker.js` reads a block at a time. The firmware is the emulator's, as in the CLI's
//! `--board microduck --emmc`: RAUC slot A's `/boot/Image`, the emulator's device tree.
//!
//! The world is the page's (duck-sim's, in the browser), and it meets the board on these links:
//!
//! - the servo bus, UART3 (`ttyS2`, which `robotd` drives): the clocked exchange of the CLI's
//!   `--dynamixel clocked:`, through the import `sbc_bus_exchange`. Each burst Linux sends goes to
//!   the page with the virtual time it left at, and the page steps its physics to that time and
//!   answers before the call returns: the world runs on this machine's clock, so a slow browser
//!   is a slow world, never a late control tick;
//! - the senses, `sbc_duck_feed`: duck-sim's `--camera-feed` messages (`rk3588::camera_feed`:
//!   the camera's picture, the time-of-flight depth frame, the NFC tag, the microphones' sound,
//!   the head's motion for its IMU, the face button);
//! - what the duck shows and plays: `sbc_duck_leds` (the face LEDs), `sbc_audio_take` (the
//!   speaker, I2S1 to the RK809);
//! - the page as a gamepad: `sbc_duck_pad`, a datagram from the USB-C PC to Pollen's `netpadd`
//!   (UDP 4210 on 192.168.42.1), as duck-sim's `--netpad` forwards natively;
//! - Wi-Fi: the access point `duck-sim` with nothing behind it (the browser has no sockets).
use crate::{smp, with, Board, State, WebDisk, ST};
use emu_core::disk::Disk;
use rk3588::uart::Uart;
use std::cell::RefCell;
use std::collections::VecDeque;

// The import exists only with the `microduck` feature: every other page and tool instantiates the
// default build with the imports it always had, and a missing import is a LinkError for all of
// them. Without the feature the bus is silent (the stub below).
#[cfg(all(target_arch = "wasm32", feature = "microduck"))]
#[link(wasm_import_module = "env")]
extern "C" {
    /// The page's world: step to `t_ns` (the board's virtual time), take the bus burst `out` (`len`
    /// bytes, 0 when only the time passed) and write its answer to `ans` as a u32 length and the
    /// bytes (at most `cap` in all). Returns the time the answer took on the wire after the
    /// burst (ns), or a negative number when no world is there (the bus is then silent).
    fn sbc_bus_exchange(t_ns: f64, out: *const u8, len: u32, ans: *mut u8, cap: u32) -> f64;
}
#[cfg(not(all(target_arch = "wasm32", feature = "microduck")))]
unsafe fn sbc_bus_exchange(_t_ns: f64, _out: *const u8, _len: u32, _ans: *mut u8, _cap: u32) -> f64 { -1.0 }

/// `sbc_boot_microduck`'s flags: the servo bus on the page's world, the USB-C PC plugged in, the
/// access point in range, the speaker's samples kept for `sbc_audio_take`, and REAL_TIME: no
/// catching up after a slow stretch, the native `--no-catch-up`. Off, the board skips its idle time
/// whenever it is behind the wall clock, which in WebAssembly is always (systemd's timers and sleeps
/// would otherwise pass in real time, a boot two to three times as long); the world follows the
/// board's clock either way.
pub const BUS: u32 = 1;
pub const USB: u32 = 2;
pub const WIFI: u32 = 4;
pub const AUDIO: u32 = 8;
pub const REAL_TIME: u32 = 16;

/// The access point the page puts in range: the native run script's.
const WIFI_SPEC: &str = "ssid=duck-sim,psk=quackquack";

/// The world hears the time at least this often (ns) while the bus is quiet, so a duck nobody
/// drives still falls and the page still moves (`rk3566::ClockedPort::TIME_TICK`).
const TIME_TICK: u64 = 10_000_000;
/// The longest answer the page may give (bytes, with its length word).
const ANSWER_CAP: usize = 65_536;

/// UART3 to the page's world, the clocked way: `rk3566::ClockedPort` with a call into the page in
/// place of its socket.
struct JsBus {
    /// answers not yet due: (virtual time they have all arrived, bytes)
    inbox: VecDeque<(u64, Vec<u8>)>,
    /// due bytes the receive FIFO had no room for yet; past `ANSWER_CAP` the newest are dropped
    /// (`overrun`), as a FIFO overruns when Linux doesn't read, and as natively
    /// (`rk3566::ClockedPort`)
    pending: VecDeque<u8>,
    overrun: u64,
    /// the burst Linux is still writing, and the time of its latest byte: one exchange per burst
    outbuf: Vec<u8>,
    out_at: u64,
    last_sent: u64,
    answer: Vec<u8>,
    exchanges: u64,
    sent: u64,
    received: u64,
    /// exchanges the page answered with no world (negative)
    unanswered: u64,
}

impl JsBus {
    fn new() -> Self {
        JsBus { inbox: VecDeque::new(), pending: VecDeque::new(), overrun: 0, outbuf: Vec::new(), out_at: 0, last_sent: 0, answer: vec![0; ANSWER_CAP],
            exchanges: 0, sent: 0, received: 0, unanswered: 0 }
    }
}

impl rk3588::rk3566::Port for JsBus {
    fn pump(&mut self, uart: &mut Uart, now: u64) {
        while self.inbox.front().is_some_and(|(t, _)| *t <= now) {
            let (_, bytes) = self.inbox.pop_front().unwrap();
            let room = ANSWER_CAP.saturating_sub(self.pending.len());
            self.overrun += bytes.len().saturating_sub(room) as u64;
            self.pending.extend(&bytes[..bytes.len().min(room)]);
        }
        while uart.rx_room() {
            let Some(b) = self.pending.pop_front() else { break };
            uart.input(b);
        }
        let fresh = std::mem::take(&mut uart.out);
        if !fresh.is_empty() {
            self.outbuf.extend(fresh);
            self.out_at = now;
            if self.outbuf.len() < 4096 { return; }
        }
        // a burst goes once the line has gone quiet, stamped with the time its last byte left; a
        // quiet bus sends the time alone every TIME_TICK
        let (t, out) = if !self.outbuf.is_empty() { (self.out_at, std::mem::take(&mut self.outbuf)) }
            else if now >= self.last_sent.saturating_add(TIME_TICK) { (now, Vec::new()) }
            else { return };
        // SAFETY: `out` and `answer` outlive the call; the page writes at most `ANSWER_CAP` bytes
        let busy = unsafe { sbc_bus_exchange(t as f64, out.as_ptr(), out.len() as u32, self.answer.as_mut_ptr(), ANSWER_CAP as u32) };
        self.last_sent = now;
        self.exchanges += 1;
        self.sent += out.len() as u64;
        if busy < 0.0 { self.unanswered += 1; return; }
        let n = (u32::from_le_bytes(self.answer[..4].try_into().unwrap()) as usize).min(ANSWER_CAP - 4);
        if n > 0 {
            self.received += n as u64;
            self.inbox.push_back((t + busy as u64, self.answer[4..4 + n].to_vec()));
        }
    }
    fn report(&self) -> String {
        format!("UART3 (Dynamixel bus) <-> the page's world, clocked: {} exchanges, {} bytes sent, {} received{}{}", self.exchanges, self.sent, self.received,
            if self.overrun > 0 { format!(" ({} dropped: Linux wasn't reading)", self.overrun) } else { String::new() },
            if self.unanswered > 0 { format!(", {} with no world there", self.unanswered) } else { String::new() })
    }
}

/// How a Microduck was booted, so `reboot` starts it the same way (the disk, the bus and the
/// feeds carry over).
pub(crate) struct DuckBoot {
    flags: u32,
    identity: Option<rk3588::duck_board::Identity>,
    /// added to the image's command line
    append: String,
    /// the RK809 clock's time at power-on (Unix seconds), and the machine's time then (ns)
    unix0: f64,
}

thread_local! {
    /// The senses' shared state (one set for the module: a reboot keeps them).
    static FEEDS: RefCell<Option<rk3588::camera_feed::Feeds>> = const { RefCell::new(None) };
    static REPORT: RefCell<String> = const { RefCell::new(String::new()) };
}

thread_local! {
    /// What the page writes a feed message or a pad datagram into (`sbc_duck_buf`), reused.
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// A buffer of at least `len` bytes for the page to write one feed message (`sbc_duck_feed`) or
/// pad datagram (`sbc_duck_pad`) into, reused by every call: the pointer is good until the next
/// call (it moves when it grows). `sbc_alloc` leaks; this is for what comes 200 times a second.
#[no_mangle]
pub extern "C" fn sbc_duck_buf(len: usize) -> *mut u8 {
    SCRATCH.with(|s| { let mut s = s.borrow_mut(); if s.len() < len { s.resize(len, 0); } s.as_mut_ptr() })
}

fn feeds() -> rk3588::camera_feed::Feeds { FEEDS.with(|f| f.borrow_mut().get_or_insert_with(Default::default).clone()) }

/// A Microduck with `disk` as its eMMC and `bus` on its servo bus, booted from RAUC slot A.
/// The disk and the bus `machine` was given, back from a boot that failed: the disk holds the
/// guest's writes, so a failed reboot mustn't lose it.
type Returned = (Box<dyn Disk>, Option<Box<dyn rk3588::rk3566::Port>>);

fn machine(ram: usize, how: &DuckBoot, disk: Box<dyn Disk>, bus: Option<Box<dyn rk3588::rk3566::Port>>) -> Result<rk3588::Machine, (String, Returned)> {
    let mut m = match rk3588::Machine::with_cpus(ram, smp().min(rk3588::rk3566::MAX_CPUS)) {
        Ok(m) => m,
        Err(e) => return Err((e, (disk, bus))),
    };
    let (mut disk, mut bus) = (Some(disk), bus);
    match setup(&mut m, how, &mut disk, &mut bus) {
        Ok(()) => Ok(m),
        // each is wherever the setup had got to: still here, or in the machine
        Err(e) => {
            let disk = disk.or_else(|| m.soc.mmc.card.disk.take()).expect("the disk is here or in the machine");
            Err((e, (disk, bus.or_else(|| m.soc.bus.take()))))
        }
    }
}

fn setup(m: &mut rk3588::Machine, how: &DuckBoot, disk: &mut Option<Box<dyn Disk>>, bus: &mut Option<Box<dyn rk3588::rk3566::Port>>) -> Result<(), String> {
    // the RK809's clock from the page's (the board's own reads the host's, which wasm has not)
    m.soc.duck_audio = Some(Box::new(rk3588::duck_audio::DuckAudio::new(how.unix0 as i64)));
    m.set_board(rk3588::BoardModel::Microduck)?;
    if let Some(id) = how.identity.clone() { m.set_identity(id); }
    m.set_world_feeds(feeds());
    if let Some(bus) = bus.take() { m.attach_uart2(bus); }
    if how.flags & USB != 0 { m.plug_usb_pc()?; }
    if how.flags & WIFI != 0 { m.attach_wifi_isolated(WIFI_SPEC)?; }
    if how.flags & AUDIO != 0 { if let Some(a) = m.soc.duck_audio.as_mut() { a.capture(); } }
    m.soc.mmc.card.disk = disk.take();
    let card = rk3588::boot::read_rauc_slot(m.soc.mmc.card.disk.as_mut().unwrap().as_mut(), 'A')?;
    let cmdline = match how.append.trim() { "" => card.cmdline, extra => format!("{} {extra}", card.cmdline) };
    rk3588::boot::boot_linux(m, &card.kernel, None, &cmdline)?;
    Ok(())
}

/// Boot the Microduck from the page's eMMC image (`sectors` long, read through `sbc_disk_read`)
/// with `ram_mb` of RAM, its clock at `unix` (seconds), the links `flags` asks for, the identity
/// file's text (`id`, `idlen`; none when 0: the board's default) and `append` added to the
/// command line. 0, or -1 (bad arguments), -2 (the image has no bootable slot A), -3 (the
/// identity is not one).
#[no_mangle]
pub unsafe extern "C" fn sbc_boot_microduck(ram_mb: u32, sectors: f64, unix: f64, flags: u32, id: *const u8, idlen: usize, a: *const u8, alen: usize) -> i32 {
    let text = |p: *const u8, n: usize| if n == 0 { Some(String::new()) } else { std::str::from_utf8(std::slice::from_raw_parts(p, n)).ok().map(str::to_owned) };
    let (Some(id), Some(append)) = (text(id, idlen), text(a, alen)) else { return -1 };
    let identity = if id.is_empty() { None } else {
        match rk3588::duck_board::Identity::parse(&id) { Ok(i) => Some(i), Err(_) => return -3 }
    };
    let Some(disk) = WebDisk::card(sectors) else { return -1 };
    let how = DuckBoot { flags, identity, append, unix0: unix };
    let bus = (flags & BUS != 0).then(|| Box::new(JsBus::new()) as Box<dyn rk3588::rk3566::Port>);
    sbc_set_unix_ms(unix * 1000.0);
    let Ok(m) = machine((ram_mb as usize) << 20, &how, disk, bus) else { return -2 };
    let mut st = State::new(Board::Microduck(Box::new(m), how), Some(0.0));
    st.no_catch_up = flags & REAL_TIME != 0;
    ST.with(|s| *s.borrow_mut() = Some(st));
    0
}

/// Start the Microduck again after `reboot`: the same disk (its writes kept), the same bus,
/// identity and feeds; its clock where the old one's is now (the page's boot time plus the old
/// machine's uptime: a time the guest set with `hwclock -w` doesn't carry over). If the new one
/// fails to boot, the disk and the bus go back to the old machine and `how` is as it was.
pub(crate) fn restart(old: &mut rk3588::Machine, how: &mut DuckBoot) -> Option<Board> {
    let disk = old.soc.mmc.card.disk.take()?;
    let bus = old.soc.bus.take();
    let new = DuckBoot { flags: how.flags, identity: how.identity.clone(), append: how.append.clone(), unix0: how.unix0 + old.now() as f64 / 1e9 };
    let jit = old.cpus.iter().any(|c| c.jit.is_some());
    match machine(old.soc.ram.len(), &new, disk, bus) {
        Ok(mut m) => {
            if jit { m.enable_jit(); }
            Some(Board::Microduck(Box::new(m), new))
        }
        Err((_, (disk, bus))) => {
            old.soc.mmc.card.disk = Some(disk);
            old.soc.bus = bus;
            None
        }
    }
}

fn duck<R>(f: impl FnOnce(&mut rk3588::Machine) -> R) -> Option<R> {
    with(|s| match &mut s.m { Board::Microduck(m, _) => Some(f(m)), _ => None }).flatten()
}

/// One message of duck-sim's camera feed (`rk3588::camera_feed`: a 16-byte header, then its
/// payload) at `p`, `len` bytes: 0, or -1 when it is not one. The devices take the latest of
/// each in virtual time, as with the CLI's `--camera-feed`.
#[no_mangle]
pub unsafe extern "C" fn sbc_duck_feed(p: *const u8, len: usize) -> i32 {
    let b = std::slice::from_raw_parts(p, len);
    let Some(h) = b.get(..16) else { return -1 };
    let Ok(msg) = rk3588::camera_feed::header(h.try_into().unwrap()) else { return -1 };
    if b.len() != 16 + msg.body_len() { return -1; }
    rk3588::camera_feed::apply(&feeds(), msg, b[16..].to_vec());
    duck(|m| m.soc.dirty = true);
    0
}

/// The face LEDs: their twelve levels (0..=255) into `out`; returns how many times they have
/// changed (the page redraws when it moves).
#[no_mangle]
pub unsafe extern "C" fn sbc_duck_leds(out: *mut u8) -> f64 {
    let (changes, levels) = *feeds().leds.lock().unwrap();
    std::ptr::copy_nonoverlapping(levels.as_ptr(), out, 12);
    changes as f64
}

/// A datagram from the USB-C PC's port `sport` to the board's `dport` (Pollen's `netpadd` is
/// 4210): 1 when it is on its way (it goes once the PC has its lease), 0 when it was dropped.
#[no_mangle]
pub unsafe extern "C" fn sbc_duck_pad(sport: u32, dport: u32, p: *const u8, len: usize) -> i32 {
    let b = std::slice::from_raw_parts(p, len);
    duck(|m| m.usb_send_udp(sport as u16, dport as u16, b) as i32).unwrap_or(0)
}

/// The oldest datagram the board sent back to the page's USB-C PC (`netpadd`'s answers to
/// `sbc_duck_pad`): its payload into `out`, at most `cap` bytes (a longer one is cut); its length,
/// or -1 when none waits.
#[no_mangle]
pub unsafe extern "C" fn sbc_duck_pad_take(out: *mut u8, cap: usize) -> i32 {
    match duck(|m| m.usb_recv_udp()).flatten() {
        Some((_, _, b)) => { let n = b.len().min(cap); std::ptr::copy_nonoverlapping(b.as_ptr(), out, n); n as i32 }
        None => -1,
    }
}

/// The page's clock (ms since the Unix epoch), for the access point's SNTP answers.
#[no_mangle]
pub extern "C" fn sbc_set_unix_ms(ms: f64) {
    #[cfg(target_arch = "wasm32")]
    sbc_net::host::WASM_TIME_MS.store(ms.max(0.0) as u64, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(target_arch = "wasm32"))]
    let _ = ms;
}

/// A report of the links' traffic, its length returned and its UTF-8 at `sbc_duck_report_ptr`.
#[no_mangle]
pub extern "C" fn sbc_duck_report() -> usize {
    let r = duck(|m| {
        let mut r = Vec::new();
        if let Some(b) = m.soc.bus.as_ref() { r.push(b.report()); }
        if let Some(o) = m.soc.usb_otg.as_ref() { r.push(format!("USB-C: {}", if o.pc.net.bound() { "the PC has its lease" } else { "no lease yet" })); }
        r.join("\n")
    }).unwrap_or_default();
    REPORT.with(|s| { *s.borrow_mut() = r; s.borrow().len() })
}
#[no_mangle]
pub extern "C" fn sbc_duck_report_ptr() -> *const u8 { REPORT.with(|s| s.borrow().as_ptr()) }

#[cfg(test)]
mod tests {
    use super::*;

    /// A boot that fails (here: an image with no RAUC slot A) gives back the disk, with the
    /// guest's writes, and the bus: a reboot that fails doesn't lose the eMMC.
    #[test]
    fn a_failed_boot_gives_the_disk_and_the_bus_back() {
        let how = DuckBoot { flags: BUS, identity: None, append: String::new(), unix0: 0.0 };
        let mut disk = emu_core::disk::MemDisk::new(2048);
        disk.write(8, &[0xa5; 512]); // a sector the guest wrote
        let bus: Option<Box<dyn rk3588::rk3566::Port>> = Some(Box::new(JsBus::new()));
        let Err((_, (mut back, bus))) = machine(64 << 20, &how, Box::new(disk), bus) else { panic!("an empty image booted") };
        let mut sector = [0u8; 512];
        back.read(8, &mut sector);
        assert_eq!(sector, [0xa5; 512], "the same disk, its writes kept");
        assert!(bus.is_some(), "and the bus");
    }
}
